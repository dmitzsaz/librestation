//! A terminal Responses tool. The thinker chooses the pictures and the words
//! they belong to. Only speech crosses the delegation boundary to GPT-Live.
use super::{text::Words, Readings, Scene};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::ops::Range;

pub(crate) const NAME: &str = "weather_reply";
pub(crate) const INSTRUCTIONS: &str = "
- When you have finished all lookups, deliver weather reports and measured room temperature/humidity answers by calling weather_reply once as your final answer. For other subjects answer normally. Never put tool arguments or display instructions in speech.
- Write the actual spoken words, including numbers in words. In speaking order mark every stated temperature (including feels-like, highs and lows), relative humidity and positive weather condition with its own short, literal phrase copied from speech. Include the number in a measurement phrase. Distinguish repeated numbers with context. Omit negated conditions, rain probabilities, cloud percentages and thermostat targets. Use an empty list if there is nothing to show.
- Use signed Celsius matching the spoken value, including a negative number for degrees of frost even when the minus is implicit. Use whole percent for relative humidity. Use null for icons. Only use readings supported by the lookup.
";

pub(crate) fn tool() -> Value {
    json!({
        "type":"function", "name":NAME, "strict":true,
        "description":"Finish with a spoken forecast or room readings and synchronized screen cues. No further tool result follows.",
        "parameters":{"type":"object", "additionalProperties":false, "required":["speech","cues"],
            "properties":{
                "speech":{"type":"string","description":"The complete plain text to speak."},
                "cues":{"type":"array","items":{"type":"object","additionalProperties":false,
                    "required":["phrase","show","value"],"properties":{
                        "phrase":{"type":"string","description":"Short exact excerpt of speech containing the condition or the spoken number."},
                        "show":{"type":"string","enum":["temperature","humidity","cloud","partly_cloudy","sun","rain","snow","precipitation","thunder","fog","wind"]},
                        "value":{"type":["number","null"],"description":"Signed degrees Celsius to tenths, whole percent humidity, or null for icons."}
                    }
                }}
            }
        }
    })
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Script {
    // Word positions in this answer, including repeated phrases.
    words: Vec<String>,
    cues: Vec<(Range<usize>, Scene)>,
    pub(super) home: Option<Readings>,
}

/// Independent sign check for a model-supplied number. A forecast may span
/// several places and days. Only resolve a sign if the data is unambiguous.
#[derive(Default)]
pub(crate) struct Forecast {
    tenths: HashSet<i16>,
}

impl Forecast {
    pub(crate) fn include(&mut self, result: &str) {
        let Ok(data) = serde_json::from_str::<Value>(result) else {
            return;
        };
        for section in ["current", "hourly", "daily"] {
            let Some(fields) = data[section].as_object() else {
                continue;
            };
            let units = &data[format!("{section}_units")];
            for (key, values) in fields {
                if !(key.starts_with("temperature_2m") || key.starts_with("apparent_temperature"))
                    || units[key] != "°C"
                {
                    continue;
                }
                let values = values
                    .as_array()
                    .map_or(std::slice::from_ref(values), Vec::as_slice);
                for n in values
                    .iter()
                    .filter_map(Value::as_f64)
                    .filter(|n| n.abs() < 100.0)
                {
                    self.tenths.insert((n * 10.0).round() as i16);
                    self.tenths.insert(n.round() as i16 * 10);
                }
            }
        }
    }

    fn signed(&self, scene: Scene) -> Scene {
        let Some(n) = scene.tenths() else {
            return scene;
        };
        if self.tenths.contains(&n) || !self.tenths.contains(&-n) {
            return scene;
        }
        log::info!("weather: corrected model sign from forecast");
        temperature(-n)
    }
}

fn temperature(n: i16) -> Scene {
    if n % 10 == 0 {
        Scene::Temperature((n / 10) as i8)
    } else {
        Scene::Tenths(n)
    }
}

fn scene(cue: &Value) -> Option<Scene> {
    let value = &cue["value"];
    Some(match cue["show"].as_str()? {
        "temperature" => {
            let n = (value.as_f64()? * 10.0).round();
            if !(-999.0..=999.0).contains(&n) {
                return None;
            }
            temperature(n as i16)
        }
        "humidity" => {
            let n = value.as_f64()?;
            if !(0.0..=100.0).contains(&n) || n.fract() != 0.0 {
                return None;
            }
            Scene::Humidity(n as u8)
        }
        _ if !value.is_null() => return None,
        "cloud" => Scene::Cloud,
        "partly_cloudy" => Scene::PartlyCloudy,
        "sun" => Scene::Sun,
        "rain" => Scene::Rain,
        "snow" => Scene::Snow,
        "precipitation" => Scene::Precipitation,
        "thunder" => Scene::Thunder,
        "fog" => Scene::Fog,
        "wind" => Scene::Wind,
        _ => return None,
    })
}

impl Script {
    /// An indoor reply can select only live measurements from this delegation.
    /// Drop bad cues independently so a bad icon cannot hide the temperature.
    pub(crate) fn parse(
        speech: &str,
        data: &Value,
        forecast: Option<&Forecast>,
        home: Option<&Readings>,
    ) -> Option<Self> {
        let data = data.as_array()?;
        if data.len() > 16 {
            return None;
        }
        let words = Words::answer(speech)
            .lexical()
            .map(|(_, w)| w.to_owned())
            .collect::<Vec<_>>();
        let mut selected = Readings::default();
        let mut cues = vec![];
        let mut cursor = 0;
        for cue in data {
            let (Some(scene), Some(phrase)) = (scene(cue), cue["phrase"].as_str()) else {
                continue;
            };
            if phrase.len() > 256 {
                continue;
            }
            let phrase = Words::answer(phrase);
            let tokens = phrase.lexical().map(|(_, w)| w).collect::<Vec<_>>();
            if tokens.is_empty() {
                continue;
            }
            let Some(offset) = words[cursor..]
                .windows(tokens.len())
                .position(|w| w == tokens)
            else {
                continue;
            };
            if let Some(home) = home {
                match scene {
                    Scene::Humidity(n) if home.humidity.contains(&n) => selected.humidity.push(n),
                    _ => {
                        let Some(n) = scene.tenths().filter(|n| home.temperatures.contains(n))
                        else {
                            continue;
                        };
                        selected.temperatures.push(n);
                    }
                }
            }
            let start = cursor + offset;
            cursor = start + tokens.len();
            // The model often includes units at the end of a long decimal.
            // Start when a multi-word prefix uniquely identifies the phrase
            // in this reply. A lone sign or label is insufficient.
            let len = (2..tokens.len())
                .find(|&n| {
                    words
                        .windows(n)
                        .filter(|w| *w == &tokens[..n])
                        .nth(1)
                        .is_none()
                })
                .unwrap_or(tokens.len());
            cues.push((
                start..start + len,
                forecast.map_or(scene, |source| source.signed(scene)),
            ));
        }
        log::info!(
            "weather: model selected {} of {} cues",
            cues.len(),
            data.len()
        );
        if cues.is_empty() && !data.is_empty() {
            return None;
        }
        Some(Self {
            words,
            cues,
            home: home.map(|_| selected),
        })
    }

    pub(super) fn timeline(
        &self,
        transcript: &Words,
        parsed: impl Iterator<Item = (u64, Scene)>,
    ) -> Vec<(u64, Scene)> {
        let spoken = transcript.lexical().collect::<Vec<_>>();
        let common = spoken
            .iter()
            .zip(&self.words)
            .take_while(|((_, a), b)| a == b)
            .count();
        let partial = common + 1 == spoken.len()
            && transcript.unfinished()
            && self
                .words
                .get(common)
                .is_some_and(|word| word.starts_with(spoken[common].1));
        let changed = common < spoken.len() && !partial;
        let mut result = vec![];
        let mut cursor = 0;
        for (span, scene) in &self.cues {
            let end = if span.end <= common {
                span.end
            } else if changed {
                // GPT-Live can add an intro or skip an entire clause. Resume
                // at any subsequent literal anchor, even in an unknown language.
                let anchor = &self.words[span.clone()];
                let Some(pos) = spoken[cursor..]
                    .windows(anchor.len())
                    .position(|w| w.iter().map(|(_, word)| *word).eq(anchor))
                else {
                    continue;
                };
                cursor + pos + anchor.len()
            } else {
                break;
            };
            cursor = end;
            // A word can span many 200 ms bins. Use the identifying word
            // rather than dating the whole number back to its first syllable.
            result.push((spoken[end - 1].0, *scene));
        }
        if changed && result.len() < self.cues.len() {
            // A paraphrase may have no literal anchor. Only recover pictures
            // authorized by the model, with the same sign and magnitude.
            // In particular, never infer a whole value from just "plus" or
            // "minus" when the voice has departed from the script.
            for (at, scene) in parsed {
                if self.cues.iter().any(|(_, s)| *s == scene)
                    && !result.iter().any(|(_, s)| *s == scene)
                {
                    result.push((at, scene));
                }
            }
            result.sort_by_key(|(at, _)| *at);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Scene::*;

    #[test]
    fn forecast_signs_cover_current_hourly_rounded_and_conflicting_locations() {
        let mut f = Forecast::default();
        f.include(&json!({
            "current":{"temperature_2m":-50.8,"apparent_temperature":-55.4,"cloud_cover":51},
            "current_units":{"temperature_2m":"°C","apparent_temperature":"°C","cloud_cover":"%"},
            "daily":{"temperature_2m_max":[null,-21,-32]},
            "daily_units":{"temperature_2m_max":"°C"},
            "hourly":{"temperature_2m":[-0.5,-1,2],"apparent_temperature":[51]},
            "hourly_units":{"temperature_2m":"°C","apparent_temperature":"°F"}
        }).to_string());
        assert_eq!(f.signed(Temperature(51)), Temperature(-51));
        assert_eq!(f.signed(Tenths(554)), Tenths(-554));
        assert_eq!(f.signed(Tenths(5)), Tenths(-5));
        assert_eq!(f.signed(Temperature(32)), Temperature(-32));
        assert_eq!(f.signed(Temperature(-2)), Temperature(2));
        assert_eq!(f.signed(Humidity(51)), Humidity(51));
        f.include("unknown response format");
        f.include(r#"{"current":{"temperature_2m":51},"current_units":{"temperature_2m":"°C"}}"#);
        assert_eq!(f.signed(Temperature(51)), Temperature(51));
        assert_eq!(f.signed(Temperature(-51)), Temperature(-51));
    }

    #[test]
    fn home_cues_require_current_readings_and_exclude_icons_and_targets() {
        let home = Readings {
            temperatures: vec![224],
            humidity: vec![45],
        };
        let cues = json!([
            {"phrase":"first","show":"temperature","value":22.4},
            {"phrase":"target","show":"temperature","value":24},
            {"phrase":"extra","show":"cloud","value":null},
            {"phrase":"battery","show":"humidity","value":50},
            {"phrase":"last","show":"humidity","value":45}
        ]);
        let script =
            Script::parse("First target extra battery last", &cues, None, Some(&home)).unwrap();
        assert_eq!(script.cues, [(0..1, Tenths(224)), (4..5, Humidity(45))]);
        assert_eq!(script.home, Some(home));
    }

    #[test]
    fn cue_validation_is_bounded_and_keeps_other_valid_pictures() {
        for bad in [
            json!({"phrase":"one","show":"temperature","value":-100}),
            json!({"phrase":"one","show":"temperature","value":"1"}),
            json!({"phrase":"one","show":"humidity","value":-1}),
            json!({"phrase":"one","show":"humidity","value":101}),
            json!({"phrase":"one","show":"humidity","value":44.2}),
            json!({"phrase":"one","show":"display.show","value":null}),
            json!({"phrase":"one","show":"cloud","value":42}),
            json!({"phrase":"unknown","show":"sun","value":null}),
            json!({"phrase":"","show":"fog","value":null}),
        ] {
            let cues = json!([bad,{"phrase":"two","show":"snow","value":null}]);
            assert_eq!(
                Script::parse("one two", &cues, None, None).unwrap().cues,
                [(1..2, Snow)]
            );
        }
        let huge = Value::Array(vec![json!({"phrase":"one","show":"rain","value":null}); 17]);
        assert!(Script::parse("one", &huge, None, None).is_none());
    }

    #[test]
    fn all_displayable_tenths_and_humidity_values_roundtrip() {
        for n in -999..=999 {
            let value = f64::from(n) / 10.0;
            let picture = scene(&json!({"show":"temperature","value":value})).unwrap();
            assert_eq!(picture.tenths(), Some(n));
            assert_eq!(matches!(picture, Temperature(_)), n % 10 == 0);
        }
        for n in 0..=100 {
            assert_eq!(
                scene(&json!({"show":"humidity","value":n})),
                Some(Humidity(n))
            );
        }
    }
}
