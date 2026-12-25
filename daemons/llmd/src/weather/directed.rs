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
- For outdoor weather use whole degrees in both speech and cues, including feels-like, highs and lows. Round to the nearest integer, halves away from zero. Say zero without a sign. Keep measured indoor temperatures to tenths. Finish the last sentence cleanly.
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
                        "value":{"type":["number","null"],"description":"Signed Celsius (outdoors whole, indoors to tenths), whole percent humidity, or null for icons."}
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
    degrees: HashSet<i8>,
}

impl Forecast {
    /// Round only the copy sent to the voice assistant's thinking model.
    /// Keep other measurements and the original MCP service unchanged.
    pub(crate) fn prepare(&mut self, result: &mut String) {
        let Ok(mut data) = serde_json::from_str::<Value>(result) else {
            return;
        };
        let mut changed = false;
        for section in ["current", "hourly", "daily"] {
            let units = data
                .get(format!("{section}_units"))
                .cloned()
                .unwrap_or_default();
            // `current` is one object, the other sections are arrays of rows.
            let rows = match data.get_mut(section) {
                Some(Value::Array(rows)) => rows.as_mut_slice(),
                Some(row) => std::slice::from_mut(row),
                None => continue,
            };
            for (key, v) in rows.iter_mut().filter_map(Value::as_object_mut).flatten() {
                if !(key.starts_with("temperature_2m") || key.starts_with("apparent_temperature"))
                    || units[key] != "°C"
                {
                    continue;
                }
                let Some(n) = v.as_f64().and_then(whole_degrees) else {
                    continue;
                };
                self.degrees.insert(n);
                *v = json!(n);
                changed = true;
            }
        }
        if changed {
            *result = data.to_string();
        }
    }

    fn signed(&self, scene: Scene) -> Scene {
        let Scene::Temperature(n) = scene else {
            return scene;
        };
        if self.degrees.contains(&n) || !self.degrees.contains(&-n) {
            return scene;
        }
        log::info!("weather: corrected model sign from forecast");
        Scene::Temperature(-n)
    }
}

pub(super) fn whole_degrees(n: f64) -> Option<i8> {
    let n = n.round();
    (-99.0..=99.0).contains(&n).then_some(n as i8)
}

fn temperature(n: i16) -> Scene {
    if n % 10 == 0 {
        Scene::Temperature((n / 10) as i8)
    } else {
        Scene::Tenths(n)
    }
}

fn scene(cue: &Value, indoor: bool) -> Option<Scene> {
    let value = &cue["value"];
    Some(match cue["show"].as_str()? {
        "temperature" if !indoor => Scene::Temperature(whole_degrees(value.as_f64()?)?),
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
        let words = Words::answer(speech)
            .lexical()
            .map(|(_, w)| w.to_owned())
            .collect::<Vec<_>>();
        let mut selected = Readings::default();
        let mut cues = vec![];
        let mut cursor = 0;
        for cue in data.iter().take(64) {
            let (Some(scene), Some(phrase)) = (scene(cue, home.is_some()), cue["phrase"].as_str())
            else {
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
        let mut data = json!({
            "current":{"temperature_2m":-50.8,"apparent_temperature":-55.4,"cloud_cover":51},
            "current_units":{"temperature_2m":"°C","apparent_temperature":"°C","cloud_cover":"%"},
            "daily":[{"temperature_2m_max":null},{"temperature_2m_max":-21},{"temperature_2m_max":-32}],
            "daily_units":{"temperature_2m_max":"°C"},
            "hourly":[{"temperature_2m":-0.5,"apparent_temperature":51},{"temperature_2m":-1},{"temperature_2m":2}],
            "hourly_units":{"temperature_2m":"°C","apparent_temperature":"°F"}
        })
        .to_string();
        f.prepare(&mut data);
        let rounded: Value = serde_json::from_str(&data).unwrap();
        assert_eq!(rounded["current"]["temperature_2m"], -51);
        assert_eq!(rounded["current"]["apparent_temperature"], -55);
        assert_eq!(
            rounded["hourly"],
            json!([{"temperature_2m":-1,"apparent_temperature":51},{"temperature_2m":-1},{"temperature_2m":2}])
        );
        assert_eq!(f.signed(Temperature(51)), Temperature(-51));
        assert_eq!(f.signed(Temperature(55)), Temperature(-55));
        assert_eq!(f.signed(Temperature(1)), Temperature(-1));
        assert_eq!(f.signed(Temperature(32)), Temperature(-32));
        assert_eq!(f.signed(Temperature(-2)), Temperature(2));
        assert_eq!(f.signed(Humidity(51)), Humidity(51));
        f.prepare(&mut "unknown response format".into());
        f.prepare(
            &mut r#"{"current":{"temperature_2m":51},"current_units":{"temperature_2m":"°C"}}"#
                .into(),
        );
        assert_eq!(f.signed(Temperature(51)), Temperature(51));
        assert_eq!(f.signed(Temperature(-51)), Temperature(-51));
    }

    #[test]
    fn outdoor_speech_and_pictures_round_once_and_preserve_unrelated_values() {
        let mut report = json!({
            "current":{"temperature_2m":2.3,"apparent_temperature":-0.4,"wind_speed_10m":2.3,"relative_humidity_2m":76},
            "current_units":{"temperature_2m":"°C","apparent_temperature":"°C","wind_speed_10m":"m/s","relative_humidity_2m":"%"},
            "hourly":[{"temperature_2m":-2.5},{"temperature_2m":-0.5},{"temperature_2m":-0.49},{"temperature_2m":0.49},{"temperature_2m":0.5},{"temperature_2m":2.5},{"temperature_2m":null}],
            "hourly_units":{"temperature_2m":"°C"},
            "daily":[{"temperature_2m_min":-2.7,"apparent_temperature_max":10.3,"sunrise":"06:25"}],
            "daily_units":{"temperature_2m_min":"°C","apparent_temperature_max":"°C","sunrise":"iso8601"}
        }).to_string();
        Forecast::default().prepare(&mut report);
        let data: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(
            data["current"],
            json!({"temperature_2m":2,"apparent_temperature":0,"wind_speed_10m":2.3,"relative_humidity_2m":76})
        );
        assert_eq!(
            data["hourly"],
            json!([{"temperature_2m":-3},{"temperature_2m":-1},{"temperature_2m":0},{"temperature_2m":0},{"temperature_2m":1},{"temperature_2m":3},{"temperature_2m":null}])
        );
        assert_eq!(
            data["daily"],
            json!([{"temperature_2m_min":-3,"apparent_temperature_max":10,"sunrise":"06:25"}])
        );
        for (n, expected) in [
            (-52.5, -53),
            (-0.49, 0),
            (-0.5, -1),
            (0.5, 1),
            (2.3, 2),
            (2.49, 2),
            (10.5, 11),
        ] {
            assert_eq!(
                scene(&json!({"show":"temperature","value":n}), false),
                Some(Temperature(expected))
            );
        }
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
        let many = Value::Array(vec![
            json!({"phrase":"one","show":"rain","value":null});
            100
        ]);
        let script = Script::parse(&"one ".repeat(100), &many, None, None).unwrap();
        assert_eq!(script.cues.len(), 64);
    }

    #[test]
    fn all_displayable_tenths_and_humidity_values_roundtrip() {
        for n in -999..=999 {
            let value = f64::from(n) / 10.0;
            let picture = scene(&json!({"show":"temperature","value":value}), true).unwrap();
            assert_eq!(picture.tenths(), Some(n));
            assert_eq!(matches!(picture, Temperature(_)), n % 10 == 0);
        }
        for n in 0..=100 {
            assert_eq!(
                scene(&json!({"show":"humidity","value":n}), false),
                Some(Humidity(n))
            );
        }
    }
}
