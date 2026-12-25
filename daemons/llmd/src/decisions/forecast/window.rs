//! Bounded intervals with local calendar dates from Open-Meteo. Never
//! substitute daily rain probabilities for an hourly data series.
use super::{degrees, Period};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Window {
    Morning,
    Afternoon,
    Evening,
    Dayparts,
    Hourly,
    NextHours(u8),
    Outlook,
    Week,
    Weekend,
}

impl Window {
    pub(in crate::decisions) fn hourly(self) -> bool {
        matches!(
            self,
            Self::Morning
                | Self::Afternoon
                | Self::Evening
                | Self::Hourly
                | Self::NextHours(_)
                | Self::Dayparts
        )
    }

    pub(in crate::decisions) fn single_part(self) -> bool {
        matches!(self, Self::Morning | Self::Afternoon | Self::Evening)
    }

    pub(super) fn report(
        self,
        period: Period,
        data: &Value,
        rain_protection: bool,
    ) -> Option<String> {
        let days = data["daily"].as_array()?;
        if self.hourly() {
            let (index, label) = period.local_day(days)?;
            if data["hourly_units"]["temperature_2m"] != "°C"
                || data["hourly_units"]["precipitation_probability"] != "%"
            {
                return None;
            }
            let date = days.get(index)?["time"].as_str()?;
            let series = data["hourly"].as_array()?;
            if let Self::NextHours(n) = self {
                let first = data["current"]["time"].as_str()?.get(..13)?;
                let start = series
                    .iter()
                    .position(|v| v["time"].as_str().is_some_and(|s| s.starts_with(first)))?;
                let rows = series.get(start..start + usize::from(n))?;
                let first = format!("{first}:00")
                    .parse::<jiff::civil::DateTime>()
                    .ok()?;
                let mut out = Vec::new();
                for (offset, row) in rows.iter().enumerate() {
                    let wanted = first
                        .checked_add(jiff::Span::new().hours(offset as i64))
                        .ok()?;
                    let h = wanted.hour();
                    if !row["time"]
                        .as_str()?
                        .starts_with(&format!("{}T{h:02}:", wanted.date()))
                    {
                        return None;
                    }
                    let temp = degrees(&row["temperature_2m"])?;
                    let pct = probability(row, "precipitation_probability")?;
                    out.push(format!("в {h}:00 {temp} °C, {pct}%"));
                }
                return Some(format!(
                    "Ближайшие часы, температура и вероятность осадков. {}.",
                    out.join(", ")
                ));
            }
            if self == Self::Dayparts {
                let mut out = Vec::new();
                for part in [Self::Morning, Self::Afternoon, Self::Evening] {
                    out.push(part.report(period, data, false)?);
                }
                return Some(out.join(" "));
            }
            if self == Self::Hourly {
                let mut hours = Vec::new();
                let first = if index == 0 {
                    let now = data["current"]["time"]
                        .as_str()?
                        .strip_prefix(date)?
                        .strip_prefix('T')?;
                    now.get(..2)?.parse::<u8>().ok()?
                } else {
                    0
                };
                for sample in series {
                    let Some(local) = sample["time"].as_str()?.strip_prefix(date) else {
                        continue;
                    };
                    let h = local.strip_prefix('T')?.get(..2)?.parse::<u8>().ok()?;
                    if h < first {
                        continue;
                    }
                    let t = degrees(&sample["temperature_2m"])?;
                    let chance = probability(sample, "precipitation_probability")?;
                    if h > 23 {
                        return None;
                    }
                    hours.push(format!("В {h}:00 {t} °C, {chance}%"));
                }
                if hours.is_empty() {
                    return None;
                }
                return Some(format!(
                    "{label} по часам, температура и вероятность осадков. {}.",
                    hours.join(". ")
                ));
            }
            let (start, part) = match self {
                Self::Morning => (6, "утром"),
                Self::Afternoon => (12, "днём"),
                Self::Evening => (18, "вечером"),
                _ => return None,
            };
            let mut low = i64::MAX;
            let mut high = i64::MIN;
            let mut chance = 0;
            for h in start..start + 6 {
                let key = format!("{date}T{h:02}:00");
                let sample = series
                    .iter()
                    .find(|r| r["time"].as_str().is_some_and(|s| s.starts_with(&key)))?;
                let temp = degrees(&sample["temperature_2m"])?;
                low = low.min(temp);
                high = high.max(temp);
                chance = chance.max(probability(sample, "precipitation_probability")?);
            }
            let rain = if chance == 0 {
                "Осадки не ожидаются.".to_owned()
            } else {
                format!("Вероятность осадков до {chance}%.")
            };
            if rain_protection {
                return Some(format!(
                    "{label} {part}. {rain} {}",
                    super::rain_advice(chance)
                ));
            }
            return Some(format!("{label} {part} от {low} до {high} °C. {rain}"));
        }
        if data["daily_units"]["temperature_2m_min"] != "°C"
            || data["daily_units"]["temperature_2m_max"] != "°C"
            || data["daily_units"]["precipitation_probability_max"] != "%"
        {
            return None;
        }
        let first = days.first()?["time"]
            .as_str()?
            .parse::<jiff::civil::Date>()
            .ok()?;
        let (offset, count, label) = match self {
            Self::Week => (0, 7, "В ближайшие семь дней"),
            Self::Outlook => (0, 7, ""),
            Self::Weekend => (
                (12 - first.weekday().to_monday_zero_offset() as usize) % 7,
                2,
                "В субботу и воскресенье",
            ),
            _ => return None,
        };
        let mut low = i64::MAX;
        let mut high = i64::MIN;
        let mut wettest = None;
        let mut daily = Vec::new();
        for i in offset..offset + count {
            let day = days.get(i)?;
            let date = first.checked_add(jiff::Span::new().days(i as i64)).ok()?;
            if day["time"] != date.to_string() {
                return None;
            }
            let min = degrees(&day["temperature_2m_min"])?;
            let max = degrees(&day["temperature_2m_max"])?;
            if min > max {
                return None;
            }
            low = low.min(min);
            high = high.max(max);
            let pct = probability(day, "precipitation_probability_max")?;
            if self == Self::Outlook {
                let condition = super::condition(day)?;
                daily.push(format!(
                    "{} ({date}) {condition}, {min}…{max} °C, {pct}%",
                    date.strftime("%A")
                ));
            }
            if wettest.is_none_or(|(p, _)| pct > p) {
                wettest = Some((pct, date));
            }
        }
        if self == Self::Outlook {
            return Some(format!("Местные даты от сегодняшней, температура и вероятность осадков. Используй только запрошенные дни из реплики пользователя. Укажи каждый из них отдельно. Не перечисляй остальные дни. Если нужного дня нет, скажи об этом. {}", daily.join(". ")));
        }
        let (pct, date) = wettest?;
        let day = super::ON_DAY[date.weekday().to_monday_zero_offset() as usize].to_lowercase();
        let rain = if pct == 0 {
            "Осадки не ожидаются.".to_owned()
        } else {
            format!("Максимальная вероятность осадков {day}, {pct}%.")
        };
        Some(format!("{label} от {low} до {high} °C. {rain}"))
    }
}

fn probability(row: &Value, key: &str) -> Option<u64> {
    row[key].as_u64().filter(|&p| p <= 100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hourly_output_skips_elapsed_hours_and_other_dates() {
        let data = json!({
            "daily":[{"time":"2026-12-24"}],
            "current":{"time":"2026-12-24T22:30+02:00"},
            "hourly_units":{"temperature_2m":"°C","precipitation_probability":"%"},
            "hourly":[
                {"time":"2026-12-24T21:00+02:00","temperature_2m":33,"precipitation_probability":99},
                {"time":"2026-12-24T22:00+02:00","temperature_2m":16,"precipitation_probability":7},
                {"time":"2026-12-24T23:00+02:00","temperature_2m":15,"precipitation_probability":14},
                {"time":"2026-12-25T00:00+02:00","temperature_2m":33,"precipitation_probability":99}
            ]
        });
        let text = Window::Hourly.report(Period::Today, &data, false).unwrap();
        assert!(
            text.contains("22:00 16 °C, 7%")
                && text.contains("23:00 15 °C, 14%")
                && !text.contains("99%")
        );
    }

    #[test]
    fn hourly_range_selects_the_local_day_and_requires_six_real_samples() {
        let hours: Vec<_> = (6..=12)
            .map(|h| {
                json!({
                    "time":format!("2026-12-25T{h:02}:00+02:00"),
                    "temperature_2m":h, "precipitation_probability":h * 5
                })
            })
            .collect();
        let mut data = json!({"daily":[{"time":"2026-12-24"},{"time":"2026-12-25"}],
            "hourly":hours,"hourly_units":{"temperature_2m":"°C","precipitation_probability":"%"}});
        let report = Window::Morning
            .report(Period::Tomorrow, &data, false)
            .unwrap();
        assert!(report.contains("Завтра утром от 6 до 11") && report.contains("55%"));
        let advice = Window::Morning.report(Period::Friday, &data, true).unwrap();
        assert!(
            advice.contains("В пятницу утром")
                && advice.contains("55%")
                && advice.contains("Лучше взять зонт")
        );
        assert!(!advice.contains("60%"));
        assert!(Window::Morning
            .report(Period::Today, &data, false)
            .is_none());
        data["hourly"][3]["precipitation_probability"] = json!(101);
        assert!(Window::Morning
            .report(Period::Tomorrow, &data, false)
            .is_none());
    }

    #[test]
    fn weekend_and_week_do_not_use_the_same_days_or_accept_incomplete_data() {
        let days: Vec<_> = (0..7).map(|i|json!({
            "time":format!("2026-12-{}",24+i),
            "temperature_2m_min":i, "temperature_2m_max":10+i, "precipitation_probability_max":10*i
        })).collect();
        let mut data = json!({"daily":days,"daily_units":{"temperature_2m_min":"°C","temperature_2m_max":"°C","precipitation_probability_max":"%"}});
        let weekend = Window::Weekend.report(Period::Today, &data, false).unwrap();
        assert!(weekend.contains("от 2 до 13") && weekend.contains("в воскресенье, 30%"));
        let week = Window::Week.report(Period::Today, &data, false).unwrap();
        assert!(week.contains("от 0 до 16") && week.contains("в среду, 60%"));
        data["daily"][3]["time"] = json!("2026-12-28");
        assert!(Window::Weekend
            .report(Period::Today, &data, false)
            .is_none());
        assert!(Window::Week.report(Period::Today, &data, false).is_none());
    }
}

#[cfg(test)]
mod interval_tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn rolling_hours_cross_midnight_without_fabricating_missing_samples() {
        let mut data = json!({
            "current":{"time":"2026-12-24T23:15+02:00"},
            "daily":[{"time":"2026-12-24"}],
            "hourly_units":{"temperature_2m":"°C","precipitation_probability":"%"},
            "hourly":[
                {"time":"2026-12-24T22:00","temperature_2m":33,"precipitation_probability":99},
                {"time":"2026-12-24T23:00","temperature_2m":9,"precipitation_probability":0},
                {"time":"2026-12-25T00:00","temperature_2m":7,"precipitation_probability":1},
                {"time":"2026-12-25T01:00","temperature_2m":5,"precipitation_probability":10}]
        });
        let hours = Window::NextHours(3);
        let s = hours.report(Period::Today, &data, false).unwrap();
        assert!(
            s.contains("23:00") && s.contains("0:00") && s.contains("1:00") && !s.contains("99%")
        );
        data["hourly"][2]["time"] = json!("2026-12-25T02:00");
        assert!(hours.report(Period::Today, &data, false).is_none());
    }
}
