//! The switcher's inputs: receiving, their pictures made the input's (filters, when each is
//! due),
//! fitted, cameras followed and moved.

use super::*;
use crate::frame::{Original, Samples};
use crate::way_back::WayBack;
use idn_open_protocol::color::Transfer;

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
        // (Before what they are set for is read.)
        slot.link.reopen.store(false, Ordering::Relaxed);
        slot.link.reopen_unseen.store(false, Ordering::Relaxed);
        let mut cfg = base.clone();
        // The site's encryption, from a Node reached since it was added.
        if takes_site(&cfg)
            && let Some(sh) = shared.upgrade()
        {
            (cfg.secure, cfg.discovery_server) = sh.site();
        }
        // One of the switcher's own players that runs without the Node for now.
        if (shared.upgrade())
            .is_some_and(|sh| sh.routing.unencrypted.lock_ok().contains(&cfg.source))
        {
            cfg.secure = None;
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
        // All its source's bits, while the program's mix takes them (§S.9).
        let deep = (shared.upgrade()).is_some_and(|sh| mixing_choice::asks_deep(&sh));
        slot.link.asked_deep.store(deep, Ordering::Relaxed);
        if deep {
            (cfg.precise, cfg.precise_coefficients) = (true, true);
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
        // into use).
        *slot.link.input.lock_ok() = None;
        drop(input);
        slot.link.active.store(false, Ordering::Relaxed);
        slot.status.running.store(false, Ordering::Relaxed);
        slot.status.connected.store(false, Ordering::Relaxed);
        // One of the switcher's own players, taken again at once: its last picture stays until
        // the next comes, as when it ends and is started again.
        if base.source.starts_with("127.0.0.1:")
            && !slot.link.stop.load(Ordering::Relaxed)
            && wanted_now(slot, idle_after)
        {
            continue;
        }
        // (Its pictures held back too: they played on for the hold, and the last stayed
        // as a frozen picture of a disconnected input.)
        let mut gone = Gone::new();
        slot.pics.store.lock_ok().clear(Instant::now(), &mut gone);
        drop(gone);
        *slot.pics.fitted.lock_ok() = None;
        *slot.pics.fitted_420.lock_ok() = None;
        *slot.pics.tile.lock_ok() = None;
        *slot.pics.tile_small.lock_ok() = None;
        // Its chroma unknown again: a gone 4:2:2 source no longer holds the compositor
        // in 4:2:2 (§S.2a).
        slot.status.chroma_in.store(0, Ordering::Relaxed);
        *slot.status.colours.lock_ok() = None;
        slot.status.woven.store(false, Ordering::Relaxed);
        if let Some(sh) = shared.upgrade() {
            let mut s = sh.state.lock_ok();
            bump(&mut s, &sh.changed);
        }
    }
}

/// Whether its connection is to be made again now: asked for at once, or at a moment nobody
/// sees ([`SlotLink::reopen_unseen`]).
fn reopens(slot: &Slot) -> bool {
    slot.link.reopen.load(Ordering::Relaxed)
        || slot.link.reopen_unseen.load(Ordering::Relaxed)
            && unseen(
                slot.status.connected.load(Ordering::Relaxed),
                *slot.link.told.lock_ok(),
            )
}

/// Whether nobody sees an input's connection made again: there is none (`connected`), or it is
/// off the program, as its source was `told` last (`None`: not yet, so it isn't known).
fn unseen(connected: bool, told: Option<Told>) -> bool {
    !connected || told.is_some_and(|(program, _, _)| !program)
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
/// have done with half a frame to spare, or for a longer while with the quarter it needs
/// ([`SwitcherConfig::frame_sync_back`]): pictures that always come between a quarter and
/// half a frame early stayed a frame later for good after one disturbance. Where it is
/// raised again soon after, both wait for twice as long. (Placed by when the first pictures came;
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
    /// How many pictures in a row must do with a lower lag before it is brought down, those
    /// that did, and the lag they needed.
    back: WayBack,
    calm: u32,
    calm_lag: i64,
    /// For a test: site time is the time since this.
    #[cfg(test)]
    fake_site: Option<Instant>,
}

/// Pictures in a stretch of the lag's bookkeeping (5 s at 30 a second).
const SYNC_STRETCH: u32 = 150;

impl FrameSync {
    /// How long until the way back ([`SwitcherConfig::frame_sync_back`]), in pictures at the
    /// program's rate.
    fn set_back(&mut self, (first, most): (Duration, Duration)) {
        let pictures = |d: Duration| {
            let n = d.as_millis() * u128::from(self.fps.0) / (u128::from(self.fps.1.max(1)) * 1000);
            u32::try_from(n).unwrap_or(u32::MAX)
        };
        self.back.limits(pictures(first), pictures(most));
    }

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
        let (was, needs) = (self.lag, frames_up(need));
        let mut lag = was.unwrap_or(needs).max(needs);
        if was.is_some_and(|w| needs > w) {
            self.back.trouble();
        } else {
            self.back.goes_well();
        }
        (self.calm, self.calm_lag) = match (needs < lag, self.calm) {
            (false, _) => (0, 0),
            (true, 0) => (1, needs),
            (true, n) => (n.saturating_add(1), self.calm_lag.max(needs)),
        };
        let asked = self.back.asked();
        self.need.0 = if self.seen == 0 {
            need
        } else {
            self.need.0.max(need)
        };
        self.seen += 1;
        if self.seen >= SYNC_STRETCH {
            // (Not from the first stretch alone: a start's pictures come as they can.)
            if self.need.1 != 0 && (!self.back.asks_more() || self.calm >= asked) {
                lag = lag.min(frames_up(self.need.0.max(self.need.1) + period / 4));
            }
            (self.need, self.seen) = ((0, self.need.0), 0);
        }
        if asked > 0 && self.calm >= asked {
            lag = lag.min(self.calm_lag);
        }
        if was.is_some_and(|w| lag < w) {
            self.back.back();
            (self.calm, self.calm_lag) = (0, 0);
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

    /// For a test: the switcher's setting, at the rate set before.
    pub(super) fn set_back_for_test(&mut self, back: (Duration, Duration)) {
        self.set_back(back);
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
    let (asked, back) = shared.upgrade().map_or_else(Default::default, |sh| {
        let asked = sh.clock.frame_sync.load(Ordering::Relaxed);
        (asked, sh.cfg.frame_sync_back)
    });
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
    s.set_back(back);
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
/// off or site time isn't known: as it comes. With it, how long the synchroniser holds it
/// beyond its delay, µs, which is kept for the state too (`sync_us`: of the last that came).
fn sync_hold(slot: &Slot, stamp: i64, now: Instant, hold_ms: u32) -> Option<(Instant, u32)> {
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
    let waits = (ahead.max(0) / 1000) as u32;
    slot.pics.sync_us.store(waits, Ordering::Relaxed);
    if let Some(lag) = changed {
        idn_open_protocol::log::log(&format!(
            "switcher: input {}: frame synchroniser: its pictures are shown {lag} frame(s) \
             after their time",
            slot.id
        ));
    }
    let wait = (ahead + delay - period / 2).max(0) as u64;
    Some((now + Duration::from_nanos(wait), waits))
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
/// `idle_after`): the newest picture kept; its sound into rings by its sample numbers, where
/// every mix reads it.
/// Pictures are made the input's (converted, filtered) on a thread of their own, the
/// newest kept: a 4K file's picture with a filter took longer than its sound's blocks
/// come, and the sound waited behind it (gaps in the program's sound).
fn receive(
    slot: &Arc<Slot>,
    input: &Input,
    shared: &std::sync::Weak<Shared>,
    idle_after: Duration,
) {
    // (Its sound is resampled on this thread.)
    idn_common::rt::flush_denormals();
    let Some(timed) = shared.upgrade().map(|sh| sh.sound.timed.clone()) else {
        return;
    };
    let mut source = timed.source();
    let mailbox: Arc<Mailbox> = Arc::default();
    let maker = {
        let (slot, mailbox, shared) = (slot.clone(), mailbox.clone(), shared.clone());
        std::thread::Builder::new()
            .name("idn-switcher-pi".into())
            .spawn(move || {
                let (m, cv) = &*mailbox;
                let mut maker = Maker::default();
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
                    make_ready(&slot, &shared, &mut maker, next);
                }
            })
    };
    #[cfg(feature = "gpu")]
    let mut shq = ShqOnGpu::default();
    // Pictures there in other colours made the program's there.
    #[cfg(feature = "gpu")]
    let mut recolour = RecolourOnGpu::default();
    // Without a picture thread they are made ready here.
    let mut maker_here = Maker::default();
    // The colours last noted for the state.
    let mut colours = None;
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
    slot.sound.came_to.store(0, Ordering::Relaxed);
    let mut away = Away::default();
    while !slot.link.stop.load(Ordering::Relaxed) && !reopens(slot) {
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
                // (Of a rate that never settles beside the program's, all are taken: the
                // rule for other rates spreads them over the frames.)
                let rate = (v.header.frame_rate_n, v.header.frame_rate_d);
                let by_rule = shared.upgrade().is_some_and(|sh| rule_alone(&sh, rate));
                if let Some((t, fps)) = site {
                    grid_last = Some(t);
                    if grid_pick && !by_rule && !on_grid(was, t, fps) {
                        slot.status.arrived.fetch_add(1, Ordering::Relaxed);
                        slot.status.off_grid.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
                // At the program's rate, both on the site's time: its frame synchroniser
                // (§S.2, frame synchroniser).
                let on_site = site.filter(|_| !by_rule);
                sync_note(slot, shared, v.header.timestamp, was, on_site);
                rate_note(slot, shared, rate);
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
                // Two fields to be made one picture, or other colours than the program's:
                // the picture thread's work (colours of a picture on the GPU: done there).
                let woven = v.header.interlaced();
                slot.status.woven.store(woven, Ordering::Relaxed);
                let fields = slot.pics.fields.lock_ok().top_first(woven);
                let program = shared.upgrade().map(|sh| sh.cfg.hdr).unwrap_or_default();
                let convert = other_colours(&v.rgb, program);
                let c = (v.rgb.matrix, v.rgb.limited, v.rgb.transfer, v.rgb.primaries);
                let deep = v.color.bits > 8 || v.rgb.transfer != Transfer::Sdr;
                if colours != Some((c, convert, deep)) {
                    colours = Some((c, convert, deep));
                    note_colours(slot, &v.rgb, convert);
                    slot.link.comes_deep.store(deep, Ordering::Relaxed);
                    if let Some(sh) = shared.upgrade() {
                        mixing_choice::ask_input(&sh, slot);
                    }
                }
                let from = convert.then_some(v.rgb);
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
                    let keep = shared
                        .upgrade()
                        .is_some_and(|sh| mixing_choice::mixes_light(&sh));
                    let stamp = v.header.timestamp;
                    let what = (v.rgb, keep, fields, from);
                    if let Some(came) = from_gpu(slot, &mut recolour, (g, hand), stamp, what) {
                        hand_on(
                            slot,
                            shared,
                            &mailbox,
                            maker.is_some(),
                            &mut maker_here,
                            came,
                        );
                    }
                    continue;
                }
                // A camera as coefficients (no alpha): reconstructed on the GPU once, here,
                // and handed on as a picture there. The compositor and the scene drawer
                // (a mix's virtual shot of it) each packed and reconstructed it again every
                // frame, 13 MB of a 4K camera's words written twice.
                #[cfg(feature = "gpu")]
                if fields.is_none()
                    && let Some((g, hand)) = shq.picture(&v, slot, input, shared)
                {
                    slot.status.decode_path.store(3, Ordering::Relaxed);
                    let keep = shared
                        .upgrade()
                        .is_some_and(|sh| mixing_choice::mixes_light(&sh));
                    let stamp = v.header.timestamp;
                    let what = (v.rgb, keep, None, from);
                    if let Some(came) = from_gpu(slot, &mut recolour, (g, hand), stamp, what) {
                        hand_on(
                            slot,
                            shared,
                            &mailbox,
                            maker.is_some(),
                            &mut maker_here,
                            came,
                        );
                    }
                    continue;
                }
                slot.status.decode_path.store(1, Ordering::Relaxed);
                // (Its full-precision planes go with it, for the compositor: an HDR program's
                // pass, R.24 stage 2, and the mix in linear light.)
                let mut v = v;
                let original = original_of_video(&mut v, shared);
                let came = Came {
                    what: What::Picture(v.picture),
                    stamp: v.header.timestamp,
                    color: colours_kept(&v.rgb),
                    original,
                    fields,
                    recolour: from,
                };
                hand_on(
                    slot,
                    shared,
                    &mailbox,
                    maker.is_some(),
                    &mut maker_here,
                    came,
                );
            }
            Some(InputEvent::Audio(a)) => {
                // (A stream's three or more channels as two: everything below plays, or
                // records, the first two.)
                let how = slot.sound.downmix.lock_ok().clone();
                let two = how.and_then(|d| d.stereo(&a.channels));
                let channels: &[Vec<f32>] = two.as_ref().map_or(&a.channels[..], |t| &t[..]);
                slot.sound.meter.lock_ok().add(channels);
                if let Some(left) = channels.first() {
                    // (As it came: what holds its pictures back is in their age.)
                    let sides = [left, channels.get(1).unwrap_or(left)].map(Vec::as_slice);
                    let stamp = Some(a.header.timestamp);
                    let (account, rate) = (a.account.as_ref(), a.header.sample_rate);
                    // (When it came, not when this loop got to it: a slow picture before it
                    // is no lateness of the network's.)
                    let at = timed.clock.came(a.received);
                    source.over(a.trip);
                    if source.arrived(account, rate, stamp, sides, &at) {
                        *slot.sound.tap.lock_ok() = Some(source.tap());
                    }
                }
                // The time just past it (the source's).
                let n = a.channels.first().map_or(0, Vec::len) as i64;
                let end = a.header.timestamp + n * 10_000_000 / a.header.sample_rate.max(1) as i64;
                slot.sound.came_to.store(end, Ordering::Relaxed);
                slot.sound
                    .came_mono
                    .store(idn_open_protocol::ptp::mono_ns(), Ordering::Relaxed);
            }
            // A desk's own output says how late its processing has each channel: its first
            // two are heard.
            Some(InputEvent::Metadata { xml, .. }) if xml.contains("idn_late") => {
                if let Some(late) = parse_late(&xml) {
                    let us = |ms: f32| (ms * 1000.0).round() as u32;
                    let ms = late.channels.iter().take(2).copied().fold(0.0, f32::max);
                    let sound = &slot.sound;
                    sound.desk_late_us.store(us(ms), Ordering::Relaxed);
                    sound.desk_last_us.store(us(late.last), Ordering::Relaxed);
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
                if up {
                    source.connected();
                }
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
                    slot.sound.desk_last_us.store(0, Ordering::Relaxed);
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
    *slot.sound.tap.lock_ok() = None;
    refused.flush();
    let (m, cv) = &*mailbox;
    m.lock_ok().1 = true;
    cv.notify_one();
    if let Some(t) = maker {
        let _ = t.join();
    }
}

/// An input's SpeedHQ made into pictures on the compositor's GPU, or by the input's own
/// decoder where that measures better on this machine and while the GPU is away
/// ([`idn_shq_gpu::Decode`]).
#[cfg(feature = "gpu")]
#[derive(Default)]
struct ShqOnGpu {
    /// On the compositor's GPU as it was at the last picture, and that device's key.
    decode: Option<(Option<u64>, idn_shq_gpu::Decode)>,
}

#[cfg(feature = "gpu")]
impl ShqOnGpu {
    /// `v`, as it came or decoded by the input: made on the GPU (and the GPU it is on), if
    /// that is how. Told after each picture, the input gives coefficients or samples from
    /// then on.
    fn picture(
        &mut self,
        v: &idn_open_protocol::input::VideoIn,
        slot: &Slot,
        input: &Input,
        shared: &std::sync::Weak<Shared>,
    ) -> Option<(
        idn_open_protocol::gpu::GpuPicture,
        idn_open_protocol::gpu::GpuHandIn,
    )> {
        // (One with alpha is the compositor's.)
        let came = idn_shq_gpu::Came::of(v)?;
        let c = v.picture.coefficients.as_ref();
        if c.map_or(v.picture.planes.len(), |c| c.planes.len()) != 3 || !gpu_pictures() {
            return None;
        }
        // None while the compositor has none: the way in use stays as it is.
        let hand = shared.upgrade()?.comp.gpu_hand.lock_ok().clone()?;
        let key = idn_open_protocol::gpu::device_key(&hand.device);
        // The first picture, or the first after the compositor's GPU came back as another
        // device: from coefficients again, whatever the input was told on the one before.
        if self.decode.as_ref().is_none_or(|(k, _)| *k != key) {
            input.set_coefficients(true);
            self.decode = Some((key, idn_shq_gpu::Decode::adopt(&hand)));
        }
        let (_, decode) = self.decode.as_mut()?;
        let made = c.and_then(|c| decode.make(c));
        let told = decode.after(&came);
        for line in &told.lines {
            idn_open_protocol::log::log(&format!("switcher: input {}: {line}", slot.id));
        }
        if let Some(on) = told.coefficients {
            input.set_coefficients(on);
        }
        made.map(|g| (g, hand))
    }
}

/// A picture to the thread that makes it the input's (`thread`: there is one), the newest
/// kept; else made so here.
fn hand_on(
    slot: &Slot,
    shared: &std::sync::Weak<Shared>,
    mailbox: &Mailbox,
    thread: bool,
    here: &mut Maker,
    came: Came,
) {
    if thread {
        mailbox.0.lock_ok().0 = Some(came);
        mailbox.1.notify_one();
    } else {
        make_ready(slot, shared, here, came);
    }
}

/// A picture that came made the input's: its fields, its colours, then as every picture
/// ([`store`]).
fn make_ready(slot: &Slot, shared: &std::sync::Weak<Shared>, maker: &mut Maker, came: Came) {
    let stamp = came.stamp;
    if came.fields.is_some() {
        slot.status.deinterlaced.fetch_add(1, Ordering::Relaxed);
    }
    let f = maker.make(came, keep_420(shared));
    store(slot, Arc::new(f), Some(stamp));
}

/// An input's pictures in other colours made the program's on the compositor's GPU, or by
/// the picture thread on the CPU while that fails there: tried again after a while, as
/// every step on the GPU ([`idn_common::backoff::Retry`]).
#[cfg(feature = "gpu")]
#[derive(Default)]
struct RecolourOnGpu {
    gpu: Option<idn_open_protocol::gpu::GpuRecolor>,
    /// Since the first failure on this device.
    failed: Option<idn_common::backoff::Retry>,
    /// Rounds pictures of 16 bits in the program's colours to 8, and its device's key.
    narrow: Option<(Option<u64>, idn_open_protocol::gpu::PlaneNarrow)>,
}

#[cfg(feature = "gpu")]
impl RecolourOnGpu {
    /// `g`, of 16 bits a sample on `hand`'s GPU, rounded to 8 there as the CPU rounds them;
    /// `None`: it can't be (what needs its 8 bits rounds it, or reads it back).
    fn eight(
        &mut self,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        g: &idn_open_protocol::gpu::GpuPicture,
    ) -> Option<idn_open_protocol::gpu::GpuPicture> {
        use idn_open_protocol::gpu::{PlaneNarrow, device_key};
        let key = device_key(&hand.device);
        // (Another device than the last picture's.)
        self.narrow.take_if(|(k, _)| *k != key);
        let (_, narrow) = self
            .narrow
            .get_or_insert_with(|| (key, PlaneNarrow::new(&hand.device)));
        narrow.run(hand, g).ok()
    }

    /// `g`, on `hand`'s GPU in the colours `from`, made BT.709 there; `None`: this one is
    /// the CPU's.
    fn picture(
        &mut self,
        slot: &Slot,
        hand: &idn_open_protocol::gpu::GpuHandIn,
        g: &idn_open_protocol::gpu::GpuPicture,
        from: &idn_open_protocol::color::ColorConfig,
    ) -> Option<idn_open_protocol::gpu::GpuPicture> {
        use idn_open_protocol::gpu::GpuRecolor;
        use std::io::ErrorKind as K;
        // (Another device hasn't failed.)
        if self.gpu.as_ref().is_some_and(|r| !r.is_for(hand)) {
            *self = RecolourOnGpu::default();
        }
        let now = Instant::now();
        let mut again = false;
        if let Some(r) = self.failed.as_mut().filter(|r| r.off()) {
            if !r.due(now) {
                return None;
            }
            again = true;
        }
        let made = self
            .gpu
            .get_or_insert_with(|| GpuRecolor::new(hand))
            .to_bt709(g, from);
        let line = match made {
            Ok(made) => {
                if again {
                    idn_open_protocol::log::log(&format!(
                        "switcher: input {}: its colours made the program's on the GPU again",
                        slot.id
                    ));
                }
                return Some(made);
            }
            // That picture alone (its layout, its size), the GPU kept for the others.
            Err(e) if matches!(e.kind(), K::Unsupported | K::InvalidInput | K::FileTooLarge) => {
                return None;
            }
            Err(e) => {
                let r = self
                    .failed
                    .get_or_insert_with(idn_common::backoff::Retry::of_gpu);
                match r.failed(now) {
                    Some(w) => {
                        format!("the GPU tried again in {} s ({e})", w.as_secs_f64().round())
                    }
                    None => format!("from now on ({e})"),
                }
            }
        };
        idn_open_protocol::log::log(&format!(
            "switcher: input {}: its colours made the program's on the CPU, {line}",
            slot.id
        ));
        None
    }
}

/// A picture on the compositor's GPU: the input's at once, its colours made the program's
/// there when `from` says they are others, and its samples 8 bits. With more than that (16 bits,
/// or HDR) it is kept beside them as it came in its colours `rgb`, while the program's mix takes
/// that (`keep`). Handed back for the picture thread (which reads it back) when it has two
/// fields to be made one, or the GPU couldn't convert it.
#[cfg(feature = "gpu")]
#[allow(clippy::type_complexity)]
fn from_gpu(
    slot: &Slot,
    recolour: &mut RecolourOnGpu,
    (g, hand): (
        idn_open_protocol::gpu::GpuPicture,
        idn_open_protocol::gpu::GpuHandIn,
    ),
    stamp: i64,
    (rgb, keep, fields, from): (
        idn_open_protocol::color::ColorConfig,
        bool,
        Option<bool>,
        Option<idn_open_protocol::color::ColorConfig>,
    ),
) -> Option<Came> {
    use idn_open_protocol::picture::Depth;
    let sixteen = g.desc.depth == Depth::Sixteen;
    let more = sixteen || rgb.transfer != Transfer::Sdr;
    let original = (keep && more && fields.is_none())
        .then(|| {
            let frame = Frame::on_gpu(g.clone(), hand.clone(), slot.pics.reads.clone());
            frame.gpu.clone()
        })
        .flatten()
        .map(|g| {
            Arc::new(Original {
                color: rgb,
                samples: Samples::OnGpu(g),
            })
        });
    let mut left = from;
    let mut color = colours_kept(&rgb);
    let mut g = g;
    match (&from, fields) {
        (Some(from), None) => {
            if let Some(made) = recolour.picture(slot, &hand, &g, from) {
                (g, left) = (made, None);
                color = Default::default();
            }
        }
        (None, None) if sixteen => {
            if let Some(made) = recolour.eight(&hand, &g) {
                g = made;
            }
        }
        _ => {}
    }
    let mut f = Frame::on_gpu(g, hand, slot.pics.reads.clone());
    if fields.is_none() && left.is_none() {
        (f.color, f.original) = (color, original);
        store(slot, Arc::new(f), Some(stamp));
        return None;
    }
    Some(Came {
        what: What::Frame(f),
        stamp,
        color,
        original,
        fields,
        recolour: left,
    })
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

/// The colours of a picture's 8-bit samples that came in the colours `rgb` and aren't
/// converted: an HDR source's own (taken up as they are by an HDR program in its transfer);
/// else the program's, as they are taken to be.
fn colours_kept(
    rgb: &idn_open_protocol::color::ColorConfig,
) -> idn_open_protocol::color::ColorConfig {
    match rgb.transfer {
        Transfer::Sdr => Default::default(),
        _ => *rgb,
    }
}

/// A picture's 16-bit planes (4:2:2), where the input decoded it precisely and the program
/// takes them: any above 8 bits or HDR, mixed in linear light; else an HDR program those of a
/// source in its own transfer. `None` otherwise (its 8-bit planes are taken).
fn original_of_video(
    v: &mut idn_open_protocol::input::VideoIn,
    shared: &std::sync::Weak<Shared>,
) -> Option<Arc<Original>> {
    let sh = shared.upgrade()?;
    let transfer = v.rgb.transfer;
    let taken = match mixing_choice::mixes_light(&sh) {
        true => v.color.bits > 8 || transfer != Transfer::Sdr,
        false => transfer != Transfer::Sdr && transfer == sh.cfg.hdr,
    };
    if !taken {
        return None;
    }
    let (w, h) = (v.picture.width, v.picture.height);
    let cw = w.div_ceil(2);
    let p = v.picture.precise.take()?;
    if p.len() < 3 || p[0].data.len() != w * h {
        return None;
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
    Some(Arc::new(Original {
        color: v.rgb,
        samples: Samples::Here([y, rows(cb)?, rows(cr)?]),
    }))
}

/// A new picture for an input: shown through its filters (made on the thread that brings
/// it: an input's own, in parallel with the others), at once or after its hold. With a
/// timestamp, it is kept with the picture.
pub(super) fn store(slot: &Slot, mut f: Arc<Frame>, ts: Option<i64>) {
    let now = Instant::now();
    let hold = hold_of(slot);
    // To be held a while: its memory no more than it uses (a lab check).
    let keeping = !hold.is_zero() || slot.pics.store.lock_ok().is_asked();
    if keeping && let Some(m) = Arc::get_mut(&mut f) {
        m.fit_memory();
    }
    let raw = f.clone();
    let chain = slot.pics.filters.lock_ok().clone();
    let f = match chain {
        Some(c) if !c.is_empty() => {
            // (One that moves: as it is in the frame that shows this picture.)
            let sync = Duration::from_micros(slot.pics.sync_us.load(Ordering::Relaxed).into());
            let at = slot.pics.store.lock_ok().frame_from(now + hold + sync);
            let mut g = filtered(slot, &c, &f, at);
            if keeping {
                g.fit_memory();
            }
            Arc::new(g)
        }
        _ => f,
    };
    comes(slot, (f, raw), ts, now, Instant::now());
}

/// A picture of an input made here ahead of the frame it is for (a scene's, a virtual shot's;
/// `frame`: when that is due, and the time to the next), of the pictures with the times
/// `inside`: shown in that frame, through the input's filters as they are then. Given back: the
/// picture as those made it.
pub(super) fn store_for(
    slot: &Slot,
    mut f: Arc<Frame>,
    frame: (Instant, Duration),
    inside: Option<Arc<Inside>>,
) -> Arc<Frame> {
    let hold = hold_of(slot);
    let keeping = !hold.is_zero() || slot.pics.store.lock_ok().is_asked();
    if keeping && let Some(m) = Arc::get_mut(&mut f) {
        m.fit_memory();
    }
    let raw = f.clone();
    let chain = slot.pics.filters.lock_ok().clone();
    let f = match chain {
        Some(c) if !c.is_empty() => Arc::new(filtered(slot, &c, &f, frame.0 + hold)),
        _ => f,
    };
    let new = New {
        inside,
        ..New::for_frame(Some(f.clone()), Some(raw), frame)
    };
    let mut gone = Gone::new();
    put(slot, new, Instant::now(), &mut gone);
    let mut kept = slot.pics.store.lock_ok();
    kept.let_go(slot.pics.limits.delay(), &mut gone);
    drop(kept);
    #[cfg(feature = "gpu")]
    room_for_more(slot);
    f
}

/// An input's filters were set anew: they run on the picture shown at once (a still has no
/// next one), then, on a thread of its own, on those that wait, the soonest due first, each in
/// its place. (The picture shown was stored again, as one that came just now: behind newer
/// ones that waited, or after the input's delay, it was shown once more, and a newer one was
/// left out.)
pub(super) fn refilter(slot: &Arc<Slot>) {
    let chain = slot.pics.filters.lock_ok().clone();
    let mut gone = Gone::new();
    let those = {
        let mut kept = slot.pics.store.lock_ok();
        kept.those_to_filter(Instant::now(), hold_of(slot), &mut gone)
    };
    let mut those = those.into_iter();
    let Some(first) = those.next() else { return };
    if !refilter_one(slot, &chain, first) || those.as_slice().is_empty() {
        return;
    }
    let slot = slot.clone();
    let run = move || {
        for one in those {
            if !refilter_one(&slot, &chain, one) {
                return;
            }
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("idn-switcher-refilter".into())
        .spawn(run)
    {
        idn_open_protocol::log::log(&format!("switcher: no thread for filters set anew ({e})"));
    }
}

/// One of the pictures of [`refilter`] (its number, as it came, when it is shown) through
/// `chain`. False: the filters were set to others meanwhile.
fn refilter_one(
    slot: &Slot,
    chain: &Option<Arc<crate::filter::Chain>>,
    (seq, raw, at): (u64, Arc<Frame>, Instant),
) -> bool {
    let made = match chain {
        Some(c) if !c.is_empty() => Arc::new(filtered(slot, c, &raw, at)),
        _ => raw,
    };
    let mut gone = Gone::new();
    let mut kept = slot.pics.store.lock_ok();
    // (Asked with the store locked, as for a picture made ahead.)
    let still = match (&*slot.pics.filters.lock_ok(), chain) {
        (Some(set), Some(chain)) => Arc::ptr_eq(set, chain),
        (None, None) => true,
        _ => false,
    };
    if still {
        kept.refilter(seq, made, Instant::now(), &mut gone);
    }
    still
}

/// A picture that came at `came` (`shown`: as its filters, done at `there`, made it; `raw`: as
/// it came; its timestamp) given the moment it is due, and kept until then.
pub(super) fn comes(
    slot: &Slot,
    (shown, raw): (Arc<Frame>, Arc<Frame>),
    ts: Option<i64>,
    came: Instant,
    there: Instant,
) {
    let placed = ts.and_then(|ts| placed(slot, ts, came));
    let new = New {
        there,
        not_before: placed.map(|(at, _)| at),
        ts,
        wait_us: placed.map_or(0, |(_, us)| us),
        ..New::plain(Some(shown), Some(raw), came)
    };
    let mut gone = Gone::new();
    put(slot, new, came, &mut gone);
    let mut kept = slot.pics.store.lock_ok();
    kept.let_go(slot.pics.limits.delay(), &mut gone);
    drop(kept);
    #[cfg(feature = "gpu")]
    room_for_more(slot);
}

/// The moment a received picture stamped `ts` that came at `came` is due (its hold counted
/// in), and how long that is beyond its hold, µs: its frame synchroniser's, else that of the
/// rule for other rates. `None`: neither places it.
pub(super) fn placed(slot: &Slot, ts: i64, came: Instant) -> Option<(Instant, u32)> {
    let hold = picture_hold_ms(slot);
    if slot.pics.sync.lock_ok().on {
        sync_hold(slot, ts, came, hold)
    } else {
        rate_hold(slot, ts, came, hold).map(|at| (at, 0))
    }
}

/// `new` into an input's store `now`; a hold it cuts short is said.
pub(super) fn put(slot: &Slot, new: New, now: Instant, gone: &mut Gone) {
    slot.status.arrived.fetch_add(1, Ordering::Relaxed);
    let (hold, most) = (hold_of(slot), slot.pics.limits.held());
    let cut = slot.pics.store.lock_ok().put(new, now, hold, most, gone);
    if let Some(by) = cut {
        cut_short(slot, now, by);
    }
}

/// What cuts an input's hold short: the most pictures held (`HELD_MOST`), or the most
/// memory ([`SwitcherConfig::held_mb`]); a delay input's delay, the memory set for that
/// ([`SwitcherConfig::delay_mb`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CutBy {
    Pictures,
    Memory,
    DelayMemory,
}

impl CutBy {
    /// As the state says it.
    pub(super) fn name(self) -> &'static str {
        match self {
            CutBy::Pictures => "pictures",
            CutBy::Memory => "memory",
            CutBy::DelayMemory => "delay_memory",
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
pub(super) fn cut_short(slot: &Slot, now: Instant, by: CutBy) {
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
        CutBy::Memory => format!("{} MiB, `held_mb`", slot.pics.limits.held() >> 20),
        CutBy::DelayMemory => format!("{} MiB, `delay_mb`", slot.pics.limits.delay() >> 20),
    };
    idn_open_protocol::log::log(&format!(
        "switcher: input {}: its picture delay is cut short, {} ms of {} ms: its held \
         pictures reach the most an input may hold ({most})",
        slot.id,
        reached_ms(slot),
        asked_ms(slot),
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
        asked_ms(slot),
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

/// The memory an input's delays as they are set need, bytes: its picture delay's, for every
/// picture that comes, and its longest delay input's, for those the frames (`fps` a second)
/// show. None while no picture comes.
pub(super) fn delays_need(slot: &Slot, fps: f64) -> usize {
    let longest = slot.pics.store.lock_ok().longest_ask();
    let hold = hold_of(slot);
    if (longest, hold) == Default::default() {
        return 0;
    }
    let Some(newest) = newest_now(slot) else {
        return 0;
    };
    let comes = f64::from(slot.status.fps.load(Ordering::Relaxed)) / 100.0;
    let shown = newest.pic.bytes_here();
    let same = Arc::ptr_eq(&newest.pic, &newest.raw);
    let both = shown + if same { 0 } else { newest.raw.bytes_here() };
    need_of((shown, both), comes, fps, (hold, longest))
}

/// [`delays_need`] of a source of `comes` pictures a second, each of them `shown` bytes as it is
/// shown and `both` with the picture as it came.
fn need_of(
    (shown, both): (usize, usize),
    comes: f64,
    fps: f64,
    (hold, longest): (Duration, Duration),
) -> usize {
    let held = hold.as_secs_f64() * comes * both as f64;
    let late = longest.as_secs_f64() * comes.min(fps) * shown as f64;
    (held + late) as usize
}

/// What of the `need` bytes of an input's delays this machine hasn't got free, bytes: `free`
/// now, `held` of it here already.
pub(super) fn need_short(need: usize, held: usize, free: Option<u64>) -> Option<usize> {
    let more = need.saturating_sub(held) as u64;
    let short = more.saturating_sub(free?);
    (short > 0).then_some(short as usize)
}

/// The most a picture delay may be, and the least and most a sound delay, ms (§S.28).
pub(super) const PICTURE_DELAY_MOST: u32 = 2000;
pub(super) const SOUND_DELAY_LEAST: i32 = -500;
pub(super) const SOUND_DELAY_MOST: i32 = 2000;

/// How long an input's pictures are held back, ms.
pub(super) fn picture_hold_ms(slot: &Slot) -> u32 {
    slot.pics.hold_ms.load(Ordering::Relaxed)
}

/// The same as a time.
pub(super) fn hold_of(slot: &Slot) -> Duration {
    Duration::from_millis(picture_hold_ms(slot).into())
}

/// How much later than its source an input's pictures are asked to be, ms: its hold, and a
/// delay input's delay with it.
pub(super) fn asked_ms(slot: &Slot) -> u32 {
    let by = match slot.source() {
        Source::Delay { by_ms, .. } => *by_ms,
        _ => 0,
    };
    by + picture_hold_ms(slot)
}

/// How much of that the picture shown last had.
pub(super) fn reached_ms(slot: &Slot) -> u32 {
    let held = slot.pics.store.lock_ok().reached().as_millis() as u32;
    held + slot.pics.behind_ms.load(Ordering::Relaxed)
}

/// An input's picture delay and sound delay as asked (§S.28), ms.
pub(super) fn delays_of(slot: &Slot) -> (u32, i32) {
    (
        slot.pics.delay_ms.load(Ordering::Relaxed),
        slot.sound.sound_delay_ms.load(Ordering::Relaxed),
    )
}

/// An input's own sound against its delays (its picture delay, and its sound delay above
/// zero): held back by them less what its source, a desk, says it is late (its last stage
/// too, where the sound is placed by when it arrives).
pub(super) fn input_lined_up(slot: &Slot) -> LinedUp {
    let sound = &slot.sound;
    let mut late_us = sound.desk_late_us.load(Ordering::Relaxed);
    let last_us = sound.desk_last_us.load(Ordering::Relaxed);
    if last_us > 0 && sound.tap.lock_ok().as_ref().is_some_and(|t| t.by_arrival()) {
        late_us += last_us;
    }
    LinedUp::of(
        sound.audio_offset_ms.load(Ordering::Relaxed),
        late_us as f32 / 1000.0,
    )
}

/// The pictures an input keeps now beside the one shown (held back, or for the delay inputs
/// of it), and their memory in bytes (here and on the GPU).
pub(super) fn held_now(slot: &Slot) -> (usize, usize) {
    slot.pics.store.lock_ok().held()
}

/// The program size version of an input's picture for a frame (kept with the input until it
/// is asked for another): 4:2:2 (a 4:2:0 picture kept so for the CPU compositor, §S.2a, is
/// written up for those that take this).
pub(super) fn fitted(p: &Picked, w: usize, h: usize) -> Option<Arc<Frame>> {
    fitted_as(p, w, h, crate::frame::Sampling::S422)
}

/// As [`fitted`], its chroma laid out as `s`: 4:2:0 for the CPU compositor working in
/// 4:2:0 (§S.2a), cached apart from the 4:2:2 one. A picture already so (a 4:2:0 picture
/// kept so, a scene drawn so) is taken as it is.
pub(super) fn fitted_as(
    p: &Picked,
    w: usize,
    h: usize,
    s: crate::frame::Sampling,
) -> Option<Arc<Frame>> {
    let raw = p.pic.clone()?;
    let mut cache = match s {
        crate::frame::Sampling::S422 => p.slot.pics.fitted.lock_ok(),
        crate::frame::Sampling::S420 => p.slot.pics.fitted_420.lock_ok(),
    };
    if let Some((n, f)) = cache.as_ref()
        && *n == p.seq
    {
        return Some(f.clone());
    }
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
    *cache = Some((p.seq, f.clone()));
    Some(f)
}

/// A virtual shot's worker (§S.21): the part of the camera's picture the shot looks at, made
/// ahead of the frame it is for (cut and scaled again when the picture or the view changes);
/// none while the camera has none. Where the GPU cuts it for a frame it takes the camera's
/// picture of that frame, not this.
pub(super) fn follow_worker(slot: &Arc<Slot>, shared: &std::sync::Weak<Shared>) {
    let Source::Virtual { input, .. } = slot.source() else {
        return;
    };
    let src_id = *input;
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
    // The camera has no picture, and the shot none any more.
    let mut dark = false;
    while !slot.link.stop.load(Ordering::Relaxed) {
        let Some(sh) = shared.upgrade() else {
            return;
        };
        // Made before each of the compositor's frames, for that frame's time, by as long
        // as making takes (at least half a period): on a clock of its own the worker
        // drifted against the frames, which then took a picture twice and skipped the
        // next (a move stood still a frame, then jumped twice as far).
        let clock = *sh.clock.frame_clock.lock_ok();
        let lead = lead_for(making, period);
        let (due, wake, frame) = next_frame(clock, period, lead, Instant::now());
        drop(sh);
        std::thread::sleep(wake.saturating_duration_since(Instant::now()));
        let Some(sh) = shared.upgrade() else {
            return;
        };
        let src = sh.inputs.lock_ok().get(&src_id).cloned();
        // The camera's picture of that frame, as far as it is there yet.
        let its = src.as_ref().and_then(|src| {
            let hold = hold_of(src);
            src.pics.store.lock_ok().at(due, hold)
        });
        if its.as_ref().is_some_and(|d| d.frame.is_some()) {
            dark = false;
        } else if !std::mem::replace(&mut dark, true) {
            let mut gone = Gone::new();
            let mut kept = slot.pics.store.lock_ok();
            kept.clear(Instant::now(), &mut gone);
            drop(kept);
            last_seq = u64::MAX;
        }
        match src {
            Some(src) => {
                let seq = its.as_ref().map_or(0, |d| d.seq);
                let run = sh.cams.views.lock_ok().get(&slot.id).copied();
                let inside =
                    (its.as_ref()).and_then(|d| made_of(src_id, d.time, d.inside.as_ref()));
                let latest = its.and_then(|d| d.frame);
                let view = run
                    .zip(latest.as_ref())
                    .map(|(r, f)| r.now_on(f.width, f.height, w, h, due));
                let key = view.map(|v| (v.x, v.y, v.zoom));
                // On a bus the GPU crops the camera itself (gpu_scene); a picture here is
                // needed whole only where the CPU takes it, else small and a frame in four
                // for the multiview's tile, or once a second with no multiview shown (the
                // API's thumbnail: rebuilding the 4K camera's pixels a frame in four was a
                // sixth of a core for nothing).
                let cut_there = sh.comp.views_on_gpu.load(Ordering::Relaxed)
                    && !sh.comp.too_large.load(Ordering::Relaxed);
                let small = view.is_some()
                    && small_will_do(cut_there, latest.as_deref())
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
                    store_for(slot, out, (due, period), inside);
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

/// Whether a bus can do without a virtual shot's own picture: the GPU cuts shots out of their
/// cameras' pictures (`cut_there`), and takes this one's. (One too large for it is cut out here,
/// whole and for every frame: the small one, made now and then, was shown in its place.)
fn small_will_do(cut_there: bool, camera: Option<&Frame>) -> bool {
    #[cfg(feature = "gpu")]
    let taken = camera.is_none_or(crate::gpu::Gpu::fits);
    #[cfg(not(feature = "gpu"))]
    let taken = camera.is_none();
    cut_there && taken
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

    /// An input is connected anew for its encryption while it is off the program or has no
    /// connection, and not before that is known.
    #[test]
    fn a_connection_is_made_again_unseen() {
        let told = |program| Some((program, true, None));
        assert!(!unseen(true, told(true)));
        assert!(!unseen(true, None));
        assert!(unseen(true, told(false)));
        assert!(unseen(false, told(true)));
    }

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

    /// A virtual shot of a camera whose pictures are too large for the GPU is made whole here, as
    /// it is where the GPU cuts none out.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_shot_of_too_large_a_picture_is_made_whole() {
        // (Sizes only: no samples.)
        let of = |w, h| {
            let mut f = Frame::empty();
            f.clear_planes(w, h, crate::frame::Sampling::S420);
            f
        };
        let (hd, huge) = (of(1920, 1080), of(16_384, 8_640));
        assert!(crate::gpu::Gpu::fits(&hd) && !crate::gpu::Gpu::fits(&huge));
        assert!(small_will_do(true, Some(&hd)) && small_will_do(true, None));
        assert!(!small_will_do(true, Some(&huge)) && !small_will_do(false, Some(&hd)));
    }

    /// What delays need: a picture delay every picture that comes, as it came and as shown; a
    /// delay input only those the frames show; and what of it a machine is short of.
    #[test]
    fn a_delay_says_the_memory_it_needs() {
        let s = Duration::from_secs;
        let of = |comes, hold, longest| need_of((100, 250), comes, 60.0, (s(hold), s(longest)));
        assert_eq!(of(60.0, 0, 30), 180_000);
        assert_eq!(of(120.0, 0, 30), 180_000, "those the frames show");
        assert_eq!(of(25.0, 2, 0), 12_500);
        assert_eq!(of(50.0, 2, 4), 45_000);
        assert_eq!(of(0.0, 2, 4), 0);
        assert_eq!(need_short(1000, 200, Some(700)), Some(100));
        assert_eq!(need_short(1000, 200, Some(800)), None);
        assert_eq!(need_short(1000, 2000, Some(0)), None);
        assert_eq!(need_short(1000, 200, None), None, "not known");
    }

    /// A picture on the GPU: one of 8 bits in the program's colours stays the one that came; one
    /// of 16 is rounded there as the CPU rounds it, with its 16 beside it while the program's mix
    /// takes them, and not otherwise.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_picture_on_the_gpu_keeps_its_bits_beside_eight() {
        use idn_open_protocol::gpu::{GpuPicture, slot_layout};
        use idn_open_protocol::picture::{Depth, PictureDesc};
        use idn_open_protocol::shq::Plane16;
        let _one = crate::GPU_TESTS.lock_ok();
        let (w, h) = (64usize, 36usize);
        let hand = match crate::gpu::Gpu::new(w, h) {
            Ok(g) => g.hand_in(),
            Err(e) => return idn_common::testing::skip("gpu", e),
        };
        let sw = Switcher::start(SwitcherConfig {
            name: "GpuDepth".into(),
            width: w,
            height: h,
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        })
        .unwrap();
        let id = sw.add_input("Cam", Source::Colour(Ycc::BLACK)).unwrap();
        let slot = sw.slot(id).unwrap();
        // All its samples `v`.
        let picture = |desc: PictureDesc, v: u16| {
            let (planes, bytes) = slot_layout(&desc.plane_sizes(), desc.depth);
            let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("test"),
                size: bytes,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let data = v.to_le_bytes().repeat(bytes as usize / 2);
            hand.queue.write_buffer(&buffer, 0, &data);
            GpuPicture::new(Arc::new(buffer), planes, desc)
        };
        let rgb = idn_open_protocol::color::ColorConfig::default();
        let mut recolour = RecolourOnGpu::default();
        let mut taken = |g: &GpuPicture, keep| {
            let what = (rgb, keep, None, None);
            let left = from_gpu(&slot, &mut recolour, (g.clone(), hand.clone()), 0, what);
            assert!(left.is_none(), "nothing for the picture thread");
            newest_now(&slot).expect("shown").pic
        };
        let of = |f: &Frame| f.gpu.as_ref().expect("on the GPU").picture.clone();
        let eight = picture(PictureDesc::eight(Fourcc::Shq2, w as u32, h as u32), 0x5A5A);
        for keep in [false, true] {
            let f = taken(&eight, keep);
            assert!(Arc::ptr_eq(&of(&f).buffer, &eight.buffer) && f.original.is_none());
        }
        let v = 402 << 6;
        let sixteen = picture(
            PictureDesc::sixteen(Fourcc::Shq0, w as u32, h as u32, 10),
            v,
        );
        let rounded = Plane16 {
            width: 1,
            height: 1,
            data: vec![v],
        }
        .to_8bit()
        .data[0];
        for keep in [false, true] {
            let f = taken(&sixteen, keep);
            assert_eq!(of(&f).desc.depth, Depth::Eight);
            assert!(f.pixels().y().iter().all(|s| *s == rounded));
            assert_eq!(f.original.is_some(), keep);
            if let Some(Samples::OnGpu(g)) = f.original.as_ref().map(|o| &o.samples) {
                assert!(Arc::ptr_eq(&g.picture.buffer, &sixteen.buffer));
            }
            // Read into this memory for a long delay, it has all it had.
            assert!(f.bytes_on_gpu() > w * h);
            let down = idn_open_protocol::gpu::ReadBuffers::looking();
            let here = f.brought_down(&down).expect("read");
            assert!(here.bytes_on_gpu() == 0 && here.y().iter().all(|s| *s == rounded));
            // And as the compositor's GPU is given up while it can be read still.
            let kept = super::super::gpu_again::here(&f, false).expect("read");
            assert!(kept.bytes_on_gpu() == 0 && kept.original.is_some() == keep);
            match here.original.as_ref().map(|o| &o.samples) {
                Some(Samples::Here(planes)) => {
                    assert!(keep && planes.iter().flatten().all(|s| *s == v));
                    assert_eq!(
                        planes.each_ref().map(Vec::len),
                        [w * h, w * h / 2, w * h / 2]
                    );
                }
                _ => assert!(!keep),
            }
        }
        // One of 16 bits itself: the same, read once.
        let f = Frame::on_gpu(sixteen, hand.clone(), slot.pics.reads.clone());
        let down = idn_open_protocol::gpu::ReadBuffers::looking();
        let here = f.brought_down(&down).expect("read");
        let planes = |f: &Frame| [f.y().to_vec(), f.cb().to_vec(), f.cr().to_vec()];
        assert!(here.bytes_on_gpu() == 0 && planes(&here) == planes(&f.pixels()));
        let deep = f.original_here().expect("read").expect("16 bits");
        assert!(here.original.as_ref() == Some(&deep));
    }
}
