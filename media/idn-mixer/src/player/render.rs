//! The player's reader: its commands, the tracks made ready, and the lanes rendered about
//! 2 s ahead a block at a time (loops, jumps, crossfades, count-in clicks), from memory
//! at each start and from the disk between. A change that falls in what is already
//! rendered cuts the queue there and renders on from that place; what was cut is the
//! crossfade's other side.

use super::track::{CountIn, Prepared, Reader as Files};
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io;

/// Frames read from the disk at a time, at least.
const CHUNK: usize = 8192;
/// A count-in click's length, seconds, and how fast it dies away.
const CLICK_SECS: f64 = 0.03;
const CLICK_DECAY_SECS: f64 = 0.006;

pub(super) struct ReaderParts {
    pub inner: Arc<Inner>,
    pub tracks: Arc<Vec<Arc<TrackInfo>>>,
    pub roles: Arc<Roles>,
    pub rate: u32,
    pub block: usize,
    pub ahead: usize,
    pub cmds: Receiver<(Cmd, Answer)>,
    pub used: Receiver<PBlock>,
    pub ask: Sender<usize>,
    pub made: Receiver<(usize, Result<Arc<Prepared>, String>)>,
    pub events: Box<dyn Fn(PlayerEvent) + Send>,
}

/// A count-in being rendered: its length and how far it is, a beat's length, beats a
/// bar, and the frame it counts in to.
#[derive(Debug, Clone, Copy)]
struct Count {
    total: u64,
    at: u64,
    beat: f64,
    beats: u32,
    then: u64,
}

/// A span looped: its section (none: the whole track, or before its first section).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Span {
    section: Option<usize>,
    start: u64,
    end: u64,
}

/// What is rendered next: the track and its frame, and what happens at the bounds.
#[derive(Debug, Clone)]
struct Plan {
    slot: usize,
    src: u64,
    count: Option<Count>,
    looped: Option<Span>,
    /// A section to jump to at the next bar line.
    jump: Option<usize>,
    /// Rendered to the end (or stopped by an error): nothing more.
    done: bool,
    /// It is done because the track played to its end (not by an error).
    ended: bool,
    /// The next run starts after a jump, or a loop's turn (marked so).
    jumped: bool,
    turned: bool,
}

impl Plan {
    fn at(slot: usize, src: u64) -> Plan {
        Plan {
            slot,
            src,
            count: None,
            looped: None,
            jump: None,
            done: false,
            ended: false,
            jumped: true,
            turned: false,
        }
    }
}

/// The disk's frames ahead of the place rendered, by lane.
struct Window {
    slot: usize,
    files: Option<Files>,
    start: u64,
    lanes: Vec<Vec<f32>>,
    /// Its files were just opened and read: an error before is over.
    read_well: bool,
}

/// A cut in the queue: where, and the block it fell in (its frames before the cut kept).
pub(super) struct Cut {
    e: u64,
    block: Option<PBlock>,
}

pub(super) struct Reader {
    inner: Arc<Inner>,
    tracks: Arc<Vec<Arc<TrackInfo>>>,
    roles: Arc<Roles>,
    rate: u32,
    block: usize,
    ahead: usize,
    xfade: usize,
    margin: u64,
    cmds: Receiver<(Cmd, Answer)>,
    used: Receiver<PBlock>,
    ask: Sender<usize>,
    made: Receiver<(usize, Result<Arc<Prepared>, String>)>,
    events: Box<dyn Fn(PlayerEvent) + Send>,
    pool: Vec<PBlock>,
    prepared: BTreeMap<usize, Arc<Prepared>>,
    asked: BTreeSet<usize>,
    window: Window,
    plan: Plan,
    /// The output frame after the last block queued.
    out_end: u64,
    /// A crossfade's other side (the sound before the change), by lane, and how far it is.
    xf: Vec<Vec<f32>>,
    xf_len: usize,
    xf_at: usize,
    /// The track heard, and the track and section last told.
    current: usize,
    told_track: Option<usize>,
    told_section: Option<(usize, usize)>,
    was_playing: bool,
    /// Paused (a play fades in).
    paused: bool,
    /// A jump asked: its section, and the output frame it acts at (`u64::MAX`: at the next
    /// bar line rendered).
    queued: Option<(usize, u64)>,
}

impl Reader {
    pub(super) fn new(p: ReaderParts) -> Reader {
        let lanes = p.roles.lanes();
        let xfade = ((XFADE_SECS * f64::from(p.rate)) as usize).max(1);
        let margin = ((MARGIN_SECS * f64::from(p.rate)) as u64).max(2 * p.block as u64);
        Reader {
            pool: (0..p.ahead + 8)
                .map(|_| PBlock::new(lanes, p.block))
                .collect(),
            window: Window {
                slot: usize::MAX,
                files: None,
                start: 0,
                lanes: vec![Vec::new(); lanes],
                read_well: false,
            },
            xf: vec![vec![0.0; xfade]; lanes],
            xf_len: 0,
            xf_at: 0,
            xfade,
            margin,
            inner: p.inner,
            tracks: p.tracks,
            roles: p.roles,
            rate: p.rate,
            block: p.block,
            ahead: p.ahead,
            cmds: p.cmds,
            used: p.used,
            ask: p.ask,
            made: p.made,
            events: p.events,
            prepared: BTreeMap::new(),
            asked: BTreeSet::new(),
            plan: Plan::at(0, 0),
            out_end: 0,
            current: 0,
            told_track: None,
            told_section: None,
            was_playing: false,
            paused: false,
            queued: None,
        }
    }

    pub(super) fn run(mut self) {
        self.want_ready();
        loop {
            while let Ok((c, answer)) = self.cmds.try_recv() {
                let r = self.command(c);
                let _ = answer.send(r);
            }
            while let Ok((slot, r)) = self.made.try_recv() {
                self.made(slot, r);
            }
            while let Ok(b) = self.used.try_recv() {
                self.pool.push(b);
            }
            if !self.follow() {
                return;
            }
            let ready = self.plan.count.is_some()
                || self.plan.done
                || self.prepared.contains_key(&self.plan.slot);
            let room = self.inner.live.lock_ok().queue.len() < self.ahead;
            if ready && room && !self.plan.done {
                self.render_next();
                continue;
            }
            let mut g = self.inner.live.lock_ok();
            if g.stop {
                return;
            }
            if !ready {
                // (A track still being made ready: a wait, not an underrun.)
                g.awaiting = true;
            }
            if !g.wake && g.after.is_none() && !g.ended {
                // Woken by a block played, a command, a track made ready, a stop.
                let _ = self.inner.cv.wait_timeout(g, Duration::from_millis(50));
                continue;
            }
            g.wake = false;
        }
    }

    fn event(&self, name: &'static str, level: &'static str, text: String, fields: Value) {
        (self.events)(PlayerEvent {
            name,
            level,
            text,
            fields,
        });
    }

    /// The tracks wanted in memory: the one heard, the next, the one rendered; the rest
    /// let go.
    fn want_ready(&mut self) {
        let keep: BTreeSet<usize> = [self.current, self.current + 1, self.plan.slot]
            .into_iter()
            .filter(|&s| s < self.tracks.len())
            .collect();
        for &s in &keep {
            if !self.prepared.contains_key(&s) && self.asked.insert(s) {
                let _ = self.ask.send(s);
            }
        }
        self.prepared.retain(|s, _| keep.contains(s));
        self.asked.retain(|s| keep.contains(s));
        if !self.prepared.contains_key(&self.window.slot) {
            self.window.files = None;
            self.window.slot = usize::MAX;
        }
        let mut st = self.inner.status.lock_ok();
        for (i, r) in st.ready.iter_mut().enumerate() {
            *r = self.prepared.contains_key(&i);
        }
    }

    /// A track made ready, or not (said, and the player stopped if it was to play it).
    fn made(&mut self, slot: usize, r: Result<Arc<Prepared>, String>) {
        match r {
            Ok(p) => {
                if self.asked.contains(&slot) {
                    self.prepared.insert(slot, p);
                }
                let mut st = self.inner.status.lock_ok();
                if let Some(r) = st.ready.get_mut(slot) {
                    *r = self.prepared.contains_key(&slot);
                }
                if let Some(f) = st.failed.get_mut(slot) {
                    *f = None;
                }
            }
            Err(e) => {
                self.asked.remove(&slot);
                let t = &self.tracks[slot];
                {
                    let mut st = self.inner.status.lock_ok();
                    if let Some(f) = st.failed.get_mut(slot) {
                        *f = Some(e.clone());
                    }
                    st.error = Some(e.clone());
                }
                self.event(
                    "player_failed",
                    "error",
                    format!("Track {:?} can't be played: {e}", t.name),
                    json!({"track": t.folder, "index": slot, "error": e}),
                );
                if slot == self.plan.slot {
                    self.plan.done = true;
                    let mut g = self.inner.live.lock_ok();
                    g.playing = false;
                    g.awaiting = true;
                }
            }
        }
    }

    /// The track and frame at the front of what is queued (what is heard next), else where
    /// the plan is.
    fn here(&self) -> (usize, u64) {
        let g = self.inner.live.lock_ok();
        match g.queue.front().and_then(|b| b.source_at(0)) {
            Some(m) => (m.slot as usize, m.src),
            None => (
                self.plan.slot,
                self.plan.count.map_or(self.plan.src, |c| c.then),
            ),
        }
    }

    fn playing(&self) -> bool {
        self.inner.live.lock_ok().playing
    }

    /// Counting in now (heard or about to be).
    fn counting(&self) -> bool {
        let g = self.inner.live.lock_ok();
        g.playing
            && (g
                .queue
                .front()
                .and_then(|b| b.source_at(0))
                .is_some_and(|m| m.count)
                || g.queue.is_empty() && self.plan.count.is_some())
    }

    fn command(&mut self, c: Cmd) -> Result<(), String> {
        let moves = matches!(
            c,
            Cmd::Next
                | Cmd::Jump { .. }
                | Cmd::Loop { .. }
                | Cmd::Play { track: Some(_), .. }
                | Cmd::Play {
                    section: Some(_),
                    ..
                }
        );
        if moves && self.counting() {
            return Err("counting in: wait for the track to start, or stop".into());
        }
        let r = match c {
            Cmd::Pause => {
                let mut g = self.inner.live.lock_ok();
                if g.playing && g.then != Some(After::Stop) {
                    g.step = -1.0 / self.xfade as f32;
                    g.then = Some(After::Pause);
                }
                Ok(())
            }
            Cmd::Stop { fade_s } => {
                let mut g = self.inner.live.lock_ok();
                let frames = fade_s * f64::from(self.rate);
                if g.playing && frames >= 1.0 {
                    g.step = -(1.0 / frames) as f32;
                    g.then = Some(After::Stop);
                } else {
                    g.playing = false;
                    g.then = None;
                    g.after = Some(After::Stop);
                }
                Ok(())
            }
            Cmd::Play { track, section } => self.play(track, section),
            Cmd::Next => self.next(),
            Cmd::Jump { section, now } => self.jump(&section, now),
            Cmd::Loop { section, on } => self.looping(section, on),
            Cmd::CountIn { bars } => self.count_in(bars),
        };
        self.want_ready();
        self.note();
        r
    }

    /// The loop and the jump waiting, into the status at once (a command's caller reads
    /// them next).
    fn note(&self) {
        let mut st = self.inner.status.lock_ok();
        st.looping = self.plan.looped.map(|l| (l.section, l.start, l.end));
        st.queued = self.queued.map(|q| q.0);
    }

    fn play(&mut self, track: Option<usize>, section: Option<String>) -> Result<(), String> {
        // (A stop's fade just ended: back to the start first, and then played. Done after,
        // it stopped what this starts.)
        self.settle();
        if track.is_none() && section.is_none() {
            let mut g = self.inner.live.lock_ok();
            while g.after.is_some() {
                drop(g);
                self.settle();
                g = self.inner.live.lock_ok();
            }
            if g.playing {
                // A fade to a pause or a stop under way: back up.
                if g.then.take().is_some() {
                    g.step = 1.0 / self.xfade as f32;
                }
                return Ok(());
            }
            if self.plan.done && g.queue.is_empty() {
                if self.plan.ended {
                    return Err("nothing to play: the track has ended".into());
                }
                // (Stopped by an error: tried again from where it was.)
                self.plan.done = false;
            }
            g.playing = true;
            g.awaiting = g.queue.is_empty();
            g.then = None;
            if std::mem::take(&mut self.paused) {
                g.gain = 0.0;
                g.step = 1.0 / self.xfade as f32;
            } else {
                (g.gain, g.step) = (1.0, 0.0);
            }
            return Ok(());
        }
        let (here_slot, here_src) = self.here();
        let slot = track.unwrap_or(here_slot);
        let info = self.tracks[slot].clone();
        let from = if slot == here_slot { here_src } else { 0 };
        let start = match &section {
            Some(n) => {
                let i = info
                    .section_named(n, from)
                    .ok_or_else(|| no_section(n, &info))?;
                info.sections[i].at_samples
            }
            None => 0,
        };
        let playing = self.playing();
        let c = self.cut(|_, e| Some(e));
        self.plan = Plan::at(slot, start);
        if !playing {
            self.xf_len = 0;
        }
        self.queued = None;
        self.finish(c);
        let mut g = self.inner.live.lock_ok();
        g.awaiting = g.queue.is_empty() || !playing;
        if g.playing && g.gain < 1.0 {
            // In a fade: up from where it is. (At once back to full, the rest of what was
            // fading out jumped in level.)
            g.step = 1.0 / self.xfade as f32;
        } else {
            (g.gain, g.step) = (1.0, 0.0);
        }
        (g.then, g.after) = (None, None);
        g.playing = true;
        self.paused = false;
        Ok(())
    }

    fn next(&mut self) -> Result<(), String> {
        let (slot, _) = self.here();
        let to = slot + 1;
        if to >= self.tracks.len() {
            return Err("this is the set list's last track".into());
        }
        let playing = self.playing();
        if playing && !self.prepared.contains_key(&to) {
            return Err("the next track isn't ready yet".into());
        }
        let c = self.cut(|_, e| Some(e));
        self.plan = Plan::at(to, 0);
        if !playing {
            self.xf_len = 0;
            self.paused = false;
        }
        self.queued = None;
        self.finish(c);
        Ok(())
    }

    /// To `section` of the track heard (of several of that name, the first from where it
    /// is).
    fn jump(&mut self, section: &str, now: bool) -> Result<(), String> {
        let (slot, src) = self.here();
        let info = self.tracks[slot].clone();
        let target = info
            .section_named(section, src)
            .ok_or_else(|| no_section(section, &info))?;
        self.jump_to(slot, target, now, None)
    }

    /// To section `target` of track `slot` (the one heard): at the next bar line (at once
    /// with `now`, or when not playing: cued there); `loop_it`: then looped.
    fn jump_to(
        &mut self,
        slot: usize,
        target: usize,
        now: bool,
        loop_it: Option<Span>,
    ) -> Result<(), String> {
        let info = self.tracks[slot].clone();
        let start = info.sections[target].at_samples;
        let playing = self.playing();
        if !playing || now {
            let c = self.cut(|_, e| Some(e));
            self.plan.slot = slot;
            self.plan.src = start;
            self.plan.count = None;
            self.plan.done = false;
            self.plan.ended = false;
            self.plan.jump = None;
            self.plan.looped = loop_it;
            self.plan.jumped = true;
            if !playing {
                self.xf_len = 0;
                self.paused = false;
            }
            self.queued = None;
            self.finish(c);
            return Ok(());
        }
        if info.bar_frames().is_none() {
            return Err(format!(
                "track {:?} has no tempo (tempo_bpm): jump with now: true",
                info.name
            ));
        }
        // The first bar line in what is queued, from the earliest a change may act at.
        let found = self.cut(|q, e_min| first_bar_line(q, e_min, slot, &info));
        match found {
            Some(c) => {
                self.plan.src = start;
                self.plan.jump = None;
                self.plan.looped = loop_it;
                self.plan.jumped = true;
                self.queued = Some((target, c.e));
                self.finish(Some(c));
            }
            None => {
                self.plan.jump = Some(target);
                if loop_it.is_some() {
                    self.plan.looped = loop_it;
                }
                self.queued = Some((target, u64::MAX));
            }
        }
        Ok(())
    }

    fn looping(&mut self, section: Option<String>, on: bool) -> Result<(), String> {
        let (slot, src) = self.here();
        let info = self.tracks[slot].clone();
        let playing = self.playing();
        if !on {
            let Some(l) = self.plan.looped.take() else {
                return Ok(());
            };
            if playing {
                // Its next turn in what is queued: played on to the span's end instead.
                let c = self.cut(|q, e_min| first_turn(q, e_min, slot, l.start));
                if let Some(c) = c {
                    self.plan.src = l.end;
                    self.plan.jumped = false;
                    self.plan.turned = false;
                    self.xf_len = 0;
                    self.finish(Some(c));
                }
            }
            return Ok(());
        }
        let span = match &section {
            Some(n) => {
                let i = info
                    .section_named(n, src)
                    .ok_or_else(|| no_section(n, &info))?;
                let (start, end) = info.section_span(i);
                Span {
                    section: Some(i),
                    start,
                    end,
                }
            }
            None => match info.section_at(src) {
                Some(i) => {
                    let (start, end) = info.section_span(i);
                    Span {
                        section: Some(i),
                        start,
                        end,
                    }
                }
                None => Span {
                    section: None,
                    start: 0,
                    end: info.sections.first().map_or(info.frames, |m| m.at_samples),
                },
            },
        };
        if span.end - span.start < (4 * self.xfade + self.block) as u64 {
            return Err("that section is too short to loop".into());
        }
        let inside = (span.start..span.end).contains(&src);
        if !inside {
            // Another section: reached as a jump is (at once without a tempo), then looped.
            let now = info.bar_frames().is_none();
            return match span.section {
                Some(i) => self.jump_to(slot, i, now, Some(span)),
                None => {
                    let c = self.cut(|_, e| Some(e));
                    self.plan.src = span.start;
                    self.plan.looped = Some(span);
                    self.plan.jumped = true;
                    if !playing {
                        self.xf_len = 0;
                    }
                    self.finish(c);
                    Ok(())
                }
            };
        }
        self.plan.looped = Some(span);
        if playing {
            // Where what is queued passes the span's end: it turns there instead.
            let c = self.cut(|q, e_min| first_crossing(q, e_min, slot, span.end));
            if let Some(c) = c {
                self.plan.src = span.start;
                self.plan.turned = true;
                self.finish(Some(c));
            }
        }
        Ok(())
    }

    fn count_in(&mut self, bars: u32) -> Result<(), String> {
        if self.playing() {
            return Err("already playing: count in from a stop or a pause".into());
        }
        self.settle();
        let (slot, src) = self.here();
        let info = self.tracks[slot].clone();
        if info.count_in == CountIn::Own {
            return Err(format!(
                "track {:?} counts itself in (count_in \"own\"): play it from its start",
                info.name
            ));
        }
        let beat = info.beat_frames().ok_or_else(|| {
            format!(
                "track {:?} has no tempo (tempo_bpm): the desk can't count it in",
                info.name
            )
        })?;
        let lanes = self.roles.lanes_of(&info.click_role);
        let patched = lanes.is_some()
            && self
                .inner
                .live
                .lock_ok()
                .routes
                .iter()
                .any(|r| r.lanes == lanes);
        if !patched {
            return Err(format!(
                "no channel is patched for the click role {:?} (player_patch)",
                info.click_role
            ));
        }
        let beats = info.time_signature[0];
        let total = (f64::from(bars * beats) * beat).round() as u64;
        let c = self.cut(|_, e| Some(e));
        let mut plan = Plan::at(slot, src);
        plan.looped = self.plan.looped.filter(|_| self.plan.slot == slot);
        plan.count = Some(Count {
            total,
            at: 0,
            beat,
            beats,
            then: src,
        });
        self.plan = plan;
        self.xf_len = 0;
        self.queued = None;
        self.finish(c);
        let mut g = self.inner.live.lock_ok();
        (g.gain, g.step, g.then, g.after) = (1.0, 0.0, None, None);
        g.awaiting = true;
        g.playing = true;
        self.paused = false;
        Ok(())
    }

    /// Cuts what is queued at the output frame `find` gives (from the earliest a change may
    /// act at: a few blocks ahead while playing, at once otherwise). The plan is put at that
    /// place, and what was queued from there kept as a crossfade's other side. `None`:
    /// nothing queued there (a change acts where the plan is).
    fn cut(&mut self, find: impl FnOnce(&VecDeque<PBlock>, u64) -> Option<u64>) -> Option<Cut> {
        let mut g = self.inner.live.lock_ok();
        let front = g.queue.front().map_or(self.out_end, |b| b.out);
        let e_min = if g.playing {
            front + self.margin
        } else {
            front
        };
        let e = find(&g.queue, e_min)?.max(e_min);
        if e >= self.out_end {
            return None;
        }
        let mut dropped = Vec::new();
        while g.queue.back().is_some_and(|b| b.out + b.len() as u64 > e) {
            if let Some(b) = g.queue.pop_back() {
                dropped.push(b);
            }
        }
        if !g.playing {
            g.awaiting = true;
        }
        drop(g);
        dropped.reverse();
        // Where the plan was at `e`.
        let at = dropped
            .first()
            .and_then(|b| b.source_at((e - b.out) as usize));
        match at {
            Some(m) => {
                let same = m.slot as usize == self.plan.slot;
                self.plan = Plan {
                    slot: m.slot as usize,
                    src: m.src,
                    count: None,
                    looped: self.plan.looped.filter(|_| same),
                    jump: self.plan.jump.filter(|_| same),
                    done: false,
                    ended: false,
                    jumped: false,
                    turned: false,
                };
            }
            None => self.plan.done = true,
        }
        // The crossfade's other side: what was queued from `e`.
        for l in &mut self.xf {
            l.clear();
            l.resize(self.xfade, 0.0);
        }
        let mut k = 0;
        'all: for b in &dropped {
            let from = e.saturating_sub(b.out) as usize;
            for f in from..b.len() {
                if k >= self.xfade {
                    break 'all;
                }
                for (x, l) in self.xf.iter_mut().zip(&b.lanes) {
                    x[k] = l[f];
                }
                k += 1;
            }
        }
        (self.xf_len, self.xf_at) = (self.xfade, 0);
        let mut it = dropped.into_iter();
        let block = match it.next() {
            Some(b) if b.out < e => Some(b),
            Some(b) => {
                self.pool.push(b);
                None
            }
            None => None,
        };
        self.pool.extend(it);
        self.out_end = block.as_ref().map_or(e, |b| b.out);
        Some(Cut { e, block })
    }

    /// After a cut: the block it fell in rendered on from the cut by the plan as changed,
    /// and queued again.
    fn finish(&mut self, c: Option<Cut>) {
        let Some(Cut {
            e,
            block: Some(mut b),
        }) = c
        else {
            return;
        };
        let k = (e - b.out) as usize;
        b.n = b.marks[..b.n]
            .iter()
            .take_while(|m| (m.off as usize) < k)
            .count();
        b.last = false;
        b.end = false;
        self.render_into(&mut b, k);
        self.out_end = b.out + b.len() as u64;
        self.inner.live.lock_ok().queue.push_back(b);
    }

    fn render_next(&mut self) {
        let lanes = self.roles.lanes();
        let mut b = self
            .pool
            .pop()
            .unwrap_or_else(|| PBlock::new(lanes, self.block));
        b.out = self.out_end;
        b.n = 0;
        b.last = false;
        b.end = false;
        self.render_into(&mut b, 0);
        self.out_end += b.len() as u64;
        self.inner.live.lock_ok().queue.push_back(b);
    }

    /// Block `b` from frame `from` on, by the plan.
    fn render_into(&mut self, b: &mut PBlock, from: usize) {
        let len = b.len();
        let mut off = from;
        while off < len {
            if self.plan.done {
                for l in &mut b.lanes {
                    l[off..].fill(0.0);
                }
                b.last = true;
                b.end = self.plan.ended;
                return;
            }
            let slot = self.plan.slot;
            if let Some(mut c) = self.plan.count {
                let n = ((c.total - c.at) as usize).min(len - off);
                b.mark(Mark {
                    off: off as u32,
                    slot: slot as u32,
                    src: c.then,
                    count: true,
                    ..Mark::default()
                });
                for l in &mut b.lanes {
                    l[off..off + n].fill(0.0);
                }
                self.click(b, off, n, &c, slot);
                c.at += n as u64;
                off += n;
                self.plan.count = (c.at < c.total).then_some(c);
                continue;
            }
            let Some(info) = self.prepared.get(&slot).map(|p| p.info.clone()) else {
                // Not ready yet: silence until it is.
                for l in &mut b.lanes {
                    l[off..].fill(0.0);
                }
                return;
            };
            let src = self.plan.src;
            let mut stop_at = info.frames;
            if let Some(l) = self.plan.looped
                && (l.start..l.end).contains(&src)
            {
                stop_at = stop_at.min(l.end);
            }
            if self.plan.jump.is_some()
                && let Some(bar) = info.bar_at_or_after(src)
            {
                stop_at = stop_at.min(bar);
            }
            let n = (stop_at.saturating_sub(src) as usize).min(len - off);
            if n > 0 {
                b.mark(Mark {
                    off: off as u32,
                    slot: slot as u32,
                    src,
                    count: false,
                    jump: std::mem::take(&mut self.plan.jumped),
                    turn: std::mem::take(&mut self.plan.turned),
                });
                if let Err(e) = self.source(slot, src, n, &mut b.lanes, off) {
                    self.fail(&info, &e.to_string());
                    continue;
                }
                self.mix_tail(b, off, n);
                if self.window.read_well {
                    self.window.read_well = false;
                    self.inner.status.lock_ok().error = None;
                }
                self.plan.src += n as u64;
                off += n;
            }
            if self.plan.src >= stop_at {
                self.bound(&info, b.out + off as u64);
            }
        }
    }

    /// At a bound of the plan (output frame `out`): a jump due at its bar line, a loop's
    /// turn, or the track's end.
    fn bound(&mut self, info: &TrackInfo, out: u64) {
        let (slot, src) = (self.plan.slot, self.plan.src);
        if let Some(target) = self.plan.jump
            && info.bar_at_or_after(src) == Some(src)
        {
            self.take_tail(slot, src, info);
            self.plan.jump = None;
            self.plan.looped = self.plan.looped.filter(|l| l.section == Some(target));
            self.plan.src = info.sections[target].at_samples;
            self.plan.jumped = true;
            self.queued = Some((target, out));
            return;
        }
        if let Some(l) = self.plan.looped
            && src == l.end
        {
            self.take_tail(slot, src, info);
            self.plan.src = l.start;
            self.plan.turned = true;
            return;
        }
        if src >= info.frames {
            self.plan.done = true;
            self.plan.ended = true;
        }
    }

    /// A crossfade's other side from the track itself: its frames from `src` (the sound
    /// that would have gone on).
    fn take_tail(&mut self, slot: usize, src: u64, info: &TrackInfo) {
        let n = (info.frames.saturating_sub(src) as usize).min(self.xfade);
        let mut xf = std::mem::take(&mut self.xf);
        for l in &mut xf {
            l.clear();
            l.resize(self.xfade, 0.0);
        }
        if n > 0
            && let Err(e) = self.source(slot, src, n, &mut xf, 0)
        {
            self.fail(info, &e.to_string());
        }
        self.xf = xf;
        (self.xf_len, self.xf_at) = (self.xfade, 0);
    }

    /// A crossfade still under way, into the frames just rendered.
    fn mix_tail(&mut self, b: &mut PBlock, off: usize, n: usize) {
        let k = self.xf_len.saturating_sub(self.xf_at).min(n);
        let whole = (self.xf_len + 1) as f32;
        for i in 0..k {
            let w = (self.xf_at + i + 1) as f32 / whole;
            for (l, t) in b.lanes.iter_mut().zip(&self.xf) {
                l[off + i] = l[off + i] * w + t[self.xf_at + i] * (1.0 - w);
            }
        }
        self.xf_at += k;
    }

    /// A read failed: said, and the player stops there.
    fn fail(&mut self, info: &TrackInfo, e: &str) {
        self.plan.done = true;
        // (Opened again at the next play: files opened before a disk went and came back may
        // fail for ever.)
        self.window.files = None;
        self.inner.status.lock_ok().error = Some(e.to_owned());
        self.event(
            "player_failed",
            "error",
            format!("Track {:?} stopped: {e}", info.name),
            json!({"track": info.folder, "index": self.plan.slot, "error": e}),
        );
    }

    /// Frames `at..at + n` of track `slot`, by lane, into `dst` from `off`: from memory at
    /// a start, else from the disk (read ahead in chunks).
    fn source(
        &mut self,
        slot: usize,
        at: u64,
        n: usize,
        dst: &mut [Vec<f32>],
        off: usize,
    ) -> io::Result<()> {
        let p = self
            .prepared
            .get(&slot)
            .cloned()
            .ok_or_else(|| io::Error::other("the track isn't ready"))?;
        if let Some((h, k)) = p.head(at, n) {
            for (d, s) in dst.iter_mut().zip(h) {
                d[off..off + n].copy_from_slice(&s[k..k + n]);
            }
            return Ok(());
        }
        let w = &mut self.window;
        let opened = w.slot != slot || w.files.is_none();
        if opened {
            w.files = Some(Files::open(&p.paths)?);
            w.slot = slot;
            w.start = at;
            w.lanes.iter_mut().for_each(Vec::clear);
        }
        let mut have = w.lanes.first().map_or(0, Vec::len) as u64;
        if at < w.start || at > w.start + have {
            w.start = at;
            w.lanes.iter_mut().for_each(Vec::clear);
            have = 0;
        }
        let need = at + n as u64;
        while w.start + have < need {
            let from = w.start + have;
            let chunk = (need - from)
                .max(CHUNK as u64)
                .min(p.info.frames.saturating_sub(from)) as usize;
            if chunk == 0 {
                let pad = (need - from) as usize;
                for l in &mut w.lanes {
                    l.resize(l.len() + pad, 0.0);
                }
                break;
            }
            if let Some(f) = w.files.as_mut() {
                f.read(&p.info, &self.roles, from, chunk, &mut w.lanes)?;
            }
            have += chunk as u64;
        }
        w.read_well |= opened;
        let k = (at - w.start) as usize;
        for (d, s) in dst.iter_mut().zip(&w.lanes) {
            d[off..off + n].copy_from_slice(&s[k..k + n]);
        }
        // What is behind let go now and then.
        if k > 4 * CHUNK {
            for l in &mut w.lanes {
                l.drain(..k);
            }
            w.start = at;
        }
        Ok(())
    }

    /// A count-in's clicks for frames `off..off + n` of `b` (the count-in at `c.at`): a
    /// short tone each beat, higher and louder on each bar's first, on the click role's
    /// lanes.
    fn click(&self, b: &mut PBlock, off: usize, n: usize, c: &Count, slot: usize) {
        let Some((first, count)) = self.roles.lanes_of(&self.tracks[slot].click_role) else {
            return;
        };
        let rate = f64::from(self.rate);
        let len = (CLICK_SECS * rate) as u64;
        let beat_at = |k: u64| (k as f64 * c.beat).round() as u64;
        for i in 0..n {
            let t = c.at + i as u64;
            let mut k = (t as f64 / c.beat).floor() as u64;
            if beat_at(k + 1) <= t {
                k += 1;
            }
            if k > 0 && beat_at(k) > t {
                k -= 1;
            }
            let dt = t - beat_at(k);
            if dt >= len {
                continue;
            }
            let (freq, amp) = if k.is_multiple_of(u64::from(c.beats.max(1))) {
                (1600.0, 0.7)
            } else {
                (1000.0, 0.45)
            };
            let x = dt as f64 / rate;
            let v = (amp
                * (2.0 * std::f64::consts::PI * freq * x).sin()
                * (-x / CLICK_DECAY_SECS).exp()) as f32;
            for l in &mut b.lanes[first..first + count] {
                l[off + i] = v;
            }
        }
    }

    /// What a fade's end asked for, done: a stop goes back to the track's start, a pause is
    /// played on from with a fade.
    fn settle(&mut self) {
        let after = self.inner.live.lock_ok().after.take();
        match after {
            Some(After::Stop) => {
                let (slot, _) = self.here();
                self.cue(slot);
            }
            Some(After::Pause) => self.paused = true,
            None => {}
        }
    }

    /// What the clock did: a fade ended (a stop goes back to the track's start), a track
    /// played to its end (the next one cued); where it is, told as events. `false`: the
    /// player is stopping.
    fn follow(&mut self) -> bool {
        if self.inner.live.lock_ok().stop {
            return false;
        }
        self.settle();
        let (stop, ended, played, playing) = {
            let mut g = self.inner.live.lock_ok();
            (g.stop, std::mem::take(&mut g.ended), g.played, g.playing)
        };
        if stop {
            return false;
        }
        if ended {
            let slot = self.plan.slot;
            let t = self.tracks[slot].clone();
            self.event(
                "player_ended",
                "info",
                format!("Track {:?} ended", t.name),
                json!({"track": t.folder, "index": slot}),
            );
            let to = if slot + 1 < self.tracks.len() {
                slot + 1
            } else {
                slot
            };
            self.cue(to);
        }
        // Where it is: what was last played while playing, else what is cued.
        let here = if playing {
            played.and_then(|p| (p.n > 0).then_some((p.marks[0], p.out)))
        } else {
            let (slot, src) = self.here();
            Some((
                Mark {
                    slot: slot as u32,
                    src,
                    ..Mark::default()
                },
                u64::MAX,
            ))
        };
        if let Some((m, out)) = here {
            let slot = m.slot as usize;
            let info = self.tracks[slot].clone();
            let section = if m.count {
                None
            } else {
                info.section_at(m.src)
            };
            if let Some((_, at)) = self.queued
                && playing
                && out != u64::MAX
                && out >= at
            {
                self.queued = None;
            }
            if playing {
                let start = !self.was_playing && m.src < self.block as u64;
                if (self.told_track != Some(slot) || start) && !m.count {
                    self.told_track = Some(slot);
                    self.event(
                        "player_track",
                        "info",
                        format!("Track {:?} playing", info.name),
                        json!({"track": info.folder, "index": slot, "name": info.name,
                               "position_s": info.secs(m.src)}),
                    );
                }
                let told = section.map(|i| (slot, i));
                if told != self.told_section && !m.count {
                    self.told_section = told;
                    if let Some(i) = section {
                        let s = &info.sections[i];
                        self.event(
                            "player_section",
                            "info",
                            format!("{:?}: {}", info.name, s.name),
                            json!({"track": info.folder, "index": slot, "section": s}),
                        );
                    }
                }
            }
            let changed = slot != self.current;
            self.current = slot;
            {
                let mut st = self.inner.status.lock_ok();
                st.current = slot;
                st.section = section;
                st.position = m.src;
                st.counting_in = m.count;
                st.looping = self.plan.looped.map(|l| (l.section, l.start, l.end));
                st.queued = self.queued.map(|q| q.0);
            }
            if changed {
                self.want_ready();
            }
        }
        self.was_playing = playing;
        true
    }

    /// Track `slot` cued at its start, stopped (what was queued let go).
    fn cue(&mut self, slot: usize) {
        {
            let mut g = self.inner.live.lock_ok();
            g.playing = false;
            (g.gain, g.step, g.then) = (1.0, 0.0, None);
        }
        let c = self.cut(|_, e| Some(e));
        self.plan = Plan::at(slot, 0);
        self.xf_len = 0;
        self.queued = None;
        self.paused = false;
        self.told_section = None;
        self.finish(c);
        self.current = slot;
        self.want_ready();
    }
}

fn no_section(name: &str, info: &TrackInfo) -> String {
    format!("track {:?} has no section {name:?}", info.name)
}

/// Each run of the queue (from output frame `e_min`): its block's start, its offset, its
/// length and its mark.
fn runs(q: &VecDeque<PBlock>, e_min: u64) -> impl Iterator<Item = (u64, Mark, u64)> + '_ {
    q.iter()
        .filter(move |b| b.out + b.len() as u64 > e_min)
        .flat_map(|b| {
            (0..b.n).map(move |i| {
                let m = b.marks[i];
                let end = if i + 1 < b.n {
                    b.marks[i + 1].off as usize
                } else {
                    b.len()
                };
                (b.out + u64::from(m.off), m, (end - m.off as usize) as u64)
            })
        })
}

/// The output frame of the first bar line of track `slot` at or after `e_min` in `q`.
fn first_bar_line(q: &VecDeque<PBlock>, e_min: u64, slot: usize, info: &TrackInfo) -> Option<u64> {
    runs(q, e_min).find_map(|(out, m, len)| {
        if m.count || m.slot as usize != slot || out + len <= e_min {
            return None;
        }
        let from = m.src + e_min.saturating_sub(out);
        let bar = info.bar_at_or_after(from)?;
        (bar < m.src + len).then(|| out + (bar - m.src))
    })
}

/// The output frame where track `slot`'s frame `end` comes, at or after `e_min`, in `q`.
fn first_crossing(q: &VecDeque<PBlock>, e_min: u64, slot: usize, end: u64) -> Option<u64> {
    runs(q, e_min).find_map(|(out, m, len)| {
        if m.count || m.slot as usize != slot {
            return None;
        }
        let t = out + end.checked_sub(m.src)?;
        (end < m.src + len && t >= e_min).then_some(t)
    })
}

/// The output frame of the first loop turn back to `start` of track `slot` at or after
/// `e_min`, in `q`.
fn first_turn(q: &VecDeque<PBlock>, e_min: u64, slot: usize, start: u64) -> Option<u64> {
    runs(q, e_min).find_map(|(out, m, _)| {
        (m.turn && m.slot as usize == slot && m.src == start && out >= e_min).then_some(out)
    })
}
