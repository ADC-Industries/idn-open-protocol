//! What each feed's sender is asked for: the screen's size, the decode limit, and the steps
//! down a device takes that can't keep up.

use super::*;
use crate::keepup;
use idn_display_proto::proto::DecodeLimitStats;
use idn_open_protocol::input::InputStats;

impl Run {
    /// The decode limit set: the screen's setting where the site set one (it wins, as
    /// every other screen setting is the site's), else the app's; and whether it is the
    /// site's.
    pub(super) fn decode_setting(&self) -> (DecodeLimit, bool) {
        let site = &self.screen.settings().decode_limit;
        match DecodeLimit::parse(site) {
            Some(d) if !site.is_empty() => (d, true),
            _ => (self.cfg.decode_limit, false),
        }
    }

    /// The limit the sender is asked to keep to now, and why: `none`, `site` or `set`
    /// (the app's), `auto` (a step the device took, or none yet).
    pub(super) fn limit_now(&self) -> (Option<PictureLimit>, &'static str) {
        match self.decode_setting() {
            (DecodeLimit::Unlimited, _) => (None, "none"),
            (DecodeLimit::At(l), true) => (Some(l), "site"),
            (DecodeLimit::At(l), false) => (Some(l), "set"),
            (DecodeLimit::Auto, _) => (self.learned.map(|l| l.0), "auto"),
        }
    }

    /// The largest picture the screen shows, as received ([`keepup::screen_box`]).
    pub(super) fn screen_box(&self) -> (u32, u32) {
        let [w, h] = self.stats.screen_size;
        keepup::screen_box((w, h), &self.screen.settings().view)
    }

    /// Each feed's sender asked for what it should be now: no more than the screen's
    /// size and the limit, its picture rate once the source's is known.
    pub(super) fn apply_asks(&mut self) {
        let (screen, limit) = (self.screen_box(), self.limit_now().0);
        let trial = self.trial.as_mut().map(|t| &mut t.rx);
        for r in [self.rx.as_mut(), self.next.as_mut(), trial]
            .into_iter()
            .flatten()
        {
            let want = keepup::ask(screen, limit, r.src_fps);
            r.ask(want);
        }
    }

    /// The feed's picture rate as it says it: the source's while every picture is asked
    /// for (with one in N asked for, the sender says the lower rate).
    pub(super) fn source_rate(&mut self, fps: f64) {
        let Some(r) = self.rx.as_mut() else { return };
        if r.asked.1.is_some() || r.src_fps.is_some_and(|f| (f - fps).abs() < 0.5) {
            return;
        }
        r.src_fps = Some(fps);
        self.apply_asks();
    }

    /// The step remembered for this decoder and codec (`auto`), asked for when it
    /// changed; before the first picture, the preferred codec's.
    pub(super) fn refresh_learned(&mut self) {
        if self.decode_setting().0 != DecodeLimit::Auto {
            return;
        }
        let codec = self.codec.or(self.cfg.codecs.first().copied());
        let decoder = self.video.decoder_name();
        let found = codec.and_then(|c| self.memory.get(decoder.as_deref(), c.name()));
        if found != self.learned {
            self.learned = found;
            self.at_last_step = false;
            self.apply_asks();
        }
    }

    /// The steps forgotten (a reset, or `auto` set again or left): the screen's size
    /// asked for again, and the device judged from there.
    pub(super) fn forget_steps(&mut self, why: &str) {
        if let Err(e) = self.memory.clear() {
            idn_open_protocol::log::log(&format!("player: decode.json: {e}"));
        }
        if self.learned.take().is_some() {
            idn_open_protocol::log::log(&format!("player: the decoder's limit forgotten ({why})"));
        }
        self.at_last_step = false;
        self.keepup.restart(Instant::now());
        self.apply_asks();
    }

    /// Whether the device keeps up with the feed (`auto`), judged each second from its
    /// counters: a step down when it doesn't, remembered for this decoder and codec. Only
    /// a feed playing whose sender can be asked is judged; another feed, none, or no
    /// Surface to show it on (nothing is decoded then) starts the judge again.
    pub(super) fn keep_up(&mut self, now: Instant, shown: u64, st: Option<&InputStats>) {
        self.refresh_learned();
        let judged =
            self.decode_setting().0 == DecodeLimit::Auto && self.screen.state() == State::Playing;
        let watching = self
            .rx
            .as_ref()
            .filter(|r| judged && r.feed.asks() && r.source == self.screen.feed())
            .map(|r| r.id);
        let (Some(id), Some(st)) = (watching, st) else {
            self.keepup.restart(now);
            self.watched = 0;
            return;
        };
        if id != self.watched {
            self.keepup.restart(now);
            self.watched = id;
        }
        let load = self.video.load();
        let sample = keepup::Sample {
            received: self.coded_in,
            shown,
            late: load.late,
            overflows: load.overflows,
            waiting: load.waiting,
            net_trouble: (st.reconnects + st.hx_key_requests) as u64,
        };
        if let Some(why) = self.keepup.sample(now, sample) {
            self.step_down(&why);
        }
    }

    /// One step down for this decoder and codec, remembered and asked for.
    fn step_down(&mut self, why: &str) {
        let (Some(r), Some([w, h]), Some(codec)) = (&self.rx, self.stats.source_size, self.codec)
        else {
            return;
        };
        let Some(fps) = r.src_fps else { return };
        let current = self.learned.map(|l| l.0);
        let stream = keepup::Stream {
            lines: w.min(h),
            fps,
        };
        let Some(next) = keepup::next_step(&self.keepup.settings().steps, current, stream) else {
            if !std::mem::replace(&mut self.at_last_step, true) {
                idn_open_protocol::log::log(&format!(
                    "player: the decoder can't keep up ({why}), at its last step already"
                ));
            }
            return;
        };
        let since = idn_common::epoch::secs();
        let decoder = self.video.decoder_name().unwrap_or_default();
        if let Err(e) = self.memory.set(&decoder, codec.name(), next, since) {
            idn_open_protocol::log::log(&format!("player: decode.json: {e}"));
        }
        idn_open_protocol::log::log(&format!(
            "player: the decoder can't keep up ({why}): {next} from now on ({} {decoder})",
            codec.name()
        ));
        self.learned = Some((next, since));
        self.apply_asks();
    }

    /// The limit in force for the status: what, why, since when (a step: when it was
    /// taken, on this run or an earlier one).
    pub(super) fn limit_stats(&mut self) -> DecodeLimitStats {
        let (limit, why) = self.limit_now();
        let changed = self
            .limit_said
            .is_none_or(|(l, w, _)| l != limit || w != why);
        if changed {
            self.limit_said = Some((limit, why, idn_common::epoch::secs()));
        }
        let since = match (why, self.learned) {
            ("auto", Some((_, s))) => s,
            _ => self.limit_said.map_or(0, |x| x.2),
        };
        DecodeLimitStats {
            limit: limit.map_or_else(|| "none".to_owned(), |l| l.to_string()),
            why: why.to_owned(),
            since,
        }
    }
}
