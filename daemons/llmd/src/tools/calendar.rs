//! `holidays`: public holidays and observances from iCal feeds: Google's public holiday
//! calendars by region (`ru.russian`, `ru.jewish`, `en.usa`, …; about ten years of dates, one
//! all-day event per date) or any public `.ics` URL. Feeds are cached for 12 hours.

use super::{read, string, UA};
use jiff::civil::Date;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(12 * 3600);
const MAX_DAYS: i32 = 400;
const MAX_EVENTS: usize = 120;

#[derive(Clone, Debug, PartialEq)]
struct Event {
    start: Date,
    /// Exclusive, as in iCal.
    end: Date,
    title: String,
    kind: String,
}

/// Feed URL → (fetched at, events).
type Cache = HashMap<String, (Instant, Vec<Event>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

pub fn holidays(agent: &ureq::Agent, a: &Value, timeout: Duration) -> Result<Value, String> {
    let (url, label) = match string(a, "url") {
        "" => {
            let region = string(a, "region");
            let lang = match string(a, "lang") {
                "" => "ru",
                l => l,
            };
            let ok =
                |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !ok(region) || !ok(lang) {
                return Err(
                    "region is required without url; region and lang are short ids such as russian, jewish, usa / ru, en".into(),
                );
            }
            (
                format!("https://calendar.google.com/calendar/ical/{lang}.{region}%23holiday%40group.v.calendar.google.com/public/basic.ics"),
                format!("{lang}.{region}"),
            )
        }
        u if u.starts_with("https://") || u.starts_with("http://") => {
            (u.to_string(), u.to_string())
        }
        _ => return Err("url must be an http(s) link to an .ics file".into()),
    };
    let today = super::clock::home_today();
    let from = date(a, "from")?.unwrap_or(today);
    let to = date(a, "to")?
        .unwrap_or_else(|| from.checked_add(jiff::Span::new().days(31)).unwrap_or(from));
    if to < from {
        return Err("to is before from".into());
    }
    if (to - from).get_days() > MAX_DAYS {
        return Err(format!("range is limited to {MAX_DAYS} days"));
    }
    let events = feed(agent, &url, timeout)?;
    let mut hits: Vec<&Event> = events
        .iter()
        .filter(|e| e.start <= to && e.end > from)
        .collect();
    hits.sort_by_key(|e| e.start);
    let total = hits.len();
    let list: Vec<Value> = hits
        .into_iter()
        .take(MAX_EVENTS)
        .map(|e| {
            let last = e.end.yesterday().unwrap_or(e.start);
            let mut v = json!({ "date": e.start.to_string(), "weekday": e.start.strftime("%A").to_string(), "title": e.title });
            if last != e.start {
                v["until"] = json!(last.to_string());
            }
            if !e.kind.is_empty() {
                v["kind"] = json!(e.kind);
            }
            v
        })
        .collect();
    Ok(json!({
        "calendar": label, "today": today.to_string(), "from": from.to_string(), "to": to.to_string(),
        "events": list, "truncated": total > MAX_EVENTS,
    }))
}

fn date(a: &Value, field: &str) -> Result<Option<Date>, String> {
    match string(a, field) {
        "" => Ok(None),
        s => s
            .get(..10)
            .unwrap_or(s)
            .parse()
            .map(Some)
            .map_err(|e| format!("{field}: {e} (expected YYYY-MM-DD)")),
    }
}

fn feed(agent: &ureq::Agent, url: &str, timeout: Duration) -> Result<Vec<Event>, String> {
    if let Some((at, ev)) = CACHE.lock().unwrap().as_ref().and_then(|c| c.get(url)) {
        if at.elapsed() < TTL {
            return Ok(ev.clone());
        }
    }
    let response = agent
        .get(url)
        .header("User-Agent", UA)
        .config()
        .timeout_global(Some(timeout))
        .build()
        .call()
        .map_err(|e| format!("calendar: {e}"))?;
    let body = String::from_utf8_lossy(&read(response)?).into_owned();
    let events = parse(&body)?;
    if events.is_empty() {
        return Err("calendar: no events in the feed (wrong region or not an iCal file?)".into());
    }
    let mut cache = CACHE.lock().unwrap();
    let cache = cache.get_or_insert_with(HashMap::new);
    cache.retain(|_, (at, _)| at.elapsed() < TTL);
    cache.insert(url.to_string(), (Instant::now(), events.clone()));
    Ok(events)
}

/// VEVENTs with a DTSTART (date or date-time: the date part is used), SUMMARY and the first
/// line of DESCRIPTION as the kind ("Public holiday", "Observance", "Государственный праздник").
/// A recurring event is an error: only its first date would be found.
fn parse(ics: &str) -> Result<Vec<Event>, String> {
    // Unfold continuation lines (RFC 5545 §3.1).
    let mut lines: Vec<String> = Vec::new();
    for raw in ics.split('\n') {
        let l = raw.strip_suffix('\r').unwrap_or(raw);
        match (
            l.strip_prefix(' ').or_else(|| l.strip_prefix('\t')),
            lines.last_mut(),
        ) {
            (Some(rest), Some(prev)) => prev.push_str(rest),
            _ => lines.push(l.to_string()),
        }
    }
    let mut out = Vec::new();
    let mut cur: Option<(Option<Date>, Option<Date>, String, String)> = None;
    let mut alarm = false;
    for l in &lines {
        match l.as_str() {
            "BEGIN:VEVENT" => cur = Some((None, None, String::new(), String::new())),
            "END:VEVENT" => {
                if let Some((Some(start), end, title, kind)) = cur.take() {
                    let end = end
                        .filter(|e| *e > start)
                        .unwrap_or_else(|| start.tomorrow().unwrap_or(start));
                    out.push(Event {
                        start,
                        end,
                        title,
                        kind,
                    });
                }
            }
            // An alarm inside the event has its own SUMMARY and DESCRIPTION.
            "BEGIN:VALARM" => alarm = true,
            "END:VALARM" => alarm = false,
            _ if alarm => {}
            _ => {
                let (Some(c), Some((head, value))) = (cur.as_mut(), l.split_once(':')) else {
                    continue;
                };
                let name = head.split(';').next().unwrap_or("");
                match name {
                    "DTSTART" => c.0 = ical_date(value),
                    // A time after midnight makes this date the last day, not the day after it.
                    "DTEND" => {
                        c.1 = ical_date(value).and_then(|d| match value.get(8..15) {
                            Some(t) if t != "T000000" => d.tomorrow().ok(),
                            _ => Some(d),
                        })
                    }
                    "RRULE" => {
                        return Err("calendar: this feed has recurring events, which are not supported; use a region calendar".into())
                    }
                    "SUMMARY" => c.2 = unescape(value),
                    "DESCRIPTION" => {
                        c.3 = unescape(value)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_string()
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(out)
}

fn ical_date(v: &str) -> Option<Date> {
    let d = v.get(..8)?;
    let n = |r: std::ops::Range<usize>| d.get(r)?.parse::<i16>().ok();
    Date::new(n(0..4)?, n(4..6)? as i8, n(6..8)? as i8).ok()
}

fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_google_holiday_feed() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20260101\r\nDTEND;VALUE=DATE:20260109\r\n\
                   DESCRIPTION:Государственный праздник\r\nSUMMARY:Новогодние каникулы\r\nEND:VEVENT\r\n\
                   BEGIN:VEVENT\r\nDTSTART;VALUE=DATE:20260223\r\nDESCRIPTION:Observance\\nTo hide observances\\, go\r\n\
                   SUMMARY:День защитника\r\n  Отечества\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let ev = parse(ics).unwrap();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].start, Date::constant(2026, 1, 1));
        assert_eq!(ev[0].end, Date::constant(2026, 1, 9));
        assert_eq!(ev[0].kind, "Государственный праздник");
        assert_eq!(ev[1].title, "День защитника Отечества");
        assert_eq!(ev[1].end, Date::constant(2026, 2, 24));
        assert_eq!(ev[1].kind, "Observance");
    }

    #[test]
    fn parses_timed_events_with_alarms_and_refuses_recurring_ones() {
        let zone = "BEGIN:VTIMEZONE\nBEGIN:STANDARD\nDTSTART:19701025T030000\nRRULE:FREQ=YEARLY\nEND:STANDARD\nEND:VTIMEZONE\n";
        let event = "BEGIN:VEVENT\nDTSTART:20261224T230000\nDTEND:20261225T010000Z\nSUMMARY:Night service\n\
                     DESCRIPTION:Observance\nBEGIN:VALARM\nSUMMARY:Mail\nDESCRIPTION:Reminder\nEND:VALARM\nEND:VEVENT\n";
        let ev = parse(&format!("{zone}{event}")).unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].end, Date::constant(2026, 12, 26));
        assert_eq!(
            (ev[0].title.as_str(), ev[0].kind.as_str()),
            ("Night service", "Observance")
        );
        let midnight = parse(&event.replace("T010000Z", "T000000Z")).unwrap();
        assert_eq!(midnight[0].end, Date::constant(2026, 12, 25));
        let yearly = event.replace("SUMMARY:Night", "RRULE:FREQ=YEARLY\nSUMMARY:Night");
        assert!(parse(&yearly).unwrap_err().contains("recurring"));
    }

    #[test]
    fn a_calendar_needs_a_region_or_a_url() {
        let agent = ureq::Agent::new_with_defaults();
        let error = holidays(&agent, &json!({}), Duration::ZERO).unwrap_err();
        assert!(error.starts_with("region is required"));
    }
}
