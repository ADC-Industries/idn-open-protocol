//! The switcher's inputs: receiving, their pictures made the input's (filters, delay),
//! fitted, cameras followed and moved.

use super::*;

/// Whether a network input is to receive now (§S.3): in use within the last
/// [`SwitcherConfig::idle_after`] (the frame clock marks it), or kept active.
fn wanted_now(slot: &Slot, idle_after: Duration) -> bool {
    slot.link.keep_active.load(Ordering::Relaxed)
        || slot
            .link
            .used_at
            .lock_ok()
            .is_some_and(|t| t.elapsed() < idle_after)
}

/// How long after what they need is back ([`Away`]) the switcher lets go of unused inputs
/// again: the Node's membership and signatures work by then, and the sources are in the
/// list again.
const BACK: Duration = Duration::from_secs(5);

/// When something a new connection needs was last found away, for an unused input that is
/// still connected: the machine's Node (it signs for each new encrypted connection), or the
/// site's list of sources (it says where each name is). Let go then, the input couldn't come
/// back, and a cut to a scene with it showed the scene without it.
#[derive(Default)]
struct Away(Option<Instant>);

impl Away {
    /// Whether the input is kept `now`: the Node or the list is away (`node`, `list`: whether
    /// it is there; `None`: there is none, or it isn't known), or was less than [`BACK`] ago.
    fn keeps(&mut self, node: Option<bool>, list: Option<bool>, now: Instant) -> bool {
        if node == Some(false) || list == Some(false) {
            self.0 = Some(now);
        }
        self.0
            .is_some_and(|t| now.saturating_duration_since(t) < BACK)
    }
}

/// Whether the switcher's Node is there ([`Away::keeps`]).
fn node_up(shared: &std::sync::Weak<Shared>) -> Option<bool> {
    let node = shared.upgrade()?.routing.node.lock_ok().clone()?;
    Some(node.is_up())
}

/// What an input that isn't here yet shows.
static WAITING: Source = Source::Waiting;

impl Slot {
    /// What it shows; [`Source::Waiting`] until that is known.
    pub(super) fn source(&self) -> &Source {
        self.source.get().unwrap_or(&WAITING)
    }

    /// Whether it only holds the place of an input to come.
    pub(super) fn waits(&self) -> bool {
        self.source.get().is_none()
    }

    /// Wakes its worker if it sleeps unused (after `stop` is set: taken through `used_at`'s
    /// lock, so the worker either sees `stop` or is already waiting).
    pub(super) fn wake_unused(&self) {
        drop(self.link.used_at.lock_ok());
        self.link.use_changed.notify_all();
    }
}

/// The waits between tries to open an input's connection: the first and the longest.
const OPEN_AGAIN: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(2));

/// A network input's worker (§S.3): connected while it is in use (or kept active), its
/// pictures and sound received ([`receive`]); disconnected once it has been unused for
/// [`SwitcherConfig::idle_after`] (not while the Node or the site's list of sources is
/// away: [`Away`]), its last picture dropped, and connected again when it comes back into use.
pub(super) fn connection(slot: &Arc<Slot>, shared: &std::sync::Weak<Shared>) {
    let Some(base) = slot.link.input_cfg.get().cloned() else {
        return;
    };
    let idle_after = match shared.upgrade() {
        Some(sh) => sh.cfg.idle_after,
        None => return,
    };
    // (Short waits: the operator is waiting for it.)
    let mut again = idn_open_protocol::input::Reopen::within(OPEN_AGAIN.0, OPEN_AGAIN.1);
    while !slot.link.stop.load(Ordering::Relaxed) {
        {
            // Unused: asleep until it comes into use (the frame clock), is kept active, or
            // stops, all of which notify `use_changed` (checked and waited on under
            // `used_at`'s lock, so none is missed; the timeout only a safety net).
            let used = slot.link.used_at.lock_ok();
            let wanted = slot.link.keep_active.load(Ordering::Relaxed)
                || used.is_some_and(|t| t.elapsed() < idle_after);
            if !wanted {
                if !slot.link.stop.load(Ordering::Relaxed) {
                    let _ = slot
                        .link
                        .use_changed
                        .wait_timeout(used, Duration::from_secs(1));
                }
                continue;
            }
        }
        slot.link.reopen.store(false, Ordering::Relaxed);
        let mut cfg = base.clone();
        // The site's encryption, from a Node reached since it was added.
        if takes_site(&cfg)
            && let Some(sh) = shared.upgrade()
        {
            (cfg.secure, cfg.discovery_server) = sh.site();
        }
        // The compositor's GPU as it is now (it may have failed since the input was added).
        #[cfg(feature = "gpu")]
        {
            cfg.gpu = shared.upgrade().and_then(|sh| {
                sh.comp
                    .gpu_hand
                    .lock_ok()
                    .clone()
                    .filter(|_| idn_common::switches::on("IDN_SWITCHER_GPU_INPUTS"))
            });
        }
        let input = match Input::open(cfg) {
            Ok(i) => {
                if again.opened() {
                    idn_open_protocol::log::log(&format!("switcher: input {}: opened", slot.id));
                }
                Arc::new(i)
            }
            Err(e) => {
                if again.failed(&e) {
                    idn_open_protocol::log::log(&format!(
                        "switcher: input {}: {e} (trying again)",
                        slot.id
                    ));
                }
                *slot.status.last_error.lock_ok() = Some((Instant::now(), e.to_string()));
                again.wait(|| slot.link.stop.load(Ordering::Relaxed));
                continue;
            }
        };
        *slot.link.told.lock_ok() = None;
        *slot.link.input.lock_ok() = Some(input.clone());
        slot.link.active.store(true, Ordering::Relaxed);
        if let Some(sh) = shared.upgrade() {
            let mut s = sh.state.lock_ok();
            bump(&mut s, &sh.changed);
        }
        receive(slot, &input, shared, idle_after);
        *slot.status.lost.lock_ok() = None;
        // Disconnected: nothing of it kept (a frozen picture shown when it comes back
        // into use), its sound lanes left to the frame clock to drop.
        *slot.link.input.lock_ok() = None;
        drop(input);
        slot.link.active.store(false, Ordering::Relaxed);
        slot.status.running.store(false, Ordering::Relaxed);
        slot.status.connected.store(false, Ordering::Relaxed);
        // (Its pictures held back too: they played on for the hold, and the last stayed
        // as a frozen picture of a disconnected input.)
        slot.pics.held.lock_ok().clear();
        slot.pics.holding.store(false, Ordering::Relaxed);
        *slot.pics.latest.lock_ok() = None;
        *slot.pics.raw.lock_ok() = None;
        *slot.pics.fitted.lock_ok() = None;
        *slot.pics.fitted_420.lock_ok() = None;
        *slot.pics.tile.lock_ok() = None;
        *slot.pics.tile_small.lock_ok() = None;
        // Its chroma unknown again: a gone 4:2:2 source no longer holds the compositor
        // in 4:2:2 (§S.2a).
        slot.status.chroma_in.store(0, Ordering::Relaxed);
        slot.pics.seq.fetch_add(1, Ordering::Relaxed);
        if let Some(sh) = shared.upgrade() {
            let mut s = sh.state.lock_ok();
            bump(&mut s, &sh.changed);
        }
    }
}

/// Whether a connection made with `cfg` takes the site's encryption once it is known: added
/// without any, and not one of the switcher's own players (an address on this machine),
/// whose output was made without it too.
fn takes_site(cfg: &InputConfig) -> bool {
    cfg.secure.is_none() && !cfg.source.starts_with("127.0.0.1:")
}

/// The site's encryption is known now: inputs in use without it and not connected
/// (a site's source refuses them) are opened again with it. One connected goes on as it is.
pub(super) fn reopen_waiting(sh: &Shared) {
    for slot in sh.inputs.lock_ok().values() {
        if slot.link.input_cfg.get().is_some_and(takes_site)
            && !slot.status.connected.load(Ordering::Relaxed)
        {
            slot.link.reopen.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether inputs' pictures are picked by the site's grid (§S.2, picked by the grid): unless
/// `IDN_SWITCHER_GRID_PICK=off`.
fn grid_pick_asked() -> bool {
    idn_common::switches::on("IDN_SWITCHER_GRID_PICK")
}

/// A picture's site time (ns) and the program's rate, while the frame clock follows the
/// site's time and the picture's stamp is that clock's (`<x_idn_clock gm>`, idn-clock.md
/// §C.3); else `None`: its pictures are taken as they come.
fn grid_time(
    shared: &std::sync::Weak<Shared>,
    h: &idn_open_protocol::media::VideoHeader,
) -> Option<(i128, (u64, u64))> {
    let sh = shared.upgrade()?;
    if *sh.clock.source.lock_ok() != "site" {
        return None;
    }
    let t = idn_open_protocol::audio::site_time(h.timestamp, h.metadata.as_deref())?;
    Some((t, (sh.cfg.fps.0.max(1) as u64, sh.cfg.fps.1.max(1) as u64)))
}

/// Whether the picture of site time `t` (ns) is the one for a frame of the site's grid
/// at `fps` (frames are due at whole periods of site time, as the frame clock's are),
/// the picture before it being of `was`: it is when it is the first in its frame's
/// stretch, the stretches reaching half a picture's spacing to each side of the moment a
/// frame is due (so the picture nearest that moment is the one, and stamps a little
/// early or late of it fall the same way). Only a source clearly faster than the program
/// is picked (its pictures less than three quarters of a frame apart): of any other,
/// none is passed over. Its first picture, and one after a step back of its time, are
/// taken.
pub(super) fn on_grid(was: Option<i128>, t: i128, fps: (u64, u64)) -> bool {
    let Some(was) = was.filter(|w| *w < t) else {
        return true;
    };
    let (num, den) = (fps.0.max(1) as i128, fps.1.max(1) as i128);
    // Spaced three quarters of a frame or more: not clearly faster than the program, so
    // taken as it comes. (Picked, a source at the program's rate whose stamps moved a
    // little had two pictures in one stretch now and then, and one was passed over: a
    // picture repeated.)
    if (t - was) * num * 4 >= den * 3_000_000_000 {
        return true;
    }
    // Half the pictures' spacing.
    let half = (t - was) / 2;
    let stretch = |x: i128| ((x + half) * num).div_euclid(den * 1_000_000_000);
    stretch(t) != stretch(was)
}

/// An input's frame synchroniser (§S.2, frame synchroniser). An input on the site clock
/// at the program's rate has its pictures made at the same moments as the program's
/// frames, so they can come right at the frame clock's moments: one a little late misses
/// its frame (the one before is shown again) and the next frame takes the one after (one
/// is passed over). Such an input's pictures are placed by their own site time, not by
/// when they come: each is the picture of one frame of the site's grid (the frame its
/// time is nearest, the input's times centred on the frames), and is shown a whole
/// number of frames after it (`lag`), the same for every picture; it becomes the input's
/// picture half a frame before that frame is due, so it may come any time before.
///
/// The lag is the least that every picture reaches with a quarter of a frame to spare:
/// raised at once when one needs more (that one may be late for its frame, once), and
/// brought down when for two stretches of [`SYNC_STRETCH`] pictures a lag lower would
/// have done with half a frame to spare. (Placed by when the first pictures came;
/// a file source's pictures came at other moments after each loop, and
/// a hold chosen once put them right on the frames' moments, 160 repeats in 10 minutes
/// against none without it.)
#[derive(Default)]
pub(super) struct FrameSync {
    /// The input is one for it (site clock, the program's rate, the setting on), and
    /// the program's rate.
    on: bool,
    fps: (u64, u64),
    /// Site time (ns) less the pictures' stamps (ns).
    stamp_to_site: i128,
    /// Pictures in a row whose spacing was not whole frames.
    odd: u8,
    /// Where in a frame the input's times sit (ns after a frame's moment), and pictures
    /// in a row over three eighths of a frame from there (eight: it is set again).
    centre: Option<i128>,
    off_centre: u8,
    /// Frames after its own a picture is shown.
    lag: Option<i64>,
    /// The most a picture needed (ns from its frame's moment to when it came, and the
    /// quarter frame to spare) in this stretch and the one before; pictures in this one.
    need: (i128, i128),
    seen: u32,
    /// For a test: site time is the time since this.
    #[cfg(test)]
    fake_site: Option<Instant>,
}

/// Pictures in a stretch of the lag's bookkeeping (5 s at 30 a second).
const SYNC_STRETCH: u32 = 150;

impl FrameSync {
    /// A picture of site time `t` (ns) that came at site time `came`: the site time of
    /// the frame it is shown in, and the lag when this picture changed it.
    pub(super) fn place(&mut self, t: i128, came: i128) -> (i128, Option<i64>) {
        let (num, d) = (
            self.fps.0.max(1) as i128,
            self.fps.1.max(1) as i128 * 1_000_000_000,
        );
        // (Frame `n` is due at `n·d/num`: in whole numbers, exact for 30000/1001 too.)
        let due = |n: i128| (n * d).div_euclid(num);
        let nearest = |x: i128| (2 * x * num + d).div_euclid(2 * d);
        let period = d / num;
        let centre = *self
            .centre
            .get_or_insert_with(|| t - due((t * num).div_euclid(d)));
        let mut n = nearest(t - centre);
        // Its times moved away from where they sat (a file's loop a little longer than
        // whole frames, each time round): centred again once that has lasted.
        if (t - centre - due(n)).abs() * 8 > period * 3 {
            self.off_centre += 1;
            if self.off_centre >= 8 {
                let c = t - due((t * num).div_euclid(d));
                (self.centre, self.off_centre) = (Some(c), 0);
                n = nearest(t - c);
            }
        } else {
            self.off_centre = 0;
        }
        let frames_up = |x: i128| (x * num + d - 1).div_euclid(d) as i64;
        let need = came - due(n) + period / 4;
        let was = self.lag;
        let mut lag = was.unwrap_or_else(|| frames_up(need)).max(frames_up(need));
        self.need.0 = if self.seen == 0 {
            need
        } else {
            self.need.0.max(need)
        };
        self.seen += 1;
        if self.seen >= SYNC_STRETCH {
            // (Not from the first stretch alone: a start's pictures come as they can.)
            if self.need.1 != 0 {
                lag = lag.min(frames_up(self.need.0.max(self.need.1) + period / 4));
            }
            (self.need, self.seen) = ((0, self.need.0), 0);
        }
        self.lag = Some(lag);
        (due(n + lag as i128), (was != Some(lag)).then_some(lag))
    }
}

#[cfg(test)]
impl FrameSync {
    /// For a test: the program's rate.
    pub(super) fn set_fps_for_test(&mut self, fps: (u64, u64)) {
        self.fps = fps;
    }
}

/// Whether pictures of site times `was` and then `t` (ns) are whole frames apart at
/// `fps` (within an eighth of a frame; one frame, or more when pictures were lost).
pub(super) fn whole_frames_apart(was: i128, t: i128, fps: (u64, u64)) -> bool {
    let (num, den) = (fps.0.max(1) as i128, fps.1.max(1) as i128);
    // The spacing in eighths of a frame, rounded.
    let eighths = ((t - was) * num * 16 + den * 1_000_000_000).div_euclid(den * 2_000_000_000);
    eighths >= 7 && (eighths + 1).rem_euclid(8) <= 2
}

/// An input's frame synchroniser told of a picture: stamped `stamp` (100 ns), of site
/// time `site` (with the program's rate; `None`: not on the site's time, or the frame
/// clock isn't), the one before it of `was`. On while its pictures are whole frames
/// apart and the setting is on; off after three in a row that are not, and at once
/// without site time or with the setting off.
fn sync_note(
    slot: &Slot,
    shared: &std::sync::Weak<Shared>,
    stamp: i64,
    was: Option<i128>,
    site: Option<(i128, (u64, u64))>,
) {
    let asked = shared
        .upgrade()
        .is_some_and(|sh| sh.clock.frame_sync.load(Ordering::Relaxed));
    let (Some((t, fps)), true) = (site, asked) else {
        if slot.pics.sync.lock_ok().on {
            sync_off(
                slot,
                if asked {
                    "no longer on the site clock"
                } else {
                    "set off"
                },
            );
        }
        return;
    };
    let mut s = slot.pics.sync.lock_ok();
    s.fps = fps;
    s.stamp_to_site = t - stamp as i128 * 100;
    match was.map(|w| whole_frames_apart(w, t, fps)) {
        Some(true) => {
            s.on = true;
            s.odd = 0;
        }
        Some(false) => {
            s.odd = s.odd.saturating_add(1);
            if s.on && s.odd >= 3 {
                drop(s);
                sync_off(slot, "no longer at the program's rate");
            }
        }
        // (Its first picture, or the first after a break: nothing to tell from.)
        None => {}
    }
}

/// An input's frame synchroniser off and forgotten, for `why` (said when it was at
/// work).
fn sync_off(slot: &Slot, why: &str) {
    let mut s = slot.pics.sync.lock_ok();
    let worked = s.on && s.lag.is_some();
    *s = FrameSync::default();
    slot.pics.sync_us.store(0, Ordering::Relaxed);
    drop(s);
    if worked {
        idn_open_protocol::log::log(&format!(
            "switcher: input {}: frame synchroniser off ({why}): its pictures are taken as \
             they come",
            slot.id
        ));
    }
}

/// Whether an input's frame synchroniser places its pictures now.
pub(super) fn sync_works(slot: &Slot) -> bool {
    let s = slot.pics.sync.lock_ok();
    s.on && s.lag.is_some()
}

/// When an input's frame synchroniser lets a picture stamped `stamp` (100 ns), stored
/// at `now`, become the input's: half a frame before the frame it is placed in is due.
/// With a picture delay (`hold_ms`) it is placed as one that came that much later, so the
/// delay is kept and the picture still shown in a frame of its own. `None` while it is
/// off or site time isn't known: as it comes. How long the synchroniser holds it beyond
/// its delay is kept for the state (`sync_us`).
fn sync_hold(slot: &Slot, stamp: i64, now: Instant, hold_ms: u32) -> Option<Instant> {
    let mut s = slot.pics.sync.lock_ok();
    if !s.on {
        return None;
    }
    #[cfg(test)]
    let site = match s.fake_site {
        Some(t0) => Some(now.saturating_duration_since(t0).as_nanos() as i128),
        None => idn_open_protocol::node::clock::site_now(),
    };
    #[cfg(not(test))]
    let site = idn_open_protocol::node::clock::site_now();
    let Some(site) = site else {
        slot.pics.sync_us.store(0, Ordering::Relaxed);
        return None;
    };
    let period = s.fps.1.max(1) as i128 * 1_000_000_000 / s.fps.0.max(1) as i128;
    let delay = i128::from(hold_ms) * 1_000_000;
    let t = stamp as i128 * 100 + s.stamp_to_site;
    let (shown, changed) = s.place(t, site + delay);
    let ahead = shown - site - delay;
    // (Stamps far from now, a clock that stepped: not held for seconds; placed afresh.)
    if ahead > 4 * period || ahead < -4 * period {
        let (on, fps, to_site) = (s.on, s.fps, s.stamp_to_site);
        #[cfg(test)]
        let fake = s.fake_site;
        *s = FrameSync::default();
        (s.on, s.fps, s.stamp_to_site) = (on, fps, to_site);
        #[cfg(test)]
        {
            s.fake_site = fake;
        }
        slot.pics.sync_us.store(0, Ordering::Relaxed);
        return None;
    }
    drop(s);
    slot.pics
        .sync_us
        .store((ahead.max(0) / 1000) as u32, Ordering::Relaxed);
    if let Some(lag) = changed {
        idn_open_protocol::log::log(&format!(
            "switcher: input {}: frame synchroniser: its pictures are shown {lag} frame(s) \
             after their time",
            slot.id
        ));
    }
    let wait = (ahead + delay - period / 2).max(0) as u64;
    Some(now + Duration::from_nanos(wait))
}

/// For a test: an input's frame synchroniser on at `fps`, site time being the time
/// since `t0` and the pictures' stamps (100 ns) that time too.
#[cfg(test)]
pub(super) fn sync_on_for_test(slot: &Slot, t0: Instant, fps: (u64, u64)) {
    let mut s = slot.pics.sync.lock_ok();
    s.on = true;
    s.fps = fps;
    s.fake_site = Some(t0);
}

/// An input's receiving while its connection is open (until it stops, or stays unused for
/// `idle_after`): the newest picture kept; sound to its lane while it has one.
/// Pictures are made the input's (converted, filtered) on a thread of their own, the
/// newest kept: a 4K file's picture with a filter took longer than its sound's blocks
/// come, and the sound waited behind it (gaps in the program's sound).
fn receive(
    slot: &Arc<Slot>,
    input: &Input,
    shared: &std::sync::Weak<Shared>,
    idle_after: Duration,
) {
    // (Its sound goes to its lanes, resampled, on this thread.)
    idn_common::rt::flush_denormals();
    let mailbox: Arc<Mailbox> = Arc::default();
    let maker = {
        let (slot, mailbox, shared) = (slot.clone(), mailbox.clone(), shared.clone());
        std::thread::Builder::new()
            .name("idn-switcher-pi".into())
            .spawn(move || {
                let (m, cv) = &*mailbox;
                loop {
                    let next = {
                        let mut g = m.lock_ok();
                        while g.0.is_none() && !g.1 {
                            g = cv
                                .wait(g)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                        match g.0.take() {
                            Some(p) => p,
                            None => return,
                        }
                    };
                    let mut f = Frame::from_owned_as(next.0, keep_420(&shared));
                    f.hdr16 = next.2;
                    store(&slot, Arc::new(f), Some(next.1));
                }
            })
    };
    // The level the last sound block ended at.
    let mut gain_now = 1f32;
    // Coefficients reconstructed on the GPU here (a too-large picture by the compositor
    // alone). Once the GPU fails, no more coefficients are asked for: the input decodes
    // its pictures itself.
    #[cfg(feature = "gpu")]
    let mut recon: Option<idn_shq_gpu::OrCpu> = None;
    let maker = match maker {
        Ok(t) => Some(t),
        Err(e) => {
            idn_open_protocol::log::log(&format!("switcher: no picture thread ({e})"));
            None
        }
    };
    let mut refused = idn_open_protocol::log::Throttle::new(Duration::from_secs(10));
    // Its pictures picked by the site's grid (§S.2, picked by the grid): the switch, read once, and the site
    // time of its last picture.
    let grid_pick = grid_pick_asked();
    let mut grid_last: Option<i128> = None;
    sync_off(slot, "a new connection");
    // Its sound held back with the pictures its frame synchroniser holds: for its lanes, and
    // for its own recording. Run from the synchroniser's first picture on, held back or not,
    // so that a hold has the sound before to begin with.
    let mut with_sync = false;
    let (mut for_lanes, mut for_iso) = (HeldBack::default(), HeldBack::default());
    slot.sound.came_to.store(0, Ordering::Relaxed);
    let mut away = Away::default();
    while !slot.link.stop.load(Ordering::Relaxed) && !slot.link.reopen.load(Ordering::Relaxed) {
        // (Asked while it is in use too: it may go out of use just after they are back.)
        let kept = away.keeps(node_up(shared), input.list_answers(), Instant::now())
            && slot.status.connected.load(Ordering::Relaxed);
        if !kept && !wanted_now(slot, idle_after) {
            break;
        }
        match input.recv(Duration::from_millis(100)) {
            Some(InputEvent::Video(v)) => {
                // More pictures than the program's frames, both on the site's time: the
                // one nearest each of the frame clock's moments is this input's, the
                // others passed over, so every switcher of the site shows the same one.
                let was = grid_last.take();
                let site = grid_time(shared, &v.header);
                if let Some((t, fps)) = site {
                    grid_last = Some(t);
                    if grid_pick && !on_grid(was, t, fps) {
                        slot.status.arrived.fetch_add(1, Ordering::Relaxed);
                        slot.status.off_grid.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
                // At the program's rate, both on the site's time: its frame synchroniser
                // (§S.2, frame synchroniser).
                sync_note(slot, shared, v.header.timestamp, was, site);
                // (Taken apart on the GPU's way.)
                #[cfg(feature = "gpu")]
                let mut v = v;
                // The session's first picture: tell the source tally and size again, now
                // that it surely hears them (asked for as the session started, they could
                // be lost: a still on preview stayed small; and after a
                // reconnect the source has forgotten them).
                if !slot.status.running.swap(true, Ordering::Relaxed) {
                    *slot.link.told.lock_ok() = None;
                }
                // Its pictures' chroma, for the compositor's choice (§S.2a).
                slot.status
                    .chroma_in
                    .store(native_of(&v).code(), Ordering::Relaxed);
                // What decoded it, for its `decode` state (it said `cpu` while VA-API
                // decoded and the picture was downloaded, lab).
                *slot.status.decoder.lock_ok() = v.decoder;
                // Kept on the GPU (§E.27): its sizes here, its planes there; nothing for the
                // picture thread to do.
                #[cfg(feature = "gpu")]
                if let Some(g) = v.gpu.take() {
                    // The compositor's GPU gone (it failed, and the input is about to be
                    // told): the picture has no samples here, so it is skipped until the
                    // input sends them in memory. Taken as a memory picture, its planes had
                    // sizes and no samples, and the CPU compositor sliced them.
                    let Some(hand) = shared
                        .upgrade()
                        .and_then(|sh| sh.comp.gpu_hand.lock_ok().clone())
                    else {
                        continue;
                    };
                    slot.status.decode_path.store(2, Ordering::Relaxed);
                    let mut f = Frame::on_gpu(g, hand, slot.pics.reads.clone());
                    // (In the HDR program's transfer: copied up, not lifted as SDR.)
                    f.hdr16 = hdr_marker(&v, shared);
                    store(slot, Arc::new(f), Some(v.header.timestamp));
                    continue;
                }
                // A camera as coefficients (no alpha): reconstructed on the GPU once, here,
                // and handed on as a picture there. The compositor and the scene drawer
                // (a mix's virtual shot of it) each packed and reconstructed it again every
                // frame, 13 MB of a 4K camera's words written twice.
                #[cfg(feature = "gpu")]
                if let Some(c) = v
                    .picture
                    .coefficients
                    .as_ref()
                    .filter(|c| c.planes.len() == 3)
                    && !recon.as_ref().is_some_and(idn_shq_gpu::OrCpu::failed)
                    && let Some(hand) = shared
                        .upgrade()
                        .and_then(|sh| sh.comp.gpu_hand.lock_ok().clone())
                {
                    let r = recon.get_or_insert_with(|| idn_shq_gpu::OrCpu::adopt(&hand));
                    let done = r.reconstruct_gpu(c);
                    // Said as every receiver says it (`idn_shq_gpu::Note`). The GPU gone:
                    // no more coefficients asked for, the input's own decoder makes the
                    // samples from now on (on all the CPU's cores), as the display's and
                    // the OBS plugin's receivers do.
                    if let Some(n) = r.take_note() {
                        idn_open_protocol::log::log(&format!(
                            "switcher: input {}: {}",
                            slot.id,
                            n.line()
                        ));
                        if n.gpu_gone() {
                            input.set_coefficients(false);
                        }
                    }
                    if let Some(g) = done {
                        slot.status.decode_path.store(3, Ordering::Relaxed);
                        let mut f = Frame::on_gpu(g, hand, slot.pics.reads.clone());
                        f.hdr16 = hdr_marker(&v, shared);
                        store(slot, Arc::new(f), Some(v.header.timestamp));
                        continue;
                    }
                }
                slot.status.decode_path.store(1, Ordering::Relaxed);
                if maker.is_some() {
                    // (An HDR source's full-precision planes go with it: R.24 stage 2.)
                    let mut v = v;
                    let hdr16 = hdr16_of_video(&mut v, shared);
                    let (m, cv) = &*mailbox;
                    m.lock_ok().0 = Some((v.picture, v.header.timestamp, hdr16));
                    cv.notify_one();
                } else {
                    // An HDR source on an HDR program (R.24 stage 2): its full-precision
                    // planes kept beside the picture, for the compositor's HDR pass.
                    let mut v = v;
                    let hdr16 = hdr16_of_video(&mut v, shared);
                    let mut f = Frame::from_owned_as(v.picture, keep_420(shared));
                    f.hdr16 = hdr16;
                    store(slot, Arc::new(f), Some(v.header.timestamp));
                }
            }
            Some(InputEvent::Audio(a)) => {
                // (A stream's three or more channels as two: everything below plays, or
                // records, the first two.)
                let how = slot.sound.downmix.lock_ok().clone();
                let two = how.and_then(|d| d.stereo(&a.channels));
                let channels: &[Vec<f32>] = two.as_ref().map_or(&a.channels[..], |t| &t[..]);
                slot.sound.meter.lock_ok().add(channels);
                with_sync = with_sync || sync_works(slot);
                let ms_of = |us: &std::sync::atomic::AtomicU32| {
                    if with_sync {
                        us.load(Ordering::Relaxed) as f32 / 1000.0
                    } else {
                        0.0
                    }
                };
                let sync_ms = ms_of(&slot.sound.sync_held_us);
                let held = if with_sync {
                    for_lanes.run(channels, sync_ms, a.header.sample_rate.max(1))
                } else {
                    channels
                };
                // The time just past it (the source's); held back, it is that much older.
                let n = a.channels.first().map_or(0, Vec::len) as i64;
                let end = a.header.timestamp + n * 10_000_000 / a.header.sample_rate.max(1) as i64;
                let held_end = end - (sync_ms * 10_000.0) as i64;
                // Into the monitor while it is heard there (§S.24; without pictures, so as it
                // comes), and the Preview output while on preview (§S.25).
                for (lane, channels, end) in [
                    (&slot.sound.monitor_lane, channels, end),
                    (&slot.sound.preview_lane, held, held_end),
                ] {
                    if let Some((lane, _, tail)) = lane.lock_ok().as_mut() {
                        let at = idn_open_protocol::audio::site_time(
                            a.header.timestamp,
                            a.header.metadata.as_deref(),
                        );
                        lane.push_timed(a.header.sample_rate, channels, None, at);
                        *tail = Some(end);
                    }
                }
                // Its own sound for ISO recording, held back as its pictures are.
                if !slot.rec.iso.lock_ok().is_empty() {
                    let rate = a.header.sample_rate.max(1);
                    let (hold, now) = (sound_hold(slot), Instant::now());
                    let own = if with_sync {
                        for_iso.run(channels, ms_of(&slot.rec.sync_held_us), rate)
                    } else {
                        channels
                    };
                    slot.rec.sound.lock_ok().push(own, rate, hold, now);
                } else {
                    for_iso.clear();
                }
                // Its sound into the sound-track recordings that take it.
                for (_, lane, _, tail) in slot.sound.track_lanes.lock_ok().iter_mut() {
                    let at = idn_open_protocol::audio::site_time(
                        a.header.timestamp,
                        a.header.metadata.as_deref(),
                    );
                    lane.push_timed(a.header.sample_rate, held, None, at);
                    *tail = Some(held_end);
                }
                let lane = slot.sound.lane.lock_ok();
                slot.sound.came_to.store(end, Ordering::Relaxed);
                slot.sound
                    .came_mono
                    .store(idn_open_protocol::ptp::mono_ns(), Ordering::Relaxed);
                if let Some(lane) = lane.as_ref() {
                    let mut tail = slot.sound.audio_tail.lock_ok();
                    let at = idn_open_protocol::audio::site_time(
                        a.header.timestamp,
                        a.header.metadata.as_deref(),
                    );
                    // At its level in the stream, a change ramped over the block (no click).
                    let g = f32::from_bits(slot.sound.gain.load(Ordering::Relaxed));
                    if g == 1.0 && gain_now == 1.0 {
                        lane.push_timed(a.header.sample_rate, held, None, at);
                    } else {
                        let scaled: Vec<Vec<f32>> = held
                            .iter()
                            .map(|c| {
                                let n = c.len().max(1) as f32;
                                c.iter()
                                    .enumerate()
                                    .map(|(i, v)| v * (gain_now + (g - gain_now) * i as f32 / n))
                                    .collect()
                            })
                            .collect();
                        lane.push_timed(a.header.sample_rate, &scaled, None, at);
                    }
                    gain_now = g;
                    *tail = Some(held_end);
                }
            }
            // A desk's own output says how late its processing has each channel: its first
            // two are heard.
            Some(InputEvent::Metadata { xml, .. }) if xml.contains("idn_late") => {
                if let Some(late) = parse_late(&xml) {
                    let ms = late.iter().take(2).copied().fold(0.0, f32::max);
                    let us = (ms * 1000.0).round() as u32;
                    slot.sound.desk_late_us.store(us, Ordering::Relaxed);
                }
            }
            // The source's capabilities: whether it takes PTZ commands.
            Some(InputEvent::Metadata { xml, .. }) if xml.contains("ndi_capabilities") => {
                slot.status
                    .ptz_capable
                    .store(xml.contains("ntk_ptz=\"true\""), Ordering::Relaxed);
            }
            // The receiver's errors (a picture refused as too large, a decode error):
            // in the log at most once each 10 s, and in the input's state (an 8K
            // camera showed nothing and said nothing).
            Some(InputEvent::Error(e)) => {
                refused.log(&format!("switcher: input {}: {e}", slot.id), "errors");
                *slot.status.last_error.lock_ok() = Some((Instant::now(), e));
            }
            Some(InputEvent::State(st)) => {
                let up = matches!(st, ConnectionState::Connected(_));
                // Why it was lost, while it is (§S.37's events).
                match &st {
                    ConnectionState::Lost(why) => *slot.status.lost.lock_ok() = Some(why.clone()),
                    ConnectionState::Connected(_) | ConnectionState::Routed { .. } => {
                        *slot.status.lost.lock_ok() = None
                    }
                    _ => {}
                }
                // What a desk said of its lateness goes with the connection: the next
                // sender may be another, or one that says nothing (the desk says it again
                // within 2 s; kept, the old figure stayed taken off another's sound).
                if matches!(st, ConnectionState::Lost(_) | ConnectionState::Connected(_)) {
                    slot.sound.desk_late_us.store(0, Ordering::Relaxed);
                }
                // Lost, it may have been switched off and on, as VISCA over UDP can't tell: a
                // PTZ camera's preset is sent again.
                if matches!(st, ConnectionState::Lost(_))
                    && let Some(sh) = shared.upgrade()
                {
                    forget_preset(&sh, slot.id, None);
                }
                slot.status.running.store(false, Ordering::Relaxed);
                if slot.status.connected.swap(up, Ordering::Relaxed) != up
                    && let Some(sh) = shared.upgrade()
                {
                    let mut s = sh.state.lock_ok();
                    bump(&mut s, &sh.changed);
                }
            }
            _ => {}
        }
    }
    refused.flush();
    let (m, cv) = &*mailbox;
    m.lock_ok().1 = true;
    cv.notify_one();
    if let Some(t) = maker {
        let _ = t.join();
    }
}

/// An arriving picture's chroma (§S.2a), as its source sent it: by the codec its header
/// names (SpeedHQ's layout; H.264 and HEVC, NDI|HX, are 4:2:0 even where a GPU decoder
/// gives every chroma row); else a picture on the GPU by its planes, one as coefficients
/// or samples by its layout (half the chroma rows is 4:2:0 whatever the layout says).
pub(super) fn native_of(v: &idn_open_protocol::input::VideoIn) -> crate::chroma::Native {
    use crate::chroma::Native;
    match &v.header.fourcc {
        b"H264" | b"HEVC" => return Native::S420,
        b => {
            if let Some(f) = idn_open_protocol::shq::Fourcc::from_bytes(*b) {
                return Native::of_fourcc(f);
            }
        }
    }
    #[cfg(feature = "gpu")]
    if let Some(g) = &v.gpu {
        let half = g
            .planes
            .get(1)
            .zip(g.planes.first())
            .is_some_and(|(c, y)| c.height < y.height);
        return if half { Native::S420 } else { Native::S422 };
    }
    if let Some(c) = &v.picture.coefficients {
        return Native::of_fourcc(c.fourcc);
    }
    let p = &v.picture;
    if p.planes.len() >= 3 && p.planes[1].height < p.planes[0].height {
        return Native::S420;
    }
    Native::of_fourcc(p.fourcc)
}

/// For a picture with no samples here (on the GPU): an empty [`crate::frame::Hdr16`]
/// when it is in the HDR program's transfer (copied up as it is, not lifted as SDR).
#[cfg(feature = "gpu")]
fn hdr_marker(
    v: &idn_open_protocol::input::VideoIn,
    shared: &std::sync::Weak<Shared>,
) -> Option<Arc<crate::frame::Hdr16>> {
    use idn_open_protocol::color::Transfer;
    let want = shared.upgrade()?.cfg.hdr;
    (want != Transfer::Sdr && Transfer::from_name(&v.color.transfer) == want).then(|| {
        Arc::new(crate::frame::Hdr16 {
            transfer: want,
            y: Vec::new(),
            cb: Vec::new(),
            cr: Vec::new(),
        })
    })
}

/// A picture's 16-bit planes when the program is HDR in the same transfer as the source
/// says it is, and the input decoded it precisely (4:2:2): `None` otherwise (lifted from
/// its 8-bit planes instead).
fn hdr16_of_video(
    v: &mut idn_open_protocol::input::VideoIn,
    shared: &std::sync::Weak<Shared>,
) -> Option<Arc<crate::frame::Hdr16>> {
    use idn_open_protocol::color::Transfer;
    let want = shared.upgrade()?.cfg.hdr;
    if want == Transfer::Sdr || Transfer::from_name(&v.color.transfer) != want {
        return None;
    }
    let (w, h) = (v.picture.width, v.picture.height);
    let cw = w.div_ceil(2);
    // Without 16-bit planes (decoded as coefficients for the GPU, an 8-bit codec/1
    // source): its 8-bit samples are already in the program's space, so they are copied
    // up, not lifted as SDR (an empty Hdr16 says so).
    let marker = || {
        Some(Arc::new(crate::frame::Hdr16 {
            transfer: want,
            y: Vec::new(),
            cb: Vec::new(),
            cr: Vec::new(),
        }))
    };
    let Some(p) = v.picture.precise.take() else {
        return marker();
    };
    if p.len() < 3 || p[0].data.len() != w * h {
        return marker();
    }
    let mut it = p.into_iter();
    let (y, cb, cr) = (it.next()?.data, it.next()?.data, it.next()?.data);
    // 4:2:0 (half the rows of chroma): each row twice, as the 8-bit planes have it.
    let rows = |c: Vec<u16>| -> Option<Vec<u16>> {
        if c.len() == cw * h {
            Some(c)
        } else if c.len() == cw * h.div_ceil(2) {
            let mut twice = vec![0; cw * h];
            crate::frame::rows_twice(&c, cw, &mut twice);
            Some(twice)
        } else {
            None
        }
    };
    match (rows(cb), rows(cr)) {
        (Some(cb), Some(cr)) => Some(Arc::new(crate::frame::Hdr16 {
            transfer: want,
            y,
            cb,
            cr,
        })),
        _ => marker(),
    }
}

/// A new picture for an input: shown through its filters (made on the thread that brings
/// it: an input's own, in parallel with the others), at once or after its hold. With a
/// timestamp, it is kept with the picture (`shown`).
pub(super) fn store(slot: &Slot, mut f: Arc<Frame>, ts: Option<i64>) {
    let now = Instant::now();
    // To be held a while: its memory no more than it uses (a lab check).
    let keeping = picture_hold_ms(slot) > 0;
    if keeping && let Some(m) = Arc::get_mut(&mut f) {
        m.fit_memory();
    }
    let raw = f.clone();
    let chain = slot.pics.filters.lock_ok().clone();
    let f = match chain {
        Some(c) if !c.is_empty() => {
            let mut g = filtered(slot, &c, &f);
            if keeping {
                g.fit_memory();
            }
            Arc::new(g)
        }
        _ => f,
    };
    slot.status.arrived.fetch_add(1, Ordering::Relaxed);
    let hold = picture_hold_ms(slot);
    // (Its frame synchroniser's moment for it, for a received picture: its hold counted
    // in.)
    let not_before = ts.and_then(|ts| sync_hold(slot, ts, now, hold));
    let mut held = slot.pics.held.lock_ok();
    if hold == 0 && not_before.is_none() && held.is_empty() {
        drop(held);
        slot.pics.reached_ms.store(0, Ordering::Relaxed);
        show(slot, f, raw, ts);
        return;
    }
    // Held back (its delays, §S.28): shown its hold after it came. At most `HELD_MOST`
    // wait, and at most `held_most` of memory, here and on the GPU: the oldest go
    // at once, and the hold is said to be cut short.
    held.push_back(Held {
        came: now,
        shown: f,
        raw,
        ts,
        not_before,
    });
    slot.pics.holding.store(true, Ordering::Relaxed);
    let mut over = held.len().saturating_sub(HELD_MOST);
    let by_count = over > 0;
    let most = slot.pics.held_most;
    let mut bytes: usize = held.iter().map(Held::bytes).sum();
    while bytes > most && over + 1 < held.len() {
        bytes -= held[over].bytes();
        over += 1;
    }
    // (Only pictures sent on before their time cut it: one due anyway doesn't.)
    let early = held
        .get(over.saturating_sub(1))
        .is_some_and(|h| h.came + Duration::from_millis(u64::from(hold)) > now);
    release(slot, &mut held, now, over);
    drop(held);
    if over > 0 && early {
        cut_short(
            slot,
            now,
            if by_count {
                CutBy::Pictures
            } else {
                CutBy::Memory
            },
        );
    }
}

/// What cuts an input's hold short: the most pictures held (`HELD_MOST`), or the most
/// memory ([`SwitcherConfig::held_mb`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CutBy {
    Pictures,
    Memory,
}

impl CutBy {
    /// As the state says it.
    pub(super) fn name(self) -> &'static str {
        match self {
            CutBy::Pictures => "pictures",
            CutBy::Memory => "memory",
        }
    }
}

/// An input's hold cut short (its oldest held pictures shown early): since when, when it
/// last was, and by what.
pub(super) struct HoldCut {
    since: Instant,
    last: Instant,
    by: CutBy,
}

/// A hold cut short this long ago and not since is over.
const CUT_OVER_AFTER: Duration = Duration::from_secs(2);

/// An input's hold cut short now: said once in the log as it starts (not each picture),
/// and in the state while it lasts.
fn cut_short(slot: &Slot, now: Instant, by: CutBy) {
    let mut cut = slot.pics.cut.lock_ok();
    if let Some(c) = cut.as_mut() {
        (c.last, c.by) = (now, by);
        return;
    }
    *cut = Some(HoldCut {
        since: now,
        last: now,
        by,
    });
    slot.pics.cut_short.store(true, Ordering::Relaxed);
    drop(cut);
    let most = match by {
        CutBy::Pictures => format!("{HELD_MOST} pictures"),
        CutBy::Memory => format!("{} MiB, `held_mb`", slot.pics.held_most >> 20),
    };
    idn_open_protocol::log::log(&format!(
        "switcher: input {}: its picture delay is cut short, {} ms of {} ms: its held \
         pictures reach the most an input may hold ({most})",
        slot.id,
        slot.pics.reached_ms.load(Ordering::Relaxed),
        picture_hold_ms(slot),
    ));
}

/// An input's hold no longer cut short (none sent on early for [`CUT_OVER_AFTER`]):
/// said once in the log.
pub(super) fn cut_over(slot: &Slot, now: Instant) {
    let mut cut = slot.pics.cut.lock_ok();
    let calm = |c: &&HoldCut| now.saturating_duration_since(c.last) >= CUT_OVER_AFTER;
    let Some(c) = cut.as_ref().filter(calm) else {
        return;
    };
    let lasted = c.last.duration_since(c.since);
    *cut = None;
    slot.pics.cut_short.store(false, Ordering::Relaxed);
    drop(cut);
    idn_open_protocol::log::log(&format!(
        "switcher: input {}: its picture delay is no longer cut short ({} ms; it was for \
         {:.0} s)",
        slot.id,
        picture_hold_ms(slot),
        lasted.as_secs_f64(),
    ));
}

/// Why an input's hold is cut short now, if it is (the state's `delay.cut_short`).
pub(super) fn cut_by(slot: &Slot) -> Option<CutBy> {
    if !slot.pics.cut_short.load(Ordering::Relaxed) {
        return None;
    }
    slot.pics.cut.lock_ok().as_ref().map(|c| c.by)
}

/// A picture held back: when it came, the picture as shown (through its filters), as it
/// came, and its timestamp.
pub(super) struct Held {
    came: Instant,
    shown: Arc<Frame>,
    raw: Arc<Frame>,
    ts: Option<i64>,
    /// Not the input's picture before this, whatever its hold (its frame synchroniser's
    /// moment for it).
    not_before: Option<Instant>,
}

impl Held {
    /// Its memory, bytes: the picture as shown, and as it came when its filters made
    /// another of it.
    fn bytes(&self) -> usize {
        self.shown.bytes()
            + if Arc::ptr_eq(&self.shown, &self.raw) {
                0
            } else {
                self.raw.bytes()
            }
    }
}

/// The memory an input's held pictures may take at most, bytes: `set` MiB
/// ([`SwitcherConfig::held_mb`]), else `IDN_SWITCHER_HELD_MB`'s, 64 to 65536; else 2048.
pub(super) fn held_bytes_most(set: Option<u32>) -> usize {
    let mb = set.map(|n| n as usize).or_else(|| {
        let v = idn_common::switches::value("IDN_SWITCHER_HELD_MB")?;
        v.trim().parse::<usize>().ok()
    });
    mb.map_or(2048, |n| n.clamp(64, 65_536)) << 20
}

/// Pictures held back at most, per input (2.5 s at 120 a second).
pub(super) const HELD_MOST: usize = 300;

/// The most a picture delay may be, and the least and most a sound delay, ms (§S.28).
pub(super) const PICTURE_DELAY_MOST: u32 = 2000;
pub(super) const SOUND_DELAY_LEAST: i32 = -500;
pub(super) const SOUND_DELAY_MOST: i32 = 2000;

/// How long an input's pictures are held back, ms.
pub(super) fn picture_hold_ms(slot: &Slot) -> u32 {
    slot.pics.hold_ms.load(Ordering::Relaxed)
}

/// An input's picture delay and sound delay as asked (§S.28), ms.
pub(super) fn delays_of(slot: &Slot) -> (u32, i32) {
    (
        slot.pics.delay_ms.load(Ordering::Relaxed),
        slot.sound.sound_delay_ms.load(Ordering::Relaxed),
    )
}

/// An input's own sound against its delays (its picture delay, and its sound delay above
/// zero): held back by them less what its source, a desk, says it is late.
pub(super) fn input_lined_up(slot: &Slot) -> LinedUp {
    LinedUp::of(
        slot.sound.audio_offset_ms.load(Ordering::Relaxed),
        slot.sound.desk_late_us.load(Ordering::Relaxed) as f32 / 1000.0,
    )
}

/// How long an input's own sound is held back ([`input_lined_up`]).
pub(super) fn sound_hold(slot: &Slot) -> Duration {
    Duration::from_micros((input_lined_up(slot).held_ms * 1000.0).round() as u64)
}

/// The latency of a lane of an input's own sound, ms: the sound buffer's, and what its
/// delays hold its sound back by ([`input_lined_up`]).
/// The delay of the sound that comes without pictures (`State::delay_ms`) is not in it.
pub(super) fn sound_latency_ms(slot: &Slot) -> u32 {
    SOUND_BUFFER_MS + input_lined_up(slot).held_ms.round() as u32
}

/// The pictures an input holds back now, and their memory in bytes (here and on the GPU).
pub(super) fn held_now(slot: &Slot) -> (usize, usize) {
    let held = slot.pics.held.lock_ok();
    (held.len(), held.iter().map(Held::bytes).sum())
}

/// A picture shown: the input's newest from here on (`raw`: as it came, for its moving
/// filters and its still).
fn show(slot: &Slot, f: Arc<Frame>, raw: Arc<Frame>, ts: Option<i64>) {
    *slot.pics.raw.lock_ok() = Some((raw, Instant::now()));
    let mut latest = slot.pics.latest.lock_ok();
    if let Some(ts) = ts {
        slot.sound.picture_ts.store(ts, Ordering::Relaxed);
    }
    *latest = Some(f);
    drop(latest);
    slot.pics.seq.fetch_add(1, Ordering::Relaxed);
}

/// The held pictures whose time has come (and the first `at_least`, come or not): the
/// newest of them shown, those before it passed over (they would have been shown and
/// replaced between two looks). A picture's time is its hold after it came, the hold as
/// it is now: a delay made shorter is in force at once (the pictures waited out the old
/// one while the sound already had the new). Its timestamp is that
/// much later too (the sound is stamped against the picture shown as against one that
/// came then).
fn release(
    slot: &Slot,
    held: &mut std::collections::VecDeque<Held>,
    now: Instant,
    at_least: usize,
) {
    let hold = picture_hold_ms(slot);
    let wait = Duration::from_millis(u64::from(hold));
    // (One its frame synchroniser placed: at the moment that gave it, its hold counted
    // in there.)
    let due = held
        .iter()
        .take_while(|h| h.not_before.unwrap_or(h.came + wait) <= now)
        .count()
        .max(at_least);
    if let Some(h) = held.drain(..due.min(held.len())).next_back() {
        let waited = stamped_wait(now.saturating_duration_since(h.came), wait);
        slot.pics
            .reached_ms
            .store(waited.as_millis() as u32, Ordering::Relaxed);
        let waited = waited.as_micros() as i64 * 10;
        show(slot, h.shown, h.raw, h.ts.map(|t| t + waited));
    }
    if held.is_empty() {
        slot.pics.holding.store(false, Ordering::Relaxed);
    }
}

/// What a held picture's time is moved by when it is shown after `all`, its input's hold
/// being `wait`: what it waited, and no more than the hold. One sent on early has waited
/// less. One the frame synchroniser placed has waited longer, up to a frame: that wait is
/// not a delay that was asked for, and the sound held back with it keeps its time too
/// (`SlotSound::audio_tail`), so a time moved by it put the program's sound that much too
/// early for whoever lines sound and pictures up by their times.
fn stamped_wait(all: Duration, wait: Duration) -> Duration {
    all.min(wait)
}

/// The inputs' held pictures whose time has come, shown: by the frame clock before each
/// frame (a picture is due between two of its source's, and a source that stopped sends
/// no next one to show its last).
pub(super) fn release_held(inputs: &BTreeMap<u32, Arc<Slot>>) {
    let now = Instant::now();
    for slot in inputs.values() {
        if slot.pics.holding.load(Ordering::Relaxed) {
            release(slot, &mut slot.pics.held.lock_ok(), now, 0);
        }
        // A hold cut short that no longer is (said once).
        if slot.pics.cut_short.load(Ordering::Relaxed) {
            cut_over(slot, now);
        }
    }
}

/// A delay input's worker: keep the source input's recent pictures and hand this input the
/// one from `by_ms` ago, so it shows the source late. Video only. Memory is the delay in
/// frames times a picture, so a long delay on a big picture costs real RAM.
pub(super) fn delay_worker(slot: &Arc<Slot>, shared: &std::sync::Weak<Shared>) {
    let (src_id, by) = match slot.source() {
        Source::Delay { input, by_ms } => (*input, Duration::from_millis(*by_ms as u64)),
        _ => return,
    };
    let period = match shared.upgrade() {
        Some(sh) => {
            let (num, den) = (sh.cfg.fps.0.max(1) as u64, sh.cfg.fps.1.max(1) as u64);
            Duration::from_nanos(1_000_000_000 * den / num)
        }
        None => return,
    };
    // The source's recent pictures, oldest first, each with when it was taken here.
    let mut ring: std::collections::VecDeque<(Instant, Arc<Frame>)> =
        std::collections::VecDeque::new();
    let cap = (by.as_secs_f64() / period.as_secs_f64()).ceil() as usize + 8;
    let mut last_seq = u64::MAX;
    while !slot.link.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let Some(sh) = shared.upgrade() else {
            return;
        };
        match sh.inputs.lock_ok().get(&src_id).cloned() {
            Some(src) => {
                // Take the source's newest picture when it changes.
                let seq = src.pics.seq.load(Ordering::Relaxed);
                if seq != last_seq {
                    last_seq = seq;
                    if let Some(f) = src.pics.latest.lock_ok().clone() {
                        ring.push_back((now, f));
                        while ring.len() > cap {
                            ring.pop_front();
                        }
                    }
                }
                // Show the newest picture at least `by` old; drop the ones it passes.
                let mut out = None;
                while let Some((t, _)) = ring.front() {
                    if now.saturating_duration_since(*t) >= by {
                        out = ring.pop_front().map(|(_, f)| f);
                    } else {
                        break;
                    }
                }
                if let Some(f) = out {
                    store(slot, f, None);
                    if !slot.status.connected.swap(true, Ordering::Relaxed) {
                        let mut s = sh.state.lock_ok();
                        bump(&mut s, &sh.changed);
                    }
                }
            }
            // The source went away: stop following it.
            None => slot.status.connected.store(false, Ordering::Relaxed),
        }
        drop(sh);
        let elapsed = now.elapsed();
        if elapsed < period {
            std::thread::sleep(period - elapsed);
        }
    }
}

/// Filters that move (a scroll) on an input whose pictures don't (a still, a title, a
/// paused file): its last picture filtered again each frame.
pub(super) fn filters_tick(sh: &Arc<Shared>) {
    let (num, den) = (sh.cfg.fps.0.max(1) as u64, sh.cfg.fps.1.max(1) as u64);
    let period = Duration::from_nanos(1_000_000_000 * den / num);
    // No input with moving filters at the last look: looked at again a few times a second
    // rather than each frame (a scroll added starts within a quarter second).
    let mut idle = false;
    while !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(if idle {
            period.max(Duration::from_millis(250))
        } else {
            period
        });
        idle = true;
        let slots: Vec<Arc<Slot>> = sh.inputs.lock_ok().values().cloned().collect();
        for slot in slots {
            let Some(chain) = slot.pics.filters.lock_ok().clone().filter(|c| c.animated()) else {
                continue;
            };
            idle = false;
            let raw = slot.pics.raw.lock_ok().clone();
            if let Some((f, at)) = raw.filter(|(_, at)| at.elapsed() >= period) {
                let out = Arc::new(chain.apply(&f, filter_time()));
                // Unless a new picture came meanwhile.
                if slot
                    .pics
                    .raw
                    .lock_ok()
                    .as_ref()
                    .is_some_and(|(_, a)| *a == at)
                {
                    *slot.pics.latest.lock_ok() = Some(out);
                    slot.pics.seq.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

/// The program size version of an input's newest picture (cached until a new one), its
/// timestamp noted as shown: 4:2:2 (a 4:2:0 picture kept so for the CPU compositor,
/// §S.2a, is written up for those that take this).
pub(super) fn fitted(slot: &Slot, w: usize, h: usize) -> Option<Arc<Frame>> {
    fitted_as(slot, w, h, crate::frame::Sampling::S422)
}

/// As [`fitted`], its chroma laid out as `s`: 4:2:0 for the CPU compositor working in
/// 4:2:0 (§S.2a), cached apart from the 4:2:2 one. A picture already so (a 4:2:0 picture
/// kept so, a scene drawn so) is taken as it is.
pub(super) fn fitted_as(
    slot: &Slot,
    w: usize,
    h: usize,
    s: crate::frame::Sampling,
) -> Option<Arc<Frame>> {
    let seq = slot.pics.seq.load(Ordering::Relaxed);
    let mut cache = match s {
        crate::frame::Sampling::S422 => slot.pics.fitted.lock_ok(),
        crate::frame::Sampling::S420 => slot.pics.fitted_420.lock_ok(),
    };
    if let Some((n, f, ts)) = cache.as_ref()
        && *n == seq
    {
        slot.sound.shown_ts.store(*ts, Ordering::Relaxed);
        return Some(f.clone());
    }
    let raw = shown(slot)?;
    let ts = slot.sound.shown_ts.load(Ordering::Relaxed);
    let f = if (raw.width, raw.height) == (w, h) {
        // Coefficients (asked for while there was to be a GPU) as samples: the CPU's
        // compositing found no planes in them, so mixes, keys and fade to black did
        // nothing, and a mix from an empty bus panicked.
        if raw.deferred() || raw.sampling != s {
            Arc::new(raw.fitted_as(w, h, s))
        } else {
            raw
        }
    } else {
        Arc::new(raw.fitted_as(w, h, s))
    };
    *cache = Some((seq, f.clone(), ts));
    Some(f)
}

/// A preset input's or a virtual shot's worker (§S.21): the camera's pictures as they are,
/// or the part of them the shot looks at (cut and scaled again when the picture or the
/// view changes).
pub(super) fn follow_worker(slot: &Arc<Slot>, shared: &std::sync::Weak<Shared>) {
    let src_id = match slot.source() {
        Source::Ptz { camera, .. } => *camera,
        Source::Virtual { input, .. } => *input,
        _ => return,
    };
    let Some((w, h, period)) = shared.upgrade().map(|sh| {
        let (num, den) = (sh.cfg.fps.0.max(1) as u64, sh.cfg.fps.1.max(1) as u64);
        (
            sh.cfg.width,
            sh.cfg.height,
            Duration::from_nanos(1_000_000_000 * den / num),
        )
    }) else {
        return;
    };
    let (mut last_seq, mut last_view) = (u64::MAX, None::<(f32, f32, f32)>);
    // Whether the picture made last was the small one: one wanted whole later is made
    // again, even of a still source.
    let mut last_small = false;
    // How long a picture takes to make (smoothed): a 4K camera's, cut and scaled on the
    // CPU, took longer than half a period.
    let mut making = Duration::ZERO;
    while !slot.link.stop.load(Ordering::Relaxed) {
        let Some(sh) = shared.upgrade() else {
            return;
        };
        // Made before each of the compositor's frames, for that frame's time, by as long
        // as making takes (at least half a period): on a clock of its own the worker
        // drifted against the frames, which then took a picture twice and skipped the
        // next (a move stood still a frame, then jumped twice as far).
        let clock = *sh.clock.frame_clock.lock_ok();
        let lead = (making + making / 4 + Duration::from_millis(2)).clamp(period / 2, period * 2);
        let (due, wake, frame) = next_frame(clock, period, lead, Instant::now());
        drop(sh);
        std::thread::sleep(wake.saturating_duration_since(Instant::now()));
        let Some(sh) = shared.upgrade() else {
            return;
        };
        let src = sh.inputs.lock_ok().get(&src_id).cloned();
        match src {
            Some(src) => {
                let seq = src.pics.seq.load(Ordering::Relaxed);
                let run = sh.cams.views.lock_ok().get(&slot.id).copied();
                let latest = src.pics.latest.lock_ok().clone();
                let view = run
                    .zip(latest.as_ref())
                    .map(|(r, f)| r.now_on(f.width, f.height, w, h, due));
                let key = view.map(|v| (v.x, v.y, v.zoom));
                // On a bus the GPU crops the camera itself (gpu_scene); a picture here is
                // needed whole only where the CPU takes it, else small and a frame in four
                // for the multiview's tile, or once a second with no multiview shown (the
                // API's thumbnail: rebuilding the 4K camera's pixels a frame in four was a
                // sixth of a core for nothing).
                let small = view.is_some()
                    && sh.comp.views_on_gpu.load(Ordering::Relaxed)
                    && !wanted_whole(&sh, slot);
                let multiview = multiview_wanted(&sh);
                let skip = small
                    && clock.is_some_and(|(_, p, _)| {
                        let every = if multiview {
                            4
                        } else {
                            (1_000_000_000 / p.as_nanos().max(1)).max(1) as u64
                        };
                        // (By the frame's number: counted from the clock's time, which
                        // is the frame now waited for, it was 1 or 2 every time and the
                        // small picture was never made.)
                        !frame.is_multiple_of(every)
                    });
                let (w, h) = if small { ((w / 2) & !1, h / 2) } else { (w, h) };
                if (seq != last_seq || key != last_view || small != last_small)
                    && !skip
                    && let Some(f) = latest
                {
                    last_seq = seq;
                    last_view = key;
                    last_small = small;
                    let t_make = Instant::now();
                    let out = match view {
                        // The whole picture at the program's size: as it is.
                        Some(v)
                            if (f.width, f.height) == (w, h)
                                && v.crop(f.width, f.height, w, h) == (0.0, 0.0, 1.0, 1.0) =>
                        {
                            f
                        }
                        Some(v) => Arc::new(f.scaled(v.crop(f.width, f.height, w, h), w, h)),
                        None => f,
                    };
                    store(slot, out, None);
                    making = (making * 3 + t_make.elapsed()) / 4;
                }
                let up = src.status.connected.load(Ordering::Relaxed);
                if slot.status.connected.swap(up, Ordering::Relaxed) != up {
                    let mut s = sh.state.lock_ok();
                    bump(&mut s, &sh.changed);
                }
            }
            None => slot.status.connected.store(false, Ordering::Relaxed),
        }
    }
}

/// Keeps the inputs feeding `mixer` (each through the lane `lane_of` gives, at its
/// latency) as `want`: lanes made for those that came, dropped for those that went.
pub(super) fn follow(
    mixer: &Arc<Mixer>,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    lane_of: fn(&Slot) -> &InputLane,
    want: Vec<(u32, u32)>,
    from: &mut Vec<(u32, u32)>,
) {
    if want == *from {
        return;
    }
    // Only the lanes that went dropped and those that came made, as the program's: a lane
    // made again for an input still heard was silent until it filled.
    for old in from.iter().filter(|o| !want.contains(o)) {
        if let Some(slot) = inputs.get(&old.0) {
            *lane_of(slot).lock_ok() = None;
        }
    }
    for &(id, lat) in want.iter().filter(|l| !from.contains(l)) {
        let lane = mixer.lane(&LaneConfig {
            latency_ms: lat,
            max_correction_ppm: 1000.0,
            // (As the program's lanes: no step a few seconds in.)
            keep_start_level: true,
            // (A frame is taken at once: what that needs is held from the start.)
            cover_start: true,
            ..Default::default()
        });
        *lane_of(&inputs[&id]).lock_ok() = Some((lane, lat, None));
    }
    *from = want;
}

/// Forgets the preset a camera was last sent to: it may not be there (or no longer), and
/// the next cut to it sends it again. `link`: only while that is the camera's VISCA link.
pub(super) fn forget_preset(sh: &Shared, camera: u32, link: Option<&Arc<crate::ptz::ViscaLink>>) {
    {
        let mut cams = sh.cams.cameras.lock_ok();
        let Some(c) = cams.get_mut(&camera) else {
            return;
        };
        let same = |l: &Arc<_>| c.visca.as_ref().is_some_and(|v| Arc::ptr_eq(v, l));
        if !link.is_none_or(same) || c.last_preset.take().is_none() {
            return;
        }
    }
    let mut s = sh.state.lock_ok();
    bump(&mut s, &sh.changed);
}

/// Sends a move to a camera by its control (§S.21).
pub(super) fn camera_move(sh: &Shared, camera: u32, m: crate::ptz::Move) -> Result<(), String> {
    let slot = sh
        .inputs
        .lock_ok()
        .get(&camera)
        .cloned()
        .ok_or_else(|| format!("no input {camera}"))?;
    let (control, visca) = {
        let mut cams = sh.cams.cameras.lock_ok();
        let c = cams
            .get_mut(&camera)
            .ok_or_else(|| format!("input {camera} has no camera control set"))?;
        // (Before it is sent: a camera's refusal can come back before the sending is
        // through, and takes this away again.)
        if let crate::ptz::Move::Recall { preset, .. } = m {
            c.last_preset = Some(preset);
        }
        (c.control.clone(), c.visca.clone())
    };
    let r = match control {
        crate::ptz::Control::Network => match slot.link.input.lock_ok().clone() {
            Some(input) => {
                for xml in m.ndi() {
                    input.send_metadata(&xml);
                }
                Ok(())
            }
            None if slot.link.input_cfg.get().is_some() || slot.waits() => {
                Err("not connected yet".to_owned())
            }
            None => Err("not a network input".to_owned()),
        },
        crate::ptz::Control::Visca { .. } => visca
            .ok_or_else(|| "no VISCA link".to_owned())?
            .send(m)
            .map_err(|e| format!("VISCA: {e}")),
    };
    if let Some(c) = sh.cams.cameras.lock_ok().get_mut(&camera) {
        c.error = r.as_ref().err().cloned();
        // A move away (drive, zoom, focus, stop, home, a failed recall) leaves the
        // preset: the next cut to it sends it again.
        use crate::ptz::Move;
        match (&r, m) {
            (Ok(()), Move::Recall { .. }) => {}
            (_, Move::Store { .. } | Move::AutoFocus) => {}
            _ => c.last_preset = None,
        }
    }
    r
}

/// A preset input `id` shown on a bus (in its scene): its camera moved to its preset — for
/// preview only when the camera isn't on air through another input (`on_air`: what the
/// program shows); not again when it is there already.
pub(super) fn recall_for(sh: &Arc<Shared>, id: u32, on_air: &[u32], to_program: bool) {
    let inputs = sh.inputs.lock_ok().clone();
    let Some(Source::Ptz { camera, preset }) = inputs.get(&id).map(|s| s.source().clone()) else {
        return;
    };
    let camera_of = |i: u32| match inputs.get(&i).map(|s| s.source()) {
        Some(Source::Ptz { camera, .. }) => Some(*camera),
        Some(_) => Some(i),
        None => None,
    };
    let on_air = on_air
        .iter()
        .any(|&p| p != id && camera_of(p) == Some(camera));
    if !to_program && on_air {
        return;
    }
    let already = sh
        .cams
        .cameras
        .lock_ok()
        .get(&camera)
        .is_some_and(|c| c.last_preset == Some(preset));
    if !already {
        // On a thread of its own: a camera that doesn't answer (DNS, a 2 s connect, twice)
        // held up tally and the other triggers. One a camera at a time, the latest preset
        // wanted taken by it (cutting back and forth stacked a thread
        // per recall behind an unreachable camera).
        // (Per switcher: two in a process with a camera of the same id shared one thread,
        // which moved the first one's camera.)
        let key = camera;
        {
            let mut r = sh.cams.recalls.lock_ok();
            let e = r.entry(key).or_insert((false, None));
            e.1 = Some(preset);
            if e.0 {
                return; // the camera's thread takes it next
            }
            e.0 = true;
        }
        let shared = sh.clone();
        let spawned = std::thread::Builder::new()
            .name("idn-ptz-recall".into())
            .spawn(move || {
                loop {
                    let next = {
                        let mut r = shared.cams.recalls.lock_ok();
                        let e = r.entry(key).or_insert((true, None));
                        match e.1.take() {
                            Some(p) => p,
                            None => {
                                e.0 = false;
                                return;
                            }
                        }
                    };
                    let _ = camera_move(
                        &shared,
                        camera,
                        crate::ptz::Move::Recall {
                            preset: next,
                            speed: 1.0,
                        },
                    );
                }
            });
        // (Not started: the camera free again, else its recalls stopped for good.)
        if spawned.is_err() {
            let mut r = sh.cams.recalls.lock_ok();
            if let Some(e) = r.get_mut(&key) {
                e.0 = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An unused input is kept while the Node or the site's list is away and for a few
    /// seconds after, then let go as ever; with both there, or none, it isn't kept.
    #[test]
    fn unused_inputs_are_kept_while_what_they_need_is_away() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let (there, gone) = (Some(true), Some(false));
        // The Node, then the list; the other one there, or none.
        for other in [there, None] {
            for of_node in [true, false] {
                let mut away = Away::default();
                let mut keeps = |x: Option<bool>, now| {
                    let (node, list) = if of_node { (x, other) } else { (other, x) };
                    away.keeps(node, list, now)
                };
                assert!(!keeps(None, at(0)), "a switcher without it");
                assert!(!keeps(there, at(0)));
                // Away for an hour.
                assert!(keeps(gone, at(1)));
                assert!(keeps(gone, at(3600)));
                // Back: 5 s more.
                assert!(keeps(there, at(3601)));
                assert!(keeps(there, at(3604)));
                assert!(!keeps(there, at(3605)));
                assert!(!keeps(there, at(3700)));
                // Away again.
                assert!(keeps(gone, at(3701)));
            }
        }
        // The one back while the other is still away.
        let mut away = Away::default();
        assert!(away.keeps(gone, gone, at(0)));
        assert!(away.keeps(there, gone, at(100)));
        assert!(away.keeps(there, there, at(104)));
        assert!(!away.keeps(there, there, at(105)));
    }
}
