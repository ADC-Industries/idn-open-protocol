//! A display with no desktop on Linux (§D.2): the connectors (HDMI-A-1, DP-2, …) through
//! DRM/KMS, and wgpu drawing straight to one, at its preferred mode.

use crate::genlock::{Aim, instant_at, mono_of};
use crate::proto::{ScreenInfo, ScreenMode};
use crate::receive;
use crate::{App, Wake};
use drm::Device as _;
use drm::control::{Device as ControlDevice, connector, crtc, plane};
use idn_open_protocol::ptp::mono_ns;
use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd as _, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

mod vrr;

struct Card(std::fs::File);

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl drm::Device for Card {}
impl ControlDevice for Card {}

/// The paths of the machine's graphics cards (`/dev/dri/card*`).
fn card_paths() -> Vec<std::path::PathBuf> {
    let mut paths: Vec<_> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("card"))
        })
        .collect();
    paths.sort();
    paths
}

fn open_card(path: &std::path::Path) -> Option<Card> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .ok()
        .map(Card)
}

/// The machine's graphics cards, opened.
fn cards_of_machine() -> Vec<(String, Card)> {
    card_paths()
        .into_iter()
        .filter_map(|p| Some((p.display().to_string(), open_card(&p)?)))
        .collect()
}

/// A connector's name as the kernel gives it: `HDMI-A-1`.
fn name(info: &connector::Info) -> String {
    format!("{}-{}", info.interface().as_str(), info.interface_id())
}

/// Every connector of every card, with whether a display is on it and its modes.
pub fn connectors() -> Result<Vec<serde_json::Value>, String> {
    let mut out = Vec::new();
    for (path, card) in cards_of_machine() {
        let Ok(res) = card.resource_handles() else {
            continue;
        };
        for &c in res.connectors() {
            let Ok(info) = card.get_connector(c, false) else {
                continue;
            };
            let modes: Vec<String> = info
                .modes()
                .iter()
                .map(|m| format!("{}x{}@{}", m.size().0, m.size().1, m.vrefresh()))
                .collect();
            out.push(serde_json::json!({
                "card": path,
                "connector": name(&info),
                "connected": info.state() == connector::State::Connected,
                "modes": modes,
            }));
        }
    }
    Ok(out)
}

/// How soon a failed draw is tried again when no new picture comes.
const DRAW_AGAIN: Duration = Duration::from_millis(100);
/// How long a display plugged in again is seen connected before its screen is set up again (a
/// loose plug comes and goes).
const PLUGGED_STEADY: Duration = Duration::from_secs(1);

/// Shows the source on `connector` until the process is stopped, or no draw has worked
/// for [`crate::render::DRAW_GIVE_UP`].
pub fn run(cfg: receive::Config, connector: &str) -> Result<(), String> {
    // The card that has it, connected, and its preferred mode (the first listed).
    let (card, info) = cards_of_machine()
        .into_iter()
        .find_map(|(_, card)| {
            let res = card.resource_handles().ok()?;
            let info = res
                .connectors()
                .iter()
                .filter_map(|&c| card.get_connector(c, false).ok())
                .find(|i| name(i) == connector)?;
            Some((card, info))
        })
        .ok_or_else(|| format!("no connector {connector} (see --list-screens)"))?;
    if info.state() != connector::State::Connected {
        return Err(format!("nothing is connected to {connector}"));
    }
    let mode = *info
        .modes()
        .first()
        .ok_or(format!("{connector} offers no mode"))?;
    let (w, h) = (mode.size().0 as u32, mode.size().1 as u32);
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(desc);
    // SAFETY: the card's file descriptor, the connector and its mode are valid, and the
    // card stays open (it lives to the end of this function) for as long as the surface.
    let surface = unsafe {
        instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::Drm {
            fd: card.0.as_raw_fd(),
            plane: 0,
            connector_id: u32::from(info.handle()),
            width: w,
            height: h,
            refresh_rate: millihertz(&mode),
        })
    }
    .map_err(|e| format!("{connector}: {e}"))?;
    let mut r = crate::render::Renderer::new(&instance, surface, w, h)?;
    idn_common::err_line!(
        "idn-display: {connector} at {w}x{h}@{} on {}",
        mode.vrefresh(),
        r.adapter
    );
    let latest = Arc::new(receive::Latest::default());
    let stop = Arc::new(AtomicBool::new(false));
    let _rx = receive::run(
        receive::Config {
            gpu: Some(r.hand_in()),
            gpu_software: r.software,
            gpu_errors: r.errors_in(),
            ..cfg
        },
        latest.clone(),
        Arc::default(),
        stop,
        || {},
    );
    let mut errors = crate::render::DrawErrors::default();
    // Something is to be drawn: at first the black screen, then each picture, and again
    // what couldn't be.
    let mut owed = true;
    loop {
        if owed {
            let drawn = r.draw();
            owed = drawn.is_err();
            if errors
                .drawn(&drawn, std::time::Instant::now())
                .is_some_and(|failing| failing >= crate::render::DRAW_GIVE_UP)
            {
                return drawn.map_err(|e| e.why);
            }
        }
        let wait = if owed {
            DRAW_AGAIN
        } else {
            Duration::from_millis(500)
        };
        if let Some(p) = latest.wait(wait) {
            r.upload(&p);
            owed = true;
        }
    }
}

/// A mode's refresh in millihertz, worked out as the Vulkan driver does (the pixel clock
/// over the frame's total size): the display mode is found by it exactly, and 59.94 Hz
/// is not `vrefresh`'s 60.
fn millihertz(m: &drm::control::Mode) -> u32 {
    let (ht, vt) = (m.hsync().2 as f64, m.vsync().2 as f64);
    if ht * vt <= 0.0 {
        return m.vrefresh() * 1000;
    }
    (m.clock() as f64 * 1_000_000.0 / (ht * vt)).round() as u32
}

/// The modes as the service lists them: largest and fastest first, each once (at most 64).
fn modes_of(info: &connector::Info) -> Vec<ScreenMode> {
    let mut l: Vec<(u32, u32, u32)> = info
        .modes()
        .iter()
        .map(|m| (m.size().0 as u32, m.size().1 as u32, millihertz(m)))
        .collect();
    l.sort_by(|a, b| b.cmp(a));
    l.dedup();
    l.truncate(64);
    l.into_iter()
        .map(|(w, h, r)| ScreenMode {
            width: w,
            height: h,
            refresh_hz: hz(r),
        })
        .collect()
}

fn hz(mhz: u32) -> f64 {
    (mhz as f64 / 10.0).round() / 100.0
}

/// The mode a screen starts in: the one asked for (that size, the nearest refresh), else
/// the display's preferred one, else its first.
fn pick_mode(info: &connector::Info, wanted: Option<&ScreenMode>) -> Option<drm::control::Mode> {
    let modes = info.modes();
    if let Some(w) = wanted
        && let Some(m) = modes
            .iter()
            .filter(|m| m.size().0 as u32 == w.width && m.size().1 as u32 == w.height)
            .min_by_key(|m| (millihertz(m) as i64 - (w.refresh_hz * 1000.0) as i64).abs())
    {
        return Some(*m);
    }
    modes
        .iter()
        .find(|m| {
            m.mode_type()
                .contains(drm::control::ModeTypeFlags::PREFERRED)
        })
        .or(modes.first())
        .copied()
}

/// The display service's hold on the graphics cards when there is no desktop (§D.8.9): it
/// is their DRM master, lists the connectors with a display on them as the screens, and
/// hands each screen's process a lease of its connector, a CRTC and that CRTC's primary
/// plane: the process drives that screen alone, and the lease ends with it.
pub struct Lessor {
    /// The cards held, by path.
    cards: BTreeMap<String, Card>,
    /// Cards opened and not held (another program's, or one with no connectors): not opened
    /// again while they are there.
    not_ours: BTreeSet<String>,
    /// Each screen's lease: its card, CRTC and plane, and the lease's id.
    leases: BTreeMap<String, (String, crtc::Handle, plane::Handle, drm::control::LeaseId)>,
    /// The connectors seen connected at the last listing (a new one is probed for its
    /// modes).
    seen: BTreeMap<String, bool>,
}

impl Lessor {
    /// The machine's cards, held as their master; an error when none can be (a desktop has
    /// them).
    pub fn open() -> Result<Lessor, String> {
        let mut l = Lessor {
            cards: BTreeMap::new(),
            not_ours: BTreeSet::new(),
            leases: BTreeMap::new(),
            seen: BTreeMap::new(),
        };
        l.take_cards()?;
        Ok(l)
    }

    /// The cards that are gone let go (a driver loaded again, a USB one pulled out: the one
    /// that comes back is another), and new ones held. An error when none is left.
    fn take_cards(&mut self) -> Result<(), String> {
        let gone: Vec<String> = self
            .cards
            .iter()
            .filter(|(_, c)| c.resource_handles().is_err())
            .map(|(p, _)| p.clone())
            .collect();
        for p in gone {
            idn_common::err_line!("idn-display: the graphics card {p} is gone");
            self.cards.remove(&p);
            self.leases.retain(|_, l| l.0 != p);
        }
        let there = card_paths();
        self.not_ours
            .retain(|n| there.iter().any(|p| p.as_path() == std::path::Path::new(n)));
        let mut held_elsewhere = false;
        for path in there {
            let name = path.display().to_string();
            if self.cards.contains_key(&name) || self.not_ours.contains(&name) {
                continue;
            }
            let Some(card) = open_card(&path) else {
                continue;
            };
            // Master already (the first to open it), or made so; else a desktop holds it.
            if card.acquire_master_lock().is_err() {
                held_elsewhere = true;
                self.not_ours.insert(name);
                continue;
            }
            if card.resource_handles().is_err() {
                self.not_ours.insert(name);
                continue;
            }
            let _ = card.set_client_capability(drm::ClientCapability::UniversalPlanes, true);
            self.cards.insert(name, card);
        }
        if !self.cards.is_empty() {
            Ok(())
        } else if held_elsewhere {
            Err("the screens are held by another program (a desktop)".into())
        } else {
            Err("no graphics card (/dev/dri/card*) to drive the screens".into())
        }
    }

    /// The connectors with a display on them, named as the kernel names them (`HDMI-A-1`),
    /// at the mode they start in. An error when no graphics card is left.
    pub fn list(&mut self) -> Result<Vec<ScreenInfo>, String> {
        self.take_cards()?;
        let mut out = Vec::new();
        let mut seen = BTreeMap::new();
        for card in self.cards.values() {
            let Ok(res) = card.resource_handles() else {
                continue;
            };
            for &c in res.connectors() {
                let Ok(mut info) = card.get_connector(c, false) else {
                    continue;
                };
                let n = name(&info);
                let on = info.state() == connector::State::Connected;
                // Just plugged in (or never probed): its modes read from the display.
                if on
                    && (self.seen.get(&n) != Some(&true) || info.modes().is_empty())
                    && let Ok(i) = card.get_connector(c, true)
                {
                    info = i;
                }
                seen.insert(n.clone(), on);
                if !on {
                    continue;
                }
                let Some(m) = pick_mode(&info, None) else {
                    continue;
                };
                out.push(ScreenInfo {
                    name: n,
                    width: m.size().0 as u32,
                    height: m.size().1 as u32,
                    refresh_hz: hz(millihertz(&m)),
                    x: 0,
                    y: 0,
                    modes: modes_of(&info),
                });
            }
        }
        self.seen = seen;
        Ok(out)
    }

    /// A lease of `connector` (a CRTC it can use that no other screen's lease has, and that
    /// CRTC's primary plane) for its screen's process; the lease it had before is ended.
    pub fn lease(&mut self, connector: &str) -> Result<OwnedFd, String> {
        // Leases whose processes ended are gone: their CRTCs free again.
        for (k, card) in &self.cards {
            let alive = card.list_lessees().unwrap_or_default();
            self.leases.retain(|_, l| l.0 != *k || alive.contains(&l.3));
        }
        if let Some((k, _, _, id)) = self.leases.remove(connector)
            && let Some(card) = self.cards.get(&k)
        {
            let _ = card.revoke_lease(id);
        }
        for (k, card) in &self.cards {
            let Ok(res) = card.resource_handles() else {
                continue;
            };
            let Some(info) = res
                .connectors()
                .iter()
                .filter_map(|&c| card.get_connector(c, false).ok())
                .find(|i| name(i) == connector)
            else {
                continue;
            };
            if info.state() != connector::State::Connected {
                return Err(format!("nothing is connected to {connector}"));
            }
            let taken: Vec<crtc::Handle> = self
                .leases
                .values()
                .filter(|l| l.0 == *k)
                .map(|l| l.1)
                .collect();
            // The CRTC it drives now first (no flicker), then any it can use.
            let current = info
                .current_encoder()
                .and_then(|e| card.get_encoder(e).ok())
                .and_then(|e| e.crtc());
            let mut crtcs: Vec<crtc::Handle> = current.into_iter().collect();
            for e in info.encoders() {
                if let Ok(e) = card.get_encoder(*e) {
                    crtcs.extend(res.filter_crtcs(e.possible_crtcs()));
                }
            }
            let Some(crtc) = crtcs.into_iter().find(|c| !taken.contains(c)) else {
                return Err(format!("{connector}: no display controller free for it"));
            };
            let plane = primary_plane(card, &res, crtc)
                .ok_or_else(|| format!("{connector}: no primary plane for its CRTC"))?;
            let (id, fd) = card
                .create_lease(
                    &[info.handle().into(), crtc.into(), plane.into()],
                    libc::O_CLOEXEC as u32,
                )
                .map_err(|e| format!("{connector}: a lease of it: {e}"))?;
            self.leases
                .insert(connector.to_owned(), (k.clone(), crtc, plane, id));
            return Ok(fd);
        }
        Err(format!("no connector {connector}"))
    }
}

/// The primary plane `crtc` can show (its "type" property 1).
fn primary_plane(
    card: &Card,
    res: &drm::control::ResourceHandles,
    crtc: crtc::Handle,
) -> Option<plane::Handle> {
    card.plane_handles().ok()?.into_iter().find(|&p| {
        let Ok(info) = card.get_plane(p) else {
            return false;
        };
        if !res.filter_crtcs(info.possible_crtcs()).contains(&crtc) {
            return false;
        }
        card.get_properties(p).is_ok_and(|props| {
            props.iter().any(|(h, v)| {
                *v == 1
                    && card
                        .get_property(*h)
                        .is_ok_and(|i| i.name().to_bytes() == b"type")
            })
        })
    })
}

/// A screen of the display service driven through KMS (`--commands --drm-fd N`): the
/// lease the service handed it, its connector at the mode the settings ask for (else the
/// display's preferred one), the same commands and status as a desktop's screen. A new mode
/// sets the screen up again (the feed received again on the new GPU device).
pub fn run_screen(app: &mut App, rx: Receiver<Wake>, fd: i32) -> Result<(), String> {
    // SAFETY: the service started this process with the lease open at `fd`, for it alone.
    let lease = unsafe { OwnedFd::from_raw_fd(fd) };
    let card = Card(std::fs::File::from(lease));
    let res = card
        .resource_handles()
        .map_err(|e| format!("the lease (--drm-fd {fd}): {e}"))?;
    let connector = res
        .connectors()
        .first()
        .copied()
        .ok_or("the lease holds no connector")?;
    // What the service says first (the settings, the mode among them), for a moment, so
    // the screen is set up once, in the mode asked for.
    let until = std::time::Instant::now() + Duration::from_millis(500);
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(Wake::Command(c)) => {
                let settings = matches!(*c, crate::proto::ToChild::Settings { .. });
                app.on_command(*c);
                if settings {
                    break;
                }
            }
            Ok(Wake::Node(n)) => app.node_there(*n),
            Ok(Wake::Quit) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => break,
        }
    }
    // A wall's pictures by time (§D.8.7): the CRTC's vertical blanks read while a synced
    // feed is shown (`IDN_DISPLAY_BY_TIME=0`: pictures shown as they come, as before).
    let reader_stop = Arc::new(AtomicBool::new(false));
    if idn_common::switches::on("IDN_DISPLAY_BY_TIME") {
        let clock = Arc::new(crate::timing::ScreenClock::new(Duration::from_millis(16)));
        match read_refreshes(&card, clock.clone(), app.proxy.clone(), reader_stop.clone()) {
            Ok(()) => app.paced = Some(clock),
            Err(e) => idn_common::err_line!(
                "idn-display: the screen's refreshes can't be read ({e}): a wall's pictures shown as they come"
            ),
        }
    }
    if app.paced.is_none() {
        app.genlock.unread();
    }
    let mut built = set_up(app, &card, connector)?;
    app.remode.set(false);
    let mut adaptive = adaptive_of(app, &card, connector);
    let mut unplugged = false;
    // Plugged in again since, and steadily so for long enough to be set up again.
    let mut back = None::<std::time::Instant>;
    let mut replugged = false;
    loop {
        // In step with the site clock: the refresh to draw for next, whatever comes.
        tend_genlock(app, &card, &mut adaptive);
        let aim = if unplugged || app.draw_errors.owed() {
            None
        } else {
            app.genlock.plan(mono_ns())
        };
        // Pictures by time while the refreshes aren't known yet: woken at the earliest
        // moment waiting (as before, each drawn at its moment).
        let due = if unplugged {
            None
        } else if let Some(a) = &aim {
            Some(instant_at(a.draw))
        } else {
            app.commands_due_at()
        };
        let owed = !unplugged && app.draw_errors.owed();
        let most = if owed {
            DRAW_AGAIN
        } else {
            Duration::from_secs(1)
        };
        let wait = due.map_or(most, |d| {
            d.saturating_duration_since(std::time::Instant::now())
                .min(most)
        });
        let (draw, refresh) = match rx.recv_timeout(wait) {
            Ok(Wake::Picture) => (true, false),
            // A refresh: the picture due by the next one, if there is a new one.
            Ok(Wake::Refresh(at)) => {
                app.genlock.refreshed(mono_of(at));
                (false, true)
            }
            Ok(Wake::Command(c)) => {
                app.on_command(*c);
                (false, false)
            }
            Ok(Wake::Node(n)) => {
                app.node_there(*n);
                (false, false)
            }
            Ok(Wake::Tick) => {
                app.commands_tick();
                // Unplugged: said once (the service stops this screen at its next listing).
                let on = card
                    .get_connector(connector, false)
                    .is_ok_and(|i| i.state() == connector::State::Connected);
                if !on {
                    if !unplugged {
                        idn_common::err_line!("idn-display: the display was unplugged");
                    }
                    (unplugged, back) = (true, None);
                } else if unplugged
                    && back.get_or_insert_with(std::time::Instant::now).elapsed() >= PLUGGED_STEADY
                {
                    // Back before the service's listing saw it gone: nothing would light it
                    // again (a new display knows nothing of the mode set before).
                    idn_common::err_line!("idn-display: the display is back: set up again");
                    (unplugged, back) = (false, None);
                    replugged = true;
                }
                (false, false)
            }
            Ok(Wake::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            // A picture's moment (refreshes not known yet), or a draw that failed tried again.
            Err(RecvTimeoutError::Timeout) => {
                if owed {
                    app.dirty.set(true);
                }
                (false, due.is_some())
            }
        };
        let remode = app.remode.take() && wanted(app) != built;
        if remode || std::mem::take(&mut replugged) {
            app.commands_end();
            app.renderer = None;
            adaptive_off(&card, &mut adaptive);
            built = set_up(app, &card, connector)?;
            app.remode.set(false);
            adaptive = adaptive_of(app, &card, connector);
            continue;
        }
        // (Every refresh is drawn for, with a new picture or without: the screen waits for it.)
        if let Some(a) = aim.filter(|_| !unplugged) {
            if mono_ns() >= a.draw {
                draw_for(app, &a)?;
            }
            continue;
        }
        // (After a picture's draw something else changed is drawn at the next wake, as
        // before.)
        let dirty = !draw && app.dirty.take();
        if (draw || refresh || dirty) && !unplugged {
            let p = app.commands_picture();
            // By time, a wake with no new picture due draws nothing: the picture shown
            // stays (a draw would only queue the same picture ahead of the next one).
            // Anything else draws as before.
            let by_time = app.commands_by_time();
            if (p.is_some() || dirty || (draw && !by_time))
                && let Some(r) = &mut app.renderer
            {
                if let Some(p) = p {
                    r.upload(&p);
                }
                let drawn = r.draw();
                app.draw_errors.drawn(&drawn, std::time::Instant::now());
                // Nothing drawn for long: the service starts a new process (black, and said
                // to be playing, for good otherwise).
                if let Err(e) = drawn
                    && app.draw_errors.give_up()
                {
                    app.commands_end();
                    return Err(e.why);
                }
                app.commands_presented();
            }
        }
        // The refreshes read only while a feed by time is shown.
        if let Some(c) = &app.paced {
            c.wanted.store(app.commands_by_time(), Ordering::Relaxed);
        }
    }
    reader_stop.store(true, Ordering::Relaxed);
    adaptive_off(&card, &mut adaptive);
    app.commands_end();
    Ok(())
}

/// The variable refresh of the screen just set up, if it has it and its refreshes are read.
fn adaptive_of(app: &mut App, card: &Card, connector: connector::Handle) -> Option<vrr::Adaptive> {
    app.paced.as_ref()?;
    let adaptive = vrr::Adaptive::of(card, connector);
    app.genlock.can_adapt(adaptive.is_some());
    // (On already where the program before this one couldn't switch it off.)
    app.genlock
        .switched(adaptive.as_ref().is_some_and(|a| a.is_on()));
    adaptive
}

/// Variable refresh switched off, where it is on: the screen as whoever comes next expects it.
fn adaptive_off(card: &Card, adaptive: &mut Option<vrr::Adaptive>) {
    if let Some(a) = adaptive.as_mut().filter(|a| a.is_on())
        && let Err(e) = a.switch(card, false)
    {
        idn_common::err_line!("idn-display: variable refresh can't be switched off ({e})");
    }
}

/// The screen's lock to the site clock: told how things stand, and variable refresh switched
/// on or off as it wants it.
fn tend_genlock(app: &mut App, card: &Card, adaptive: &mut Option<vrr::Adaptive>) {
    let set = app.commands_genlock();
    let (shown, rate) = app.commands_rate();
    // (Only the site's own clock: this machine's, in its place, is no other screen's.)
    let heard = idn_open_protocol::node::clock::site_usable_mapping();
    let want = app.genlock.look(&set, heard, shown, rate, mono_ns());
    if let Some(a) = adaptive
        && a.is_on() != want
    {
        match a.switch(card, want) {
            Ok(()) => app.genlock.switched(want),
            Err(e) => {
                idn_common::err_line!(
                    "idn-display: the screen isn't put in step with the site clock ({e})"
                );
                app.genlock.refuse(e.to_string());
                *adaptive = None;
            }
        }
    }
    if let (Some(c), Some(p)) = (&app.paced, app.genlock.period()) {
        c.expect(p);
    }
}

/// Draws for the refresh `aim` and hands the frame over when it is time.
fn draw_for(app: &mut App, aim: &Aim) -> Result<(), String> {
    app.dirty.set(false);
    let p = app.commands_picture_for(Some((instant_at(aim.at), aim.period)));
    let Some(r) = &mut app.renderer else {
        return Ok(());
    };
    if let Some(p) = p {
        r.upload(&p);
    }
    let drawn = match r.prepare() {
        Ok(ready) => {
            let left = aim.show - mono_ns();
            if left > 0 {
                std::thread::sleep(Duration::from_nanos(left as u64));
            }
            let at = mono_ns();
            r.show(ready);
            app.genlock.handed(aim, at);
            Ok(())
        }
        Err(e) => Err(e),
    };
    app.draw_errors.drawn(&drawn, std::time::Instant::now());
    if let Err(e) = drawn
        && app.draw_errors.give_up()
    {
        app.commands_end();
        return Err(e.why);
    }
    app.commands_presented();
    Ok(())
}

/// Reads the leased CRTC's vertical blanks (`DRM_IOCTL_WAIT_VBLANK`, the next one each
/// time, its time as the kernel stamps it) while `clock` wants them, until `stop`: each
/// one a reading of `clock` and a [`Wake::Refresh`] for the screen's loop. Not with the
/// event flag: the Vulkan driver reads the lease's events (its page flips), and a vblank
/// event there would be one it doesn't expect. Fails only when the lease can't be copied
/// or the thread can't start; a CRTC not lit yet (before the first draw) just yields no
/// readings until it is.
fn read_refreshes(
    card: &Card,
    clock: Arc<crate::timing::ScreenClock>,
    waker: crate::Waker,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let file = card.0.try_clone()?;
    std::thread::Builder::new()
        .name("idn-display-vblank".into())
        .spawn(move || {
            // Failures in a row (said once, after two seconds' worth).
            let mut failed = 0u32;
            while !stop.load(Ordering::Relaxed) {
                if !clock.wanted.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                match next_vblank(file.as_fd()) {
                    Ok(t) => {
                        failed = 0;
                        clock.reading(t);
                        if waker.send_event(Wake::Refresh(t)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        failed += 1;
                        if failed == 20 {
                            idn_common::err_line!(
                                "idn-display: the screen's refreshes can't be read ({e}): a wall's pictures shown as they come"
                            );
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        })?;
    Ok(())
}

/// `DRM_IOCTL_WAIT_VBLANK`'s argument (`union drm_wait_vblank`, include/uapi/drm/drm.h):
/// the request (type, sequence, signal) over the reply (type, sequence, seconds,
/// microseconds); `signal` shares the reply's seconds.
#[repr(C)]
struct WaitVblank {
    kind: u32,
    sequence: u32,
    sec: libc::c_long,
    usec: libc::c_long,
}

/// `_DRM_VBLANK_RELATIVE`: `sequence` counts from the current vblank. (The CRTC is the
/// lease's first, index 0: the kernel counts a lessee's CRTCs among its own.)
const VBLANK_RELATIVE: u32 = 0x1;

/// Waits for the leased CRTC's next vertical blank: the moment the kernel stamped it
/// with (the start of the new frame's scan-out), on this machine's monotonic clock.
fn next_vblank(fd: BorrowedFd<'_>) -> std::io::Result<std::time::Instant> {
    let mut w = WaitVblank {
        kind: VBLANK_RELATIVE,
        sequence: 1,
        sec: 0,
        usec: 0,
    };
    // _IOWR('d', 0x3a, union drm_wait_vblank).
    let size = std::mem::size_of::<WaitVblank>() as libc::c_ulong;
    let request: libc::c_ulong = (3 << 30) | (size << 16) | ((b'd' as libc::c_ulong) << 8) | 0x3a;
    loop {
        // SAFETY: `fd` is the lease, open; `w` is the ioctl's argument, its size and
        // layout as the kernel's, alive across the call.
        let r = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, &mut w as *mut WaitVblank) };
        if r == 0 {
            break;
        }
        let e = std::io::Error::last_os_error();
        // Interrupted: the kernel turned the request into the same vblank's absolute
        // number; asked again as it is.
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    let stamped = Duration::new(
        w.sec.max(0) as u64,
        (w.usec.clamp(0, 999_999) as u32) * 1000,
    );
    Ok(monotonic_instant(stamped))
}

/// A time on the monotonic clock (`CLOCK_MONOTONIC`, as DRM stamps vblanks) as an
/// `Instant`; one more than a second from now (a clock not monotonic): now.
fn monotonic_instant(t: Duration) -> std::time::Instant {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid timespec to write.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    let now = std::time::Instant::now();
    let mono = Duration::new(
        ts.tv_sec.max(0) as u64,
        ts.tv_nsec.clamp(0, 999_999_999) as u32,
    );
    let at = match mono.checked_sub(t) {
        Some(ago) => now.checked_sub(ago),
        None => now.checked_add(t - mono),
    };
    at.filter(|a| {
        let d = if *a > now {
            a.duration_since(now)
        } else {
            now.duration_since(*a)
        };
        d <= Duration::from_secs(1)
    })
    .unwrap_or(now)
}

/// The mode the settings ask for.
fn wanted(app: &App) -> Option<ScreenMode> {
    app.cmd.as_ref().and_then(|c| c.settings.mode.clone())
}

/// The screen set up in the mode asked for: a Vulkan instance of its own, the surface on
/// the leased connector, the renderer; the service told it is ready (the feed starts).
/// Returns the mode it was asked for.
fn set_up(
    app: &mut App,
    card: &Card,
    connector: connector::Handle,
) -> Result<Option<ScreenMode>, String> {
    let info = card
        .get_connector(connector, true)
        .map_err(|e| format!("the connector: {e}"))?;
    let n = name(&info);
    if info.state() != connector::State::Connected {
        return Err(format!("nothing is connected to {n}"));
    }
    let asked = wanted(app);
    let mode = pick_mode(&info, asked.as_ref()).ok_or(format!("{n} offers no mode"))?;
    if asked
        .as_ref()
        .is_some_and(|a| (a.width, a.height) != (mode.size().0 as u32, mode.size().1 as u32))
    {
        idn_common::err_line!("idn-display: the screen doesn't offer the mode asked for");
    }
    let (w, h, mhz) = (
        mode.size().0 as u32,
        mode.size().1 as u32,
        millihertz(&mode),
    );
    // Pictures by time: the mode's period (a picture's lead, what a gap in the refreshes
    // is counted in); the old mode's refreshes forgotten.
    if let Some(c) = &app.paced
        && mhz > 0
    {
        c.set_nominal(Duration::from_secs_f64(1000.0 / mhz as f64));
        app.genlock.screen(mhz);
    }
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(desc);
    // Its own copy of the lease for each instance (the driver may keep the one it gets).
    let fd = card.0.try_clone().map_err(|e| format!("the lease: {e}"))?;
    let raw = fd.as_raw_fd();
    std::mem::forget(fd);
    // wgpu stops with a panic when the display can't be taken: said as an error.
    let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: the lease's descriptor, its connector and that mode are valid, and the
        // descriptor stays open (it is never closed here) for as long as the surface.
        unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::Drm {
                fd: raw,
                plane: 0,
                connector_id: u32::from(info.handle()),
                width: w,
                height: h,
                refresh_rate: mhz,
            })
        }
    }));
    let surface = match made {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(format!("{n}: {e}")),
        Err(_) => return Err(format!("{n}: the GPU's driver refused the display")),
    };
    let r = crate::render::Renderer::new(&instance, surface, w, h)?;
    idn_common::err_line!(
        "idn-display: {n} at {w}x{h}@{:.2} on {}",
        hz(mhz),
        r.adapter
    );
    app.renderer = Some(r);
    let screen = ScreenInfo {
        name: n,
        width: w,
        height: h,
        refresh_hz: hz(mhz),
        x: 0,
        y: 0,
        modes: modes_of(&info),
    };
    app.commands_ready(screen);
    app.dirty.set(true);
    Ok(asked)
}
