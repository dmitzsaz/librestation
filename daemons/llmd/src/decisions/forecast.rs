//! Forecasts use only the two existing read-only Open-Meteo bindings.
//! Never derive a city from the speaker's time zone.
use crate::{mcp::Catalog, Place};
use ls_ipc::valid_place_name as valid_name;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
mod window;
pub(super) use window::Window;

const BUDGET: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Period {
    Now,
    Today,
    Tomorrow,
    DayAfterTomorrow,
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl Period {
    pub(super) const WEEK: [Self; 7] = [
        Self::Monday,
        Self::Tuesday,
        Self::Wednesday,
        Self::Thursday,
        Self::Friday,
        Self::Saturday,
        Self::Sunday,
    ];

    pub(super) fn named(self) -> bool {
        Self::WEEK.contains(&self)
    }

    // Open-Meteo's first day uses the requested city's calendar. Do not
    // use the speaker's clock, which can be a day ahead or behind.
    fn local_day(self, days: &[Value]) -> Option<(usize, &'static str)> {
        let named = match self {
            Self::Now => return None,
            Self::Today => return Some((0, "Сегодня")),
            Self::Tomorrow => return Some((1, "Завтра")),
            Self::DayAfterTomorrow => return Some((2, "Послезавтра")),
            named => named,
        };
        let weekday = Self::WEEK.iter().position(|&day| day == named)?;
        let first = days.first()?["time"]
            .as_str()?
            .parse::<jiff::civil::Date>()
            .ok()?;
        let i = (weekday + 7 - first.weekday().to_monday_zero_offset() as usize) % 7;
        let wanted = first.checked_add(jiff::Span::new().days(i as i64)).ok()?;
        if days.get(i)?["time"] != wanted.to_string() {
            return None;
        }
        Some((i, ON_DAY[weekday]))
    }
}

const ON_DAY: [&str; 7] = [
    "В понедельник",
    "Во вторник",
    "В среду",
    "В четверг",
    "В пятницу",
    "В субботу",
    "В воскресенье",
];

#[derive(Debug, PartialEq, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Current {
    Include,
    Detailed,
}

/// Where to look if no city is named.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Fallback {
    PreviousOrLocal,
    Local,
    /// Only a region is known, or the words contradict each other.
    Ask,
}

#[derive(Debug, PartialEq, Clone)]
pub(crate) struct Request {
    pub(super) period: Period,
    pub(super) city: Option<String>,
    pub(super) rain_protection: bool,
    pub(super) window: Option<Window>,
    pub(super) current: Option<Current>,
    fallback: Fallback,
    coords: Option<(f64, f64)>,
}

pub(crate) enum Report {
    Forecast(String),
    Clarify,
    Unavailable,
}

pub(crate) struct Lookup {
    pub id: String,
    /// What the user said.
    pub text: String,
    pub request: Request,
    pub result: mpsc::Receiver<Report>,
    _live: Arc<()>,
}

impl Lookup {
    pub fn start(id: String, text: String, request: Request, catalog: Catalog) -> Self {
        let (send, result) = mpsc::channel();
        let req = request.clone();
        let start = Instant::now();
        let live = Arc::new(());
        let current = Arc::downgrade(&live);
        std::thread::spawn(move || {
            let _ = send.send(req.answer(&catalog, start, || current.strong_count() != 0));
        });
        Self {
            id,
            text,
            request,
            result,
            _live: live,
        }
    }
}

impl Request {
    pub(super) fn new(city: Option<String>, period: Period) -> Self {
        Self {
            period,
            city,
            rain_protection: false,
            window: None,
            current: None,
            fallback: Fallback::PreviousOrLocal,
            coords: None,
        }
    }

    pub(crate) fn same_lookup(&self, other: &Self) -> bool {
        if self == other {
            return true;
        }
        let (Some(a), Some(b)) = (&self.city, &other.city) else {
            return false;
        };
        let same_city = a.to_lowercase() == b.to_lowercase();
        same_city
            && Self {
                city: other.city.clone(),
                ..self.clone()
            } == *other
    }

    pub(super) fn scope(&mut self, scope: &str) {
        self.fallback = match scope {
            "local" => Fallback::Local,
            "region" => Fallback::Ask,
            _ => Fallback::PreviousOrLocal,
        };
    }

    pub fn located(&self) -> bool {
        self.city.is_some() || self.coords.is_some()
    }

    pub(super) fn set_window(&mut self, window: Window) -> Option<()> {
        // The hours to come are counted from now.
        if matches!(window, Window::NextHours(_))
            && !matches!(self.period, Period::Today | Period::Now)
        {
            return None;
        }
        if self.period == Period::Now {
            self.period = Period::Today;
        }
        self.window = Some(window);
        Some(())
    }

    pub(super) fn for_rain_protection(&mut self) {
        self.rain_protection = true;
        // The current reading has humidity, not the chance of precipitation.
        if self.period == Period::Now {
            self.period = Period::Today;
        }
    }

    /// "А завтра?" is about the same city, "А в Риме?" about the same day.
    pub(super) fn inherit(&mut self, previous: &Self, same_period: bool) {
        let moved = self.city.is_some();
        if !self.located() && self.fallback == Fallback::PreviousOrLocal {
            self.city.clone_from(&previous.city);
            self.coords = previous.coords;
            if previous.fallback == Fallback::Ask {
                // The city is still not known: "Погода на Сицилии", "На завтра".
                self.fallback = Fallback::Ask;
            }
        }
        if !same_period || self.window.is_some() {
            return;
        }
        self.current = self.current.or(previous.current);
        // "А в Лондоне?" is about the umbrella too, "сколько градусов?" is not.
        if moved && previous.rain_protection {
            self.for_rain_protection();
        }
        // Advice about the rain is for one day or a part of it.
        self.window = previous
            .window
            .filter(|w| !self.rain_protection || w.single_part());
    }

    pub fn local(&mut self, place: &Place) {
        if !self.located() && self.fallback != Fallback::Ask {
            self.city = place.city.clone().filter(|s| valid_name(s));
            self.coords = place.coords;
        }
    }

    fn answer(&self, catalog: &Catalog, start: Instant, active: impl Fn() -> bool) -> Report {
        let deadline = start + BUDGET;
        let result = self.lookup(|name, args| {
            if !active() {
                return None;
            }
            let step = Instant::now();
            let response = catalog
                .call_until(name, &args, Some(deadline))
                .map_err(|_| "mcp")
                .and_then(|s| serde_json::from_str(&s).map_err(|_| "invalid_json"));
            let stage = if name.ends_with("search_locations") {
                "geocode"
            } else {
                "forecast"
            };
            log::info!(
                "weather: stage={stage} elapsed_ms={} success={} status={}",
                step.elapsed().as_millis(),
                response.is_ok(),
                response.as_ref().err().copied().unwrap_or("ok")
            );
            response.ok()
        });
        log::info!(
            "weather: lookup_ms={} forecast={}",
            start.elapsed().as_millis(),
            matches!(result, Some(Report::Forecast(_)))
        );
        result.unwrap_or(Report::Unavailable)
    }

    fn lookup(&self, call: impl Fn(&str, Value) -> Option<Value>) -> Option<Report> {
        let mut city = self.city.clone().unwrap_or_default();
        let (lat, lon) = if let Some(coords) = self.coords {
            coords
        } else {
            let lang = if city.chars().any(|c| ('А'..='я').contains(&c)) {
                "ru"
            } else {
                "en"
            };
            let search = |hint: &str| {
                let args = json!({"name":hint,"language":lang,"count":5});
                call("mcp__open-meteo__openmeteo_search_locations", args)
            };
            let forms = search_forms(&city);
            let mut hint = forms[0].clone();
            let mut result = search(&hint)?;
            if city.ends_with(['и', 'ы'])
                && hint != city.to_lowercase()
                && !result["results"].as_array()?.iter().any(|e| {
                    e["name"]
                        .as_str()
                        .is_some_and(|s| forms.contains(&s.to_lowercase()))
                })
            {
                result = search(&city)?;
            }
            if result["results"].as_array()?.is_empty() {
                // Some transliterations duplicate a consonant. Only try a
                // spelling variant after an explicit empty geocoder result.
                let mut chars: Vec<_> = hint.chars().collect();
                chars.dedup_by(|a, b| a == b && ('а'..='я').contains(a));
                let simpler: String = chars.into_iter().collect();
                if simpler != hint && valid_name(&simpler) {
                    hint = simpler;
                    city = hint.clone();
                    result = search(&hint)?;
                }
            }
            let results = result["results"].as_array()?;
            let Some(e) = resolve(&city, results) else {
                return Some(Report::Clarify);
            };
            city = e["name"].as_str()?.to_owned();
            let namesake = |r: &Value| r["name"] == e["name"] && r["country"] != e["country"];
            if let (Some(country), true) = (e["country"].as_str(), results.iter().any(namesake)) {
                city = format!("{city}, {country}");
            }
            (e["latitude"].as_f64()?, e["longitude"].as_f64()?)
        };
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return None;
        }
        // A single small response also answers "а завтра?" for this location.
        let mut args = json!({
            "latitude":lat,"longitude":lon,"timezone":"auto","forecast_days":3,"temperature_unit":"celsius",
            "daily_variables":["temperature_2m_min","temperature_2m_max","weather_code","precipitation_probability_max"],
            "current_variables":["temperature_2m","weather_code","relative_humidity_2m"]
        });
        if self.current == Some(Current::Detailed) {
            args["current_variables"] = json!([
                "temperature_2m",
                "weather_code",
                "relative_humidity_2m",
                "apparent_temperature",
                "wind_speed_10m"
            ]);
        }
        if self.period.named() {
            args["forecast_days"] = json!(7);
        }
        if let Some(window) = self.window {
            if window.hourly() {
                args["hourly_variables"] = json!(["temperature_2m", "precipitation_probability"]);
            } else {
                args["forecast_days"] = json!(8);
            }
        }
        let v = call("mcp__open-meteo__openmeteo_get_forecast", args)?;
        let mut location = if city.is_empty() {
            String::new()
        } else {
            format!("{city}. ")
        };
        if self.period == Period::Now || self.current.is_some() {
            let c = &v["current"];
            let units = &v["current_units"];
            if units["temperature_2m"] != "°C" || units["relative_humidity_2m"] != "%" {
                return None;
            }
            let humidity = c["relative_humidity_2m"].as_u64().filter(|p| *p <= 100)?;
            location.push_str(&format!(
                "Сейчас {}, {} °C, влажность воздуха {humidity}%.",
                condition(c)?,
                degrees(&c["temperature_2m"])?
            ));
            if self.current == Some(Current::Detailed) {
                if units["apparent_temperature"] != "°C" || units["wind_speed_10m"] != "km/h" {
                    return None;
                }
                let feels = degrees(&c["apparent_temperature"])?;
                let wind = c["wind_speed_10m"]
                    .as_f64()
                    .filter(|v| (0.0..=500.0).contains(v))?
                    / 3.6;
                let wind = format!("{wind:.1}").replace('.', ",");
                location.push_str(&format!(" Ощущается как {feels} °C, ветер {wind} м/с."));
            }
            if self.period == Period::Now {
                return Some(Report::Forecast(location));
            }
            location.push(' ');
        }
        if let Some(window) = self.window {
            let report = window.report(self.period, &v, self.rain_protection)?;
            return Some(Report::Forecast(format!("{location}{report}")));
        }
        let days = v["daily"].as_array()?;
        let (index, when) = self.period.local_day(days)?;
        let text = {
            let d = days.get(index)?;
            let low = degrees(&d["temperature_2m_min"])?;
            let high = degrees(&d["temperature_2m_max"])?;
            if low > high
                || v["daily_units"]["precipitation_probability_max"] != "%"
                || v["daily_units"]["temperature_2m_min"] != "°C"
                || v["daily_units"]["temperature_2m_max"] != "°C"
            {
                return None;
            }
            let pct = d["precipitation_probability_max"]
                .as_u64()
                .filter(|p| *p <= 100)?;
            let sky = condition(d)?;
            if self.rain_protection {
                let advice = match d["weather_code"].as_u64()? {
                    71 | 73 | 75 | 77 | 85 | 86 => "Лучше надеть непромокаемую куртку.",
                    51..=67 | 80..=82 | 95..=99 => "Лучше взять зонт или дождевик.",
                    _ => rain_advice(pct),
                };
                format!("{location}{when} {sky}, вероятность осадков {pct}%. {advice}")
            } else {
                format!(
                    "{location}{when} {sky}, от {low} до {high} °C. Вероятность осадков {pct}%."
                )
            }
        };
        Some(Report::Forecast(text))
    }
}
/// The town with this name. None if there is no such town.
fn resolve<'a>(city: &str, results: &'a [Value]) -> Option<&'a Value> {
    let named = |e: &Value, name: &str| {
        e["name"]
            .as_str()
            .is_some_and(|s| s.to_lowercase() == name.to_lowercase())
    };
    let towns = results.iter().filter(|e| {
        let code = e["feature_code"].as_str();
        code.is_none_or(|code| code.starts_with("PPL"))
    });
    let forms = search_forms(city);
    let (exact, inflected): (Vec<_>, Vec<_>) = towns
        .filter(|e| forms.iter().any(|form| named(e, form)))
        .partition(|e| named(e, city));
    // An unchanged name outranks inflection guesses. Namesakes are told
    // apart by their size, and the answer says which country it is.
    let places = if exact.is_empty() { inflected } else { exact };
    places.into_iter().rev().max_by_key(|e| {
        let capital = e["feature_code"] == "PPLC";
        (capital, e["population"].as_u64())
    })
}

/// After these letters the endings are spelled with и, not ы.
fn soft(stem: &str) -> bool {
    stem.ends_with(['г', 'к', 'х', 'ж', 'ч', 'ш', 'щ'])
}

// The model supplies the complete span as spoken. Use inflection only
// to search, then require a full matching name among populated places.
fn search_forms(name: &str) -> Vec<String> {
    let lower = name.to_lowercase();
    let mut words = lower.split_whitespace().collect::<Vec<_>>();
    let Some(last) = words.pop() else {
        return vec![lower];
    };
    let mut prefix = String::new();
    for word in words {
        if let Some(base) = word.strip_suffix("ем") {
            prefix.push_str(&format!("{base}ий "));
        } else if let Some(base) = word.strip_suffix("ом") {
            let end = if soft(base) { "ий" } else { "ый" };
            prefix.push_str(&format!("{base}{end} "));
        } else if let Some(base) = word.strip_suffix("ых") {
            prefix.push_str(&format!("{base}ые "));
        } else if let Some(base) = word.strip_suffix("их") {
            prefix.push_str(&format!("{base}ие "));
        } else {
            prefix.push_str(word);
            prefix.push(' ');
        }
    }
    let mut forms = Vec::new();
    if let Some((head, tail)) = last.split_once('-').filter(|(h, _)| h.ends_with('е')) {
        forms.push(format!("{prefix}{}-{tail}", head.trim_end_matches('е')));
    } else if let Some(stem) = last.strip_suffix("ае") {
        forms.push(format!("{prefix}{stem}ай"));
    } else if let Some(stem) = last.strip_suffix("ии") {
        forms.push(format!("{prefix}{stem}ия"));
    } else if let Some(stem) = last.strip_suffix("ах") {
        let end = if soft(stem) { "и" } else { "ы" };
        forms.push(format!("{prefix}{stem}{end}"));
    } else if let Some(stem) = last.strip_suffix("ях") {
        forms.push(format!("{prefix}{stem}и"));
    } else if last.chars().count() > 3 {
        if let Some(stem) = last.strip_suffix(['е', 'и', 'ы']) {
            let stem = format!("{prefix}{stem}");
            forms.extend([
                stem.clone(),
                format!("{stem}а"),
                format!("{stem}я"),
                format!("{stem}ь"),
                format!("{stem}й"),
            ]);
        }
    }
    forms.push(lower);
    forms
}

fn rain_advice(chance: u64) -> &'static str {
    match chance {
        50.. => "Лучше взять зонт или дождевик.",
        20.. => "Зонт можно взять на всякий случай.",
        _ => "Зонт вряд ли понадобится.",
    }
}

fn degrees(v: &Value) -> Option<i64> {
    v.as_f64()
        .filter(|n| (-100.0..100.0).contains(n))
        .map(|n| n.round() as i64)
}
fn condition(v: &Value) -> Option<&'static str> {
    Some(match v["weather_code"].as_u64()? {
        0 => "ясно",
        1 => "преимущественно ясно",
        2 => "переменная облачность",
        3 => "пасмурно",
        45 | 48 => "туман",
        51 | 53 | 55 => "морось",
        56 | 57 | 66 | 67 => "ледяной дождь",
        61 | 63 | 65 => "дождь",
        71 | 73 | 75 | 77 | 85 | 86 => "снег",
        80..=82 => "ливни",
        95 | 96 | 99 => "гроза",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekdays_use_the_requested_locations_calendar_including_today() {
        let monday = "2026-12-28".parse::<jiff::civil::Date>().unwrap();
        for start in 0..7 {
            let mut days: Vec<_> = (0..7)
                .map(|offset| {
                    let date = monday
                        .checked_add(jiff::Span::new().days((start + offset) as i64))
                        .unwrap();
                    json!({"time":date.to_string()})
                })
                .collect();
            for (day, period) in Period::WEEK.into_iter().enumerate() {
                let index = (day + 7 - start) % 7;
                assert_eq!(period.local_day(&days).unwrap().0, index);
                assert_eq!(period.local_day(&days[..index]), None);
            }
            days[6]["time"] = days[5]["time"].clone();
            assert_eq!(Period::WEEK[(start + 6) % 7].local_day(&days), None);
        }
    }

    #[test]
    fn a_named_evening_needs_all_six_hours_even_on_the_last_day() {
        let mut req = Request::new(Some("York".into()), Period::Wednesday);
        req.coords = Some((53.96, -1.08));
        req.set_window(Window::Evening).unwrap();
        let days: Vec<_> = (24..=30)
            .map(|d| json!({"time":format!("2026-12-{d}")}))
            .collect();
        let hours: Vec<_> = (0..168)
            .map(|h| {
                json!({
                    "time":format!("2026-12-{}T{:02}:00+00:00",24+h/24,h%24),
                    "temperature_2m":h/24,"precipitation_probability":h%24
                })
            })
            .collect();
        let mut data = json!({"daily":days,"hourly":hours,
            "hourly_units":{"temperature_2m":"°C","precipitation_probability":"%"}});
        let run = |data: &Value| {
            req.lookup(|name, args| {
                assert!(name.ends_with("get_forecast"));
                assert_eq!(args["forecast_days"], 7);
                assert!(args["hourly_variables"].is_array());
                Some(data.clone())
            })
        };
        let Some(Report::Forecast(text)) = run(&data) else {
            panic!()
        };
        assert!(text.contains("В среду вечером от 6 до 6") && text.contains("23%"));
        data["hourly"].as_array_mut().unwrap().pop();
        assert!(run(&data).is_none());
    }

    #[test]
    fn detail_units_are_checked_and_combined_requests_share_one_lookup() {
        let mut req = Request::new(None, Period::Today);
        req.current = Some(Current::Detailed);
        req.coords = Some((35.1, 33.2));
        let calls = std::cell::Cell::new(0);
        let mut data = json!({
            "current":{"temperature_2m":12,"apparent_temperature":10,"weather_code":1,"relative_humidity_2m":64,"wind_speed_10m":9},
            "current_units":{"temperature_2m":"°C","apparent_temperature":"°C","relative_humidity_2m":"%","wind_speed_10m":"km/h"},
            "daily":[{"temperature_2m_min":6,"temperature_2m_max":17,"weather_code":3,"precipitation_probability_max":22}],
            "daily_units":{"temperature_2m_min":"°C","temperature_2m_max":"°C","precipitation_probability_max":"%"}
        });
        let Some(Report::Forecast(text)) = req.lookup(|_, _| {
            calls.set(calls.get() + 1);
            Some(data.clone())
        }) else {
            panic!()
        };
        assert_eq!(calls.get(), 1);
        for field in ["Сейчас", "Сегодня", "10 °C", "2,5 м/с", "22%"] {
            assert!(text.contains(field), "{text}")
        }
        data["current_units"]["wind_speed_10m"] = json!("mph");
        assert!(req.lookup(|_, _| Some(data.clone())).is_none());
    }

    #[test]
    fn rain_guidance_uses_the_requested_days_precipitation_not_humidity() {
        let mut req = Request::new(None, Period::Tomorrow);
        req.coords = Some((41.89, 12.48));
        req.for_rain_protection();
        for (code, pct, expected) in [
            (0, 3, "вряд ли"),
            (3, 25, "на всякий случай"),
            (3, 50, "Лучше взять"),
            (80, 43, "Лучше взять"),
            (73, 90, "снег"),
        ] {
            let reply=req.lookup(|_,_|Some(json!({
                "current":{"relative_humidity_2m":98},
                "daily":[{},{"temperature_2m_min":3,"temperature_2m_max":9,"weather_code":code,"precipitation_probability_max":pct}],
                "daily_units":{"temperature_2m_min":"°C","temperature_2m_max":"°C","precipitation_probability_max":"%"}
            })));
            let Some(Report::Forecast(text)) = reply else {
                panic!("missing forecast")
            };
            assert!(
                text.contains(expected)
                    && text.contains("Завтра")
                    && text.contains(&format!("{pct}%"))
                    && !text.contains("98%"),
                "{text}"
            );
        }
    }

    #[test]
    fn spoken_location_needs_a_full_match_after_inflection() {
        for (spoken, canonical) in [
            ("Праге", "Прага"),
            ("Вене", "Вена"),
            ("Сочи", "Сочи"),
            ("Ростове-на-Дону", "Ростов-на-Дону"),
            ("Нижнем Новгороде", "Нижний Новгород"),
            ("Ларнаки", "Ларнака"),
            ("Дубае", "Дубай"),
            ("Афинах", "Афины"),
            ("Химках", "Химки"),
            ("Великом Новгороде", "Великий Новгород"),
            ("Набережных Челнах", "Набережные Челны"),
        ] {
            let place = json!({"name":canonical,"feature_code":"PPL"});
            let other = json!({"name":"Соча","feature_code":"PPL"});
            let found = [other, place.clone()];
            assert_eq!(resolve(spoken, &found), Some(&place), "{spoken}");
            let derived = [json!({"name":format!("{canonical}ский"),"feature_code":"PPL"})];
            assert!(resolve(spoken, &derived).is_none());
        }
    }

    #[test]
    fn the_largest_namesake_wins_and_its_country_is_named() {
        let town = |country: &str, population: u64| {
            json!({"name":"York","country":country,"population":population,
                "feature_code":"PPL","latitude":53.96,"longitude":-1.08})
        };
        let airport = json!({"name":"York","feature_code":"AIRP","population":900000});
        let found = [
            town("United States", 45000),
            airport,
            town("United Kingdom", 150000),
        ];
        assert_eq!(resolve("york", &found), Some(&found[2]));
        assert!(resolve("york", &found[1..2]).is_none());
        let capital = json!({"name":"York","feature_code":"PPLC","population":10});
        let with_capital = [found[2].clone(), capital.clone()];
        assert_eq!(resolve("York", &with_capital), Some(&capital));
        // A name as it was said is better than a guess about its ending.
        let towns = [
            json!({"name":"Самар","feature_code":"PPL","population":100000}),
            json!({"name":"Самара","feature_code":"PPL","population":1100000}),
        ];
        assert_eq!(resolve("Самар", &towns), Some(&towns[0]));
        assert_eq!(resolve("Самаре", &towns), Some(&towns[1]));
        let req = Request::new(Some("York".into()), Period::Now);
        let answer = req.lookup(|name, _| {
            Some(if name.ends_with("search_locations") {
                json!({ "results": found })
            } else {
                json!({"current":{"temperature_2m":8,"relative_humidity_2m":80,"weather_code":1},
                    "current_units":{"temperature_2m":"°C","relative_humidity_2m":"%"}})
            })
        });
        assert!(
            matches!(answer, Some(Report::Forecast(s)) if s.starts_with("York, United Kingdom."))
        );
        assert!(matches!(
            req.lookup(|_, _| Some(json!({"results":[]}))),
            Some(Report::Clarify)
        ));
        assert!(req.lookup(|_, _| Some(json!({"error":{}}))).is_none());
    }

    #[test]
    fn a_follow_up_keeps_what_it_does_not_change() {
        let mut before = Request::new(Some("Рим".into()), Period::Friday);
        before.set_window(Window::Evening).unwrap();
        // "А в Лондоне?"
        let mut next = Request::new(Some("Лондоне".into()), Period::Friday);
        next.inherit(&before, true);
        assert_eq!(next.city.as_deref(), Some("Лондоне"));
        assert_eq!(next.window, Some(Window::Evening));
        // "А завтра?"
        let mut next = Request::new(None, Period::Tomorrow);
        next.inherit(&before, false);
        assert_eq!((next.city.as_deref(), next.window), (Some("Рим"), None));
        // "Погода на Сицилии" is neither the last city nor the local one.
        let mut region = Request::new(None, Period::Today);
        region.scope("region");
        region.inherit(&before, false);
        region.local(&Place {
            city: Some("Лондон".into()),
            ..Default::default()
        });
        assert!(!region.located());
        // Rain advice is not given for a whole week.
        let mut week = Request::new(Some("Рим".into()), Period::Today);
        week.set_window(Window::Week).unwrap();
        let mut umbrella = Request::new(None, Period::Today);
        umbrella.for_rain_protection();
        umbrella.inherit(&week, true);
        assert_eq!(umbrella.window, None);
        // "А в Лондоне?" is about the umbrella too, "Сколько градусов?" is not.
        for (city, rain) in [(Some("Лондоне".to_owned()), true), (None, false)] {
            let mut next = Request::new(city, Period::Today);
            next.inherit(&umbrella, true);
            assert_eq!(next.rain_protection, rain);
        }
        // "Погода на Сицилии", "На завтра": the city is still not known.
        let mut later = Request::new(None, Period::Tomorrow);
        later.inherit(&region, false);
        later.local(&Place {
            city: Some("Лондон".into()),
            ..Default::default()
        });
        assert!(!later.located());
    }

    #[test]
    fn a_cancelled_search_cannot_start_a_second_http_call() {
        let mut registry = crate::mcp::Registry::default();
        let (seen, calls) = mpsc::channel();
        registry.mock_weather(move |name, _| {
            seen.send(name.to_owned()).unwrap();
            json!({"results":[{"name":"Quito","latitude":-0.18,"longitude":-78.47}]})
        });
        let req = Request::new(Some("Quito".into()), Period::Now);
        let count = std::cell::Cell::new(0);
        let reply = req.answer(&registry.snapshot(), Instant::now(), || {
            count.set(count.get() + 1);
            count.get() == 1
        });
        assert!(matches!(reply, Report::Unavailable));
        assert_eq!(count.get(), 2);
        assert_eq!(calls.try_recv().unwrap(), "openmeteo_search_locations");
        assert!(calls.try_recv().is_err());
    }

    #[test]
    fn current_and_daily_forecasts_use_the_selected_city_and_real_units() {
        let req = Request::new(Some("Лондоне".into()), Period::Tomorrow);
        let reply=req.lookup(|name,args|match name{
            "mcp__open-meteo__openmeteo_search_locations"=>{
                assert_eq!(args["name"],"лондон");
                Some(json!({"results":[{"name":"Лондон","feature_code":"PPLC","latitude":51.51,"longitude":-0.12},{"name":"Лондон","feature_code":"PPL"}]}))
            },
            "mcp__open-meteo__openmeteo_get_forecast"=>{
                assert_eq!(args["forecast_days"],3);
                assert_eq!(args["latitude"],51.51);
                Some(json!({"daily":[{},{"temperature_2m_min":-2.5,"temperature_2m_max":6.2,"precipitation_probability_max":36,"weather_code":61}],"daily_units":{"temperature_2m_min":"°C","temperature_2m_max":"°C","precipitation_probability_max":"%"}}))
            }
            _=>panic!("{name}")
        });
        assert!(
            matches!(reply,Some(Report::Forecast(s)) if s.contains("Завтра дождь")&&s.contains("-3")&&s.contains("36%"))
        );
        let mut here = Request::new(None, Period::Now);
        here.local(&Place {
            tz: Some("Europe/London".into()),
            ..Default::default()
        });
        assert!(!here.located());
        let req = Request {
            coords: Some((51.5, 0.0)),
            ..here
        };
        let now=req.lookup(|_,_|Some(json!({"current":{"temperature_2m":8.7,"relative_humidity_2m":80,"weather_code":1},"current_units":{"temperature_2m":"°C","relative_humidity_2m":"%"}})));
        assert!(
            matches!(now,Some(Report::Forecast(text)) if text.contains("9 °C") && text.contains("80%"))
        );
        assert!(req.lookup(|_, _| Some(json!({}))).is_none());
    }
}
