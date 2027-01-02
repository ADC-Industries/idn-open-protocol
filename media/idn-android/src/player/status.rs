//! What the player tells: the app's events, and the screen's status with its figures.

use super::*;
use idn_display_proto::proto::SyncStats;

/// At most this many messages waiting for the app: older statuses go first.
const MAX_OUT: usize = 256;
/// How often the screen's status is sent while nothing changes.
const STATUS_EVERY: Duration = Duration::from_secs(1);

impl Run {
    pub(super) fn flush_app(&mut self) {
        for e in self.screen.take_events() {
            self.push(Out::App(e));
        }
    }

    pub(super) fn status(&mut self, now: Instant) {
        // Built once a second, or at once when the state or what is shown changes: not
        // every turn of the loop (500 a second with a feed), each with the input's stats.
        let due = self.last_status.as_ref().is_none_or(|(at, last)| {
            now.duration_since(*at) >= STATUS_EVERY
                || last.state != self.screen.state()
                || last.showing != self.screen.showing()
        });
        if !due {
            return;
        }
        while self
            .window
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(1))
        {
            self.window.pop_front();
        }
        let mut status = self.screen.status();
        let (shown, dropped, errors) = self.video.counts();
        self.stats.shown = shown;
        self.stats.dropped = dropped;
        self.stats.decode_errors = self.stats.decode_errors.max(errors);
        self.stats.fps = self.window.len() as f64;
        self.stats.bitrate_kbps =
            (self.window.iter().map(|(_, n)| *n).sum::<usize>() as f64 * 8.0 / 1000.0).round();
        self.stats.sound = self.engine.figures();
        let clock = idn_open_protocol::node::clock::in_use();
        self.stats.clock_in_use = clock.name().to_owned();
        self.stats.clock_held_s = clock.held_s();
        if let Some(line) = self.engine.missed(now) {
            idn_open_protocol::log::log(&format!("player: {line}"));
        }
        let st = self.rx.as_ref().map(|r| r.feed.stats());
        self.keep_up(now, shown, st.as_ref());
        self.stats.decode_limit = Some(self.limit_stats());
        if let (Some(r), Some(st)) = (&self.rx, st) {
            self.stats.late = st.late as u64;
            self.stats.reconnects = st.reconnects as u64;
            self.stats.encrypted = st.encrypted;
            self.stats.site_trust = st.site_trust;
            self.stats.found_by = st.found_by.map(|f| f.name().to_owned());
            self.stats.transport = st
                .via
                .iter()
                .max_by_key(|(_, n)| **n)
                .map(|(v, _)| v.clone())
                .unwrap_or_default();
            self.stats.sync = st.sync.as_ref().map(|y| SyncStats {
                group: y.group.clone(),
                mode: y.mode.to_owned(),
                delay_ms: y.delay_ms,
                need_ms: (y.need_ms.filter(|_| y.mode == "auto"))
                    .map(|ms| (ms * 10.0).round() / 10.0),
                late: y.late as u64,
                source_clock_off_ms: y.source_clock_off_us.map(|us| (-us as f64 / 1e3).round()),
                source_clock_looks_right: y.source_clock_looks_right,
                ..Default::default()
            });
            let _ = &r.source;
        }
        status.stats = self.stats.clone();
        self.last_status = Some((now, status.clone()));
        self.push(Out::Screen(FromChild::Status { status }));
    }

    fn push(&self, o: Out) {
        let (q, cv) = &*self.out;
        let mut g = q.lock_ok();
        if g.len() >= MAX_OUT {
            // The oldest status goes first; else the oldest of anything.
            match g
                .iter()
                .position(|x| matches!(x, Out::Screen(FromChild::Status { .. })))
            {
                Some(i) => {
                    g.remove(i);
                }
                None => {
                    g.pop_front();
                }
            }
        }
        g.push_back(o);
        cv.notify_one();
    }
}
