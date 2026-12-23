//! Screen ownership. maind is the only writer of the screen framebuffer; applications borrow
//! the screen through leases:
//!
//! * `display.acquire {app, priority, ttl_ms}` → lease id; the highest-priority live lease is
//!   shown (ties: most recent);
//! * `display.show {lease, art|pixels}` updates the lease's frame;
//! * `display.release {lease}`, lease expiry or the client's disconnect return the screen;
//! * system overlays (volume, mic mute) temporarily cover everything;
//! * with no lease the nearest timer wins over media feedback and the clock.

use ls_hal::frame::ScreenFrame;
use serde::Serialize;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct Lease {
    id: u64,
    app: String,
    client: u64,
    priority: i32,
    expires: Instant,
    seq: u64,
    frame: ScreenFrame,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Owner {
    pub kind: &'static str,
    pub app: Option<String>,
    pub lease: Option<u64>,
}

pub struct Compositor {
    leases: Vec<Lease>,
    pub timer: Option<ScreenFrame>,
    pub media: Option<ScreenFrame>,
    overlay: Option<(ScreenFrame, Instant)>,
    next_id: u64,
    seq: u64,
    pub max_lease: Duration,
}

impl Compositor {
    pub fn new(max_lease: Duration) -> Self {
        Compositor {
            leases: Vec::new(),
            timer: None,
            media: None,
            overlay: None,
            next_id: 1,
            seq: 0,
            max_lease,
        }
    }

    pub fn acquire(
        &mut self,
        now: Instant,
        client: u64,
        app: &str,
        priority: i32,
        ttl: Duration,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.seq += 1;
        let ttl = ttl.min(self.max_lease);
        self.leases.push(Lease {
            id,
            app: app.to_string(),
            client,
            priority,
            expires: now + ttl,
            seq: self.seq,
            frame: ScreenFrame::default(),
        });
        id
    }

    fn lease_mut(&mut self, now: Instant, id: u64, client: u64) -> Result<&mut Lease, String> {
        self.leases
            .iter_mut()
            .find(|l| l.id == id && l.client == client && l.expires > now)
            .ok_or_else(|| format!("lease {id} is not held"))
    }

    pub fn show(
        &mut self,
        now: Instant,
        id: u64,
        client: u64,
        frame: ScreenFrame,
    ) -> Result<(), String> {
        self.lease_mut(now, id, client)?.frame = frame;
        Ok(())
    }

    pub fn renew(
        &mut self,
        now: Instant,
        id: u64,
        client: u64,
        ttl: Duration,
    ) -> Result<(), String> {
        let max = self.max_lease;
        self.lease_mut(now, id, client)?.expires = now + ttl.min(max);
        Ok(())
    }

    pub fn release(&mut self, id: u64, client: u64) -> bool {
        let n = self.leases.len();
        self.leases.retain(|l| !(l.id == id && l.client == client));
        n != self.leases.len()
    }

    pub fn drop_client(&mut self, client: u64) {
        self.leases.retain(|l| l.client != client);
    }

    pub fn overlay(&mut self, frame: ScreenFrame, until: Instant) {
        self.overlay = Some((frame, until));
    }

    fn expire(&mut self, now: Instant) {
        self.leases.retain(|l| l.expires > now);
        if self.overlay.as_ref().is_some_and(|(_, t)| *t <= now) {
            self.overlay = None;
        }
    }

    fn top(&self) -> Option<&Lease> {
        self.leases.iter().max_by_key(|l| (l.priority, l.seq))
    }

    pub fn owner(&self) -> Owner {
        if self.overlay.is_some() {
            return Owner {
                kind: "overlay",
                app: None,
                lease: None,
            };
        }
        match self.top() {
            Some(l) => Owner {
                kind: "lease",
                app: Some(l.app.clone()),
                lease: Some(l.id),
            },
            None => Owner {
                kind: if self.timer.is_some() {
                    "timer"
                } else if self.media.is_some() {
                    "media"
                } else {
                    "clock"
                },
                app: None,
                lease: None,
            },
        }
    }

    /// The frame to show now; `clock` renders the base layer lazily.
    pub fn compose(&mut self, now: Instant, clock: impl FnOnce() -> ScreenFrame) -> ScreenFrame {
        self.expire(now);
        if let Some((f, _)) = &self.overlay {
            return f.clone();
        }
        match self.top() {
            Some(l) => l.frame.clone(),
            None => self
                .timer
                .as_ref()
                .or(self.media.as_ref())
                .cloned()
                .unwrap_or_else(clock),
        }
    }
}

/// Parses the `art` form: 12 strings of 21 characters; `#`/`@` = full, `+`/`*` = half,
/// anything else = off.
pub fn frame_from_art(rows: &[String]) -> Result<ScreenFrame, String> {
    use ls_hal::frame::{SCREEN_H, SCREEN_W};
    if rows.len() != SCREEN_H {
        return Err(format!("art needs {SCREEN_H} rows, got {}", rows.len()));
    }
    let mut f = ScreenFrame::default();
    for (y, row) in rows.iter().enumerate() {
        let chars: Vec<char> = row.chars().collect();
        if chars.len() != SCREEN_W {
            return Err(format!(
                "art row {y} has {} columns, need {SCREEN_W}",
                chars.len()
            ));
        }
        for (x, c) in chars.into_iter().enumerate() {
            let v = match c {
                '#' | '@' => 255,
                '+' | '*' => 128,
                _ => 0,
            };
            f.set(x as i32, y as i32, v);
        }
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(v: u8) -> ScreenFrame {
        let mut f = ScreenFrame::default();
        f.set(0, 0, v);
        f
    }

    #[test]
    fn priority_expiry_and_release() {
        let t0 = Instant::now();
        let mut c = Compositor::new(Duration::from_secs(60));
        let clock = || lit(1);
        assert_eq!(c.compose(t0, clock).get(0, 0), 1);

        let a = c.acquire(t0, 10, "a", 0, Duration::from_secs(5));
        c.show(t0, a, 10, lit(2)).unwrap();
        let b = c.acquire(t0, 11, "b", 5, Duration::from_secs(2));
        c.show(t0, b, 11, lit(3)).unwrap();
        assert_eq!(c.compose(t0, clock).get(0, 0), 3);
        // Another client cannot touch b.
        assert!(c.show(t0, b, 10, lit(9)).is_err());
        // Expired even before the next compose() removes it.
        let expiry = t0 + Duration::from_secs(2);
        assert!(c.renew(expiry, b, 11, Duration::from_secs(3)).is_err());
        assert!(c.show(expiry, b, 11, lit(4)).is_err());
        assert_eq!(c.compose(t0 + Duration::from_secs(3), clock).get(0, 0), 2);
        // Overlay covers a.
        c.overlay(lit(7), t0 + Duration::from_secs(4));
        assert_eq!(
            c.compose(t0 + Duration::from_millis(3500), clock).get(0, 0),
            7
        );
        assert_eq!(
            c.compose(t0 + Duration::from_millis(4100), clock).get(0, 0),
            2
        );
        // Disconnect → clock.
        c.drop_client(10);
        assert_eq!(
            c.compose(t0 + Duration::from_millis(4200), clock).get(0, 0),
            1
        );
        assert_eq!(c.owner().kind, "clock");
    }

    #[test]
    fn media_yields_to_leases_and_system_overlays() {
        let now = Instant::now();
        let mut c = Compositor::new(Duration::from_secs(20));
        c.media = Some(lit(2));
        assert_eq!(c.owner().kind, "media");
        assert_eq!(c.compose(now, || lit(1)), lit(2));
        c.timer = Some(lit(5));
        assert_eq!(c.compose(now, || lit(1)), lit(5));
        assert_eq!(c.owner().kind, "timer");
        let id = c.acquire(now, 1, "app", 1, Duration::from_secs(5));
        c.show(now, id, 1, lit(3)).unwrap();
        assert_eq!(c.compose(now, || lit(1)), lit(3));
        c.overlay(lit(4), now + Duration::from_secs(1));
        assert_eq!(c.compose(now, || lit(1)), lit(4));
        assert_eq!(c.compose(now + Duration::from_secs(6), || lit(1)), lit(5));
        c.timer = None;
        assert_eq!(c.compose(now + Duration::from_secs(6), || lit(1)), lit(2));
        c.media = None;
        assert_eq!(c.compose(now + Duration::from_secs(6), || lit(1)), lit(1));
    }

    #[test]
    fn ttl_is_capped() {
        let t0 = Instant::now();
        let mut c = Compositor::new(Duration::from_secs(1));
        c.acquire(t0, 1, "x", 0, Duration::from_secs(3600));
        assert_eq!(
            c.compose(t0 + Duration::from_secs(2), || lit(1)).get(0, 0),
            1
        );
    }

    #[test]
    fn art_parsing() {
        let mut rows = vec![".".repeat(21); 12];
        rows[3] = format!("#{}", ".".repeat(20));
        let f = frame_from_art(&rows).unwrap();
        assert_eq!(f.get(0, 3), 255);
        assert!(frame_from_art(&rows[..11]).is_err());
    }
}
