//! Wall-clock alarms owned by maind, using the same local time as the display.

use jiff::civil::{Date, Time};
use jiff::tz::{Offset, TimeZone};
use jiff::Timestamp;
use ls_ipc::{RpcError, Saver};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Allow a brief restart or suspend at the scheduled time without ringing hours late.
const GRACE: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Day {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

#[derive(Clone, Serialize, Deserialize)]
struct Alarm {
    time: Time,
    date: Option<Date>,
    weekdays: Vec<Day>,
    label: Option<String>,
    enabled: bool,
    /// Editing the schedule or re-enabling it must not ring for an earlier slot.
    armed_at: Timestamp,
    last_fired: Option<Date>,
}

impl Alarm {
    fn at(&self, date: Date, zone: &TimeZone) -> Option<Timestamp> {
        // Jiff uses the first occurrence in a fold and shifts forward by the gap in spring.
        zone.to_timestamp(date.to_datetime(self.time)).ok()
    }

    fn occurrence(&self, from: Timestamp, zone: &TimeZone) -> Option<(Timestamp, Date)> {
        if !self.enabled {
            return None;
        }
        if let Some(date) = self.date {
            // Return overdue one-shots as well so tick can retire them.
            return Some((self.at(date, zone)?, date));
        }
        let day = zone.to_datetime(from.max(self.armed_at)).date();
        let mut day = day.yesterday().unwrap_or(day);
        if let Some(last) = self.last_fired {
            day = day.max(last.tomorrow().ok()?);
        }
        for _ in 0..=8 {
            if self
                .weekdays
                .iter()
                .any(|d| *d as i8 == day.weekday().to_monday_zero_offset())
            {
                let at = self.at(day, zone)?;
                if at >= from && at > self.armed_at {
                    return Some((at, day));
                }
            }
            day = day.tomorrow().ok()?;
        }
        None
    }

    fn next(&self, now: Timestamp, zone: &TimeZone) -> Option<Timestamp> {
        self.occurrence(now, zone)
            .map(|(at, _)| at)
            .filter(|&at| at >= now)
    }

    fn view(&self, id: u64, next: Option<Timestamp>, zone: &TimeZone) -> Value {
        json!({
            "id": id,
            "time": self.time.strftime("%H:%M").to_string(),
            "date": self.date,
            "weekdays": self.weekdays,
            "label": self.label,
            "enabled": self.enabled,
            "next_at_ms": next.map(|at| at.as_millisecond()),
            "next_local": next.map(|at| zone.to_datetime(at).strftime("%Y-%m-%d %H:%M").to_string()),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    id: Option<u64>,
    time: Option<String>,
    date: Option<String>,
    weekdays: Option<Vec<Day>>,
    label: Option<String>,
    enabled: Option<bool>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Saved {
    alarms: BTreeMap<u64, Alarm>,
    next_id: u64,
    #[serde(default)]
    ringing_ms: BTreeMap<u64, i64>,
}

pub struct Alarms {
    saved: Saved,
    path: Option<String>,
    saver: Saver,
    zone: TimeZone,
    last_checked: Option<i64>,
    ringing: BTreeMap<u64, Instant>,
}

pub fn zone(offset_minutes: Option<i32>, rule: Option<&str>) -> TimeZone {
    if let Some(minutes) = offset_minutes {
        if let Ok(offset) = Offset::from_seconds(minutes.saturating_mul(60)) {
            return TimeZone::fixed(offset);
        }
        log::warn!("alarm: invalid UTC offset {minutes} minutes");
    }
    if let Some(rule) = rule {
        match TimeZone::posix(rule) {
            Ok(zone) => return zone,
            Err(e) => log::warn!("alarm: cannot apply TZ={rule}: {e}"),
        }
    }
    TimeZone::system()
}

impl Alarms {
    pub fn load(path: Option<String>, zone: TimeZone) -> Self {
        let saved = path.as_deref().and_then(|path| match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| log::error!("alarm state {path}: {e}"))
                .ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                log::error!("alarm state {path}: {e}");
                None
            }
        });
        Self {
            saved: saved.unwrap_or_default(),
            path,
            saver: Saver::default(),
            zone,
            last_checked: None,
            ringing: BTreeMap::new(),
        }
    }

    pub fn set_zone(&mut self, zone: TimeZone) -> bool {
        if self.zone == zone {
            return false;
        }
        self.zone = zone;
        self.last_checked = None;
        true
    }

    /// The display, DND schedule and alarms share the same wall clock.
    pub fn local_hms(&self) -> (u32, u32, u32) {
        let t = self.zone.to_datetime(Timestamp::now()).time();
        (t.hour() as u32, t.minute() as u32, t.second() as u32)
    }

    pub fn snapshot(&self, now: Timestamp) -> Value {
        let mut next = None;
        let alarms: Vec<_> = self
            .saved
            .alarms
            .iter()
            .map(|(&id, alarm)| {
                let at = alarm.next(now, &self.zone);
                next = next.into_iter().chain(at).min();
                alarm.view(id, at, &self.zone)
            })
            .collect();
        json!({
            "alarms": alarms,
            "next_alarm_ms": next.map(|at| at.as_millisecond()),
            "ringing": self.ringing.keys().collect::<Vec<_>>(),
            "local_now": self.zone.to_datetime(now).strftime("%Y-%m-%d %H:%M").to_string(),
        })
    }

    pub fn set(&mut self, p: Settings, now: Timestamp) -> Result<Value, RpcError> {
        let mut saved = self.saved.clone();
        let (id, mut alarm) = match p.id {
            Some(id) => (
                id,
                saved
                    .alarms
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| RpcError::bad_params("unknown alarm id"))?,
            ),
            None => {
                if p.time.is_none() {
                    return Err(RpcError::bad_params("provide an alarm time in HH:MM"));
                }
                saved.next_id += 1;
                (
                    saved.next_id,
                    Alarm {
                        time: Time::MIN,
                        date: None,
                        weekdays: Vec::new(),
                        label: None,
                        enabled: true,
                        armed_at: now,
                        last_fired: None,
                    },
                )
            }
        };
        let old_time = alarm.time;
        if let Some(time) = p.time {
            alarm.time = Time::strptime("%H:%M", &time)
                .ok()
                .filter(|t| t.strftime("%H:%M").to_string() == time)
                .ok_or_else(|| RpcError::bad_params("alarm time must be HH:MM (00:00–23:59)"))?;
        }
        let old_days = alarm.weekdays.clone();
        if let Some(mut days) = p.weekdays {
            days.sort_unstable();
            days.dedup();
            alarm.weekdays = days;
            if p.date.is_some() && !alarm.weekdays.is_empty() {
                return Err(RpcError::bad_params("choose a date or repeating weekdays"));
            }
        }
        if p.date.is_some() {
            alarm.weekdays.clear();
        }
        let schedule_changed = alarm.time != old_time || alarm.weekdays != old_days;
        if schedule_changed {
            alarm.last_fired = None;
        }
        let reenabled = p.enabled == Some(true) && !alarm.enabled;
        if schedule_changed || reenabled {
            alarm.armed_at = now;
        }
        alarm.enabled = p.enabled.unwrap_or(alarm.enabled);
        if let Some(label) = p.label {
            let label = label.trim();
            alarm.label = (!label.is_empty()).then(|| label.to_owned());
        }
        if alarm.weekdays.is_empty() {
            let today = self.zone.to_datetime(now).date();
            let tomorrow = || today.tomorrow().ok();
            let future = |date| alarm.at(date, &self.zone).is_some_and(|at| at > now);
            alarm.date = match p.date.as_deref() {
                Some(date) => {
                    let date = match date {
                        "today" => Some(today),
                        "tomorrow" => tomorrow(),
                        date => date.parse::<Date>().ok().filter(|d| d.to_string() == date),
                    }
                    .ok_or_else(|| RpcError::bad_params("use today, tomorrow or YYYY-MM-DD"))?;
                    if !future(date) {
                        return Err(RpcError::bad_params("the alarm time has already passed"));
                    }
                    Some(date)
                }
                None if alarm.date.is_none()
                    || (schedule_changed || reenabled)
                        && alarm.date.is_some_and(|date| !future(date)) =>
                {
                    if future(today) {
                        Some(today)
                    } else {
                        tomorrow()
                    }
                }
                None => alarm.date,
            };
        } else {
            alarm.date = None;
        }
        let result = alarm.view(id, alarm.next(now, &self.zone), &self.zone);
        saved.alarms.insert(id, alarm);
        if p.enabled == Some(false) {
            saved.ringing_ms.remove(&id);
        }
        self.commit(saved)?;
        if p.enabled == Some(false) {
            self.ringing.remove(&id);
        }
        Ok(result)
    }

    pub fn delete(&mut self, id: u64) -> Result<bool, RpcError> {
        let mut saved = self.saved.clone();
        if saved.alarms.remove(&id).is_none() {
            return Ok(false);
        }
        saved.ringing_ms.remove(&id);
        self.commit(saved)?;
        self.ringing.remove(&id);
        Ok(true)
    }

    pub fn dismiss(&mut self) -> bool {
        if self.ringing.is_empty() {
            return false;
        }
        self.ringing.clear();
        self.saved.ringing_ms.clear();
        let now = Instant::now();
        self.saver.mark(now, Duration::ZERO);
        self.persist(now);
        true
    }

    pub fn ringing_since(&self) -> Option<Instant> {
        self.ringing.values().copied().min()
    }

    pub fn tick(&mut self, now: Timestamp, tick: Instant, ring_for: Duration) -> bool {
        // Use the wall clock only to restore the remaining time. Once running,
        // a clock correction must not extend or cut short a signal.
        if self.last_checked.is_none() {
            for (&id, &start) in &self.saved.ringing_ms {
                let age = now.as_millisecond().saturating_sub(start);
                if age >= 0 && self.saved.alarms.contains_key(&id) {
                    if let Some(since) = tick.checked_sub(Duration::from_millis(age as u64)) {
                        self.ringing.insert(id, since);
                    }
                }
            }
        }
        let before = self.saved.ringing_ms.len();
        self.ringing
            .retain(|_, since| tick.duration_since(*since) < ring_for);
        let expired = self.ringing.len() != before;
        if expired {
            self.saved
                .ringing_ms
                .retain(|id, _| self.ringing.contains_key(id));
            self.saver.mark(tick, Duration::ZERO);
        }
        let second = now.as_second();
        let previous = self.last_checked.replace(second);
        if previous == Some(second) {
            return expired;
        }
        // Refresh subscribers after a clock correction or sleep can skip a scheduled slot.
        let jumped = previous.is_some_and(|last| second != last + 1);

        let earliest = now.saturating_sub(GRACE).unwrap_or(Timestamp::MIN);
        let mut changed = false;
        for (&id, alarm) in &mut self.saved.alarms {
            let Some((at, date)) = alarm.occurrence(earliest, &self.zone) else {
                continue;
            };
            if at > now {
                continue;
            }
            changed = true;
            alarm.last_fired = Some(date);
            if alarm.date.is_some() {
                alarm.enabled = false;
            }
            if at >= earliest && !ring_for.is_zero() {
                log::info!("alarm {id} ringing");
                self.ringing.insert(id, tick);
                self.saved.ringing_ms.insert(id, now.as_millisecond());
            }
        }
        if changed {
            self.saver.mark(tick, Duration::ZERO);
        }
        changed || expired || jumped
    }

    pub fn persist(&mut self, now: Instant) {
        self.saver.poll(now, "alarm state", || {
            save(self.path.as_deref(), &self.saved)
        });
    }

    fn commit(&mut self, saved: Saved) -> Result<(), RpcError> {
        save(self.path.as_deref(), &saved)
            .map_err(|e| RpcError::refused(format!("could not save alarms: {e}")))?;
        self.saved = saved;
        self.saver = Saver::default();
        Ok(())
    }
}

fn save(path: Option<&str>, saved: &Saved) -> std::io::Result<()> {
    if let Some(path) = path {
        ls_ipc::write_atomic(path, &serde_json::to_vec(saved)?)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn set(alarms: &mut Alarms, now: Timestamp, p: Value) -> Result<Value, RpcError> {
        alarms.set(ls_ipc::params(&p)?, now)
    }

    #[test]
    fn one_shot_survives_restart_and_can_be_rearmed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alarms.json").to_str().unwrap().to_owned();
        let zone = || zone(Some(120), None);
        let now = ts("2026-12-20T21:59:30Z");
        let mut alarms = Alarms::load(Some(path.clone()), zone());
        let result = set(&mut alarms, now, json!({"time":"23:59","label":"Wake"})).unwrap();
        assert_eq!(result["date"], "2026-12-21");
        assert_eq!(result["next_local"], "2026-12-21 23:59");
        let id = result["id"].as_u64().unwrap();
        let mut alarms = Alarms::load(Some(path.clone()), zone());
        let at = ts("2026-12-21T21:59:00Z");
        assert_eq!(alarms.snapshot(now)["next_alarm_ms"], at.as_millisecond());

        let tick = Instant::now();
        assert!(alarms.tick(at, tick, GRACE));
        let snapshot = alarms.snapshot(at);
        assert_eq!(snapshot["ringing"], json!([id]));
        assert_eq!(snapshot["alarms"][0]["enabled"], false);
        assert!(snapshot["next_alarm_ms"].is_null());
        alarms.persist(tick);
        let mut alarms = Alarms::load(Some(path.clone()), zone());
        alarms.tick(at, tick, GRACE);
        assert_eq!(alarms.snapshot(at)["ringing"], json!([id]));
        assert!(alarms.dismiss());
        alarms.persist(tick);
        let mut alarms = Alarms::load(Some(path), zone());
        assert!(!alarms.tick(at, tick, GRACE));
        let result = set(&mut alarms, at, json!({"id":id,"enabled":true})).unwrap();
        assert_eq!(result["next_local"], "2026-12-22 23:59");
        assert!(alarms.delete(id).unwrap());
        assert_eq!(alarms.snapshot(at)["alarms"], json!([]));
    }

    #[test]
    fn weekly_alarm_rings_once_across_a_daylight_saving_fold() {
        let zone = TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let now = ts("2026-10-31T12:00:00Z");
        let mut alarms = Alarms::load(None, zone);
        let result = set(&mut alarms, now, json!({"time":"01:30","weekdays":["sun"]})).unwrap();
        let first = ts("2026-11-01T05:30:00Z");
        assert_eq!(result["next_at_ms"], first.as_millisecond());
        let tick = Instant::now();
        assert!(alarms.tick(first, tick, GRACE));
        assert_eq!(alarms.snapshot(first)["ringing"], json!([1]));
        assert_eq!(alarms.snapshot(first)["alarms"][0]["enabled"], true);
        assert!(alarms.tick(first.saturating_add(GRACE).unwrap(), tick + GRACE, GRACE));
        let second = ts("2026-11-01T06:30:00Z");
        alarms.tick(second, tick + Duration::from_secs(3600), GRACE);
        assert_eq!(alarms.snapshot(second)["ringing"], json!([]));
        assert_eq!(
            alarms.snapshot(second)["next_alarm_ms"],
            ts("2026-11-08T06:30:00Z").as_millisecond(),
        );
    }

    #[test]
    fn validation_and_failed_save_leave_the_schedule_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing/alarms.json");
        let now = ts("2026-12-20T15:00:00Z");
        let mut alarms = Alarms::load(path.to_str().map(str::to_owned), TimeZone::UTC);
        for p in [
            json!({}),
            json!({"time":"7:30"}),
            json!({"time":"24:00"}),
            json!({"time":"07:30","date":"today"}),
            json!({"time":"07:30","date":"tomorrow","weekdays":["mon"]}),
            json!({"time":"07:30","weekdays":["sunday"]}),
            json!({"id":1,"enabled":false}),
        ] {
            assert_eq!(
                set(&mut alarms, now, p).unwrap_err().code,
                RpcError::BAD_PARAMS
            );
        }
        assert!(set(&mut alarms, now, json!({"time":"07:30"})).is_err());
        assert_eq!(alarms.snapshot(now)["alarms"], json!([]));
    }
}
