//! IDN → network: the routable receiver `NAME` on the Node, its routes played by the
//! sound engine and written into the transmit rings the device's engine sends from.
//!
//! The engine sends the packet for frames T… when the media clock reaches T
//! (idn-aoip-device.md §5.3), so each block is written at now + the lead
//! ([`lead`]): room for the largest packet a receiver asked for, a block, and the thread
//! waking late. The block half a ring away is silenced with each one written, so a stall,
//! a clock step or the writer's end plays silence, not sound from a ring ago. While a
//! desk on this machine writes the rings itself (R.33), the channels it claims are left
//! to it (the routes' sound there taken and left out); the routes keep playing on the
//! others.
//!
//! All of it is played by its place on the sample timeline, each transmitter at a delay of
//! its own (`idn_audio::timed_pull`): from the moment it was taken to the moment the
//! receiving devices play it. The writer's blocks take the place of a sound card's, each by
//! the moment it was due. The channels go to the network apart from each other, so there is
//! no last stage over all of them: a sample over full scale is cut as it is written.

use crate::clock::{SiteClock, rate};
use idn_aoip_device::engine::MediaClock;
use idn_audio::timed_pull::{PulledIn, PulledOut};
use idn_audio::timed_recv::DelayMode;
use idn_common::netrings::{Claim, LEN as RING, Rings};
use idn_open_protocol::node::Node;
use idn_open_protocol::node::routing::{AudioReceiver, Route, Router, RouterConfig, RouterEvent};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// The blocks written: about 1 ms (44, 48 or 96 samples).
fn block() -> usize {
    crate::clock::ms() as usize
}

/// The smallest packet the lead is counted for (what this device advertises as its
/// largest, 32 frames: a receiver keeping to it never asks for more).
const FPP_USUAL: usize = 32;
/// Room for the writing thread waking late: 2 ms.
fn tx_margin() -> usize {
    2 * block()
}
/// How a transmitter's delay is chosen: the site's figure where it sets one, exactly, else
/// what the path needs.
fn delay_mode(site_ms: Option<u32>) -> DelayMode {
    site_ms.map_or(DelayMode::Auto, DelayMode::Set)
}

/// How far ahead of the media clock the sound for the network is written, for packets of
/// up to `fpp` frames. the engine reads a packet's frames when the clock reaches its first,
/// so `fpp` of them must be there; the writer adds a block at each block boundary, and
/// may wake tx_margin() late. (It was 8 ms whatever the packets, for the largest allowed,
/// 256 frames: review 2026-11-16. For 32-frame packets this is 3.7 ms.)
pub fn lead(fpp: usize) -> usize {
    fpp.max(FPP_USUAL) + block() + tx_margin()
}

/// How long after it was due a block is heard ([`due_at`]): written then, it is `lead` less
/// a block ahead of the clock, the engine stamps it 0.5 ms early, and the receiving devices
/// play it their latency later (`receivers_latency`, samples).
pub fn output_delay(lead: usize, receivers_latency: usize) -> Duration {
    Duration::from_micros(
        ((lead - block() - block() / 2 + receivers_latency) as u64) * 1_000_000 / u64::from(rate()),
    )
}

/// What the writer does at a wake.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Step {
    /// On from the target, silence around it (the start, a stall, or the clock stepped).
    Resync,
    /// This many blocks from where it is.
    Write(usize),
}

/// The writer's step: write up to `target` (media time, `lead` ahead of the clock) from
/// `written`. Behind by more than the lead and four blocks (the engine has read past what
/// is written, so catching up only delays it), or far off either way: a resync.
pub fn plan(target: usize, written: Option<usize>, lead: usize) -> Step {
    let Some(w) = written else {
        return Step::Resync;
    };
    let ahead = target.wrapping_sub(w) as isize;
    if ahead > (lead + 4 * block()) as isize || ahead < -((RING / 2) as isize) {
        Step::Resync
    } else {
        Step::Write(ahead.max(0) as usize / block())
    }
}

/// Whether the engine may have read past what was written before this wake: its packet of
/// `fpp` frames starting at the clock (`target` − `lead`) reaches past `written`.
pub fn late(target: usize, written: usize, lead: usize, fpp: usize) -> bool {
    (written.wrapping_sub(target.wrapping_sub(lead)) as isize) < fpp.max(FPP_USUAL) as isize
}

/// The receiver `name` with `channels` channels on the Node, its routes into `routed`. When
/// the receiving devices play what is written ([`output_delay`]) is part of what that finds
/// it needs.
pub fn receiver(
    node: &Arc<Node>,
    name: &str,
    channels: u16,
    routed: PulledIn,
) -> Result<(Router, Arc<AudioReceiver>), String> {
    let rx = Arc::new(
        AudioReceiver::register_as(
            node,
            name,
            channels,
            &[],
            idn_open_protocol::node::routing::ReceiverKind::NetworkDevice,
        )
        .map_err(|e| format!("receiver {name:?}: {e}"))?,
    );
    // Each route's playout to the Node, for its status and the Site Manager's, with the
    // receiver's need to the site.
    routed.report_to(&rx);
    let router = Router::start(
        node.clone(),
        rx.clone(),
        RouterConfig {
            lossless: true,
            ..Default::default()
        },
        move |ev| match ev {
            RouterEvent::Block(b) => routed.arrived(&b, delay_mode(b.latency_ms)),
            RouterEvent::Connected(tx) => routed.connected(tx),
            RouterEvent::Gone(tx) => routed.gone(tx),
            // Identify (not announced: this router leaves `identify` off) and later events.
            _ => {}
        },
    )
    .map_err(|e| format!("routes: {e}"))?;
    Ok((router, rx))
}

/// Counters.
#[derive(Default)]
pub struct Counts {
    pub blocks: AtomicU64,
    pub skipped: AtomicU64,
    /// Wakes so late that the engine may have read past what was written.
    pub late: AtomicU64,
    pub peak: AtomicU32,
    /// The transmit channels a desk on this machine has now ([`Claim::word`]; 0: no desk).
    pub desk: AtomicU64,
    /// The largest packet the lead is counted for, once one made it longer (0 before), and
    /// that lead, samples: for the program to say ([`Said`]).
    pub fpp: AtomicUsize,
    pub lead: AtomicUsize,
}

/// What of the writer's news was said last: the desk that has the channels, and the lead.
/// Said by the program's own loop: the writing thread, which plays, prints nothing.
#[derive(Default)]
pub struct Said {
    desk: Option<Claim>,
    fpp: usize,
}

impl Said {
    /// What changed since, said.
    pub fn say(&mut self, counts: &Counts, tx: usize) {
        for line in self.lines(counts, tx) {
            println!("{line}");
        }
    }

    fn lines(&mut self, counts: &Counts, tx: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let desk = Claim::of_word(counts.desk.load(Ordering::Relaxed));
        if desk != self.desk {
            self.desk = desk;
            lines.push(match desk {
                None => {
                    "the desk left; IDN's routes play on all channels to the network again".into()
                }
                Some(k) if k.channels().len() >= tx && k.first == 0 => format!(
                    "a desk on this machine plays to the network directly on all {tx} channels; IDN's routes to the receiver wait"
                ),
                Some(k) => format!(
                    "a desk on this machine plays to the network directly on channels {k} of {tx}; IDN's routes keep the others"
                ),
            });
        }
        // (`fpp` is stored last.)
        let fpp = counts.fpp.load(Ordering::Acquire);
        if fpp != self.fpp {
            self.fpp = fpp;
            lines.push(format!(
                "a receiver asked for packets of {fpp} samples: writing {:.1} ms ahead from now on",
                counts.lead.load(Ordering::Relaxed) as f64 * 1000.0 / f64::from(rate())
            ));
        }
        lines
    }
}

/// The moment (monotonic, ns) the block that goes to media time `w` was due: when the clock
/// came to `lead` before its end. `now`: the media time now and the moment its sample began
/// ([`SiteClock::sample_now`]).
fn due_at(w: usize, lead: usize, now: (u64, i64)) -> i64 {
    let due = w.wrapping_add(block()).wrapping_sub(lead);
    let behind = (now.0 as usize).wrapping_sub(due) as isize as i64;
    now.1 - behind * 1_000_000_000 / i64::from(rate())
}

/// The transmit channels a desk has: those it claims; `None` while no desk writes (a desk
/// claims before its first beat, so a beat without a claim leaves the routes every one).
fn desks_channels(rings: &Rings, there: bool) -> Option<Claim> {
    if there { rings.claim() } else { None }
}

/// A block of the routes' sound (`planes`, one buffer per transmit channel) into the
/// transmit rings at `w`, but for the channels the desk has (`taken`); the block half a
/// ring behind silenced on the same channels. The loudest sample written.
fn write_block(rings: &Rings, planes: &[Vec<f32>], w: usize, taken: Option<Claim>) -> f32 {
    let mut peak = 0.0f32;
    for (c, chan) in planes
        .iter()
        .enumerate()
        .filter(|&(c, _)| taken.is_none_or(|k| !k.has(c)))
    {
        peak = chan.iter().fold(peak, |p, s| p.max(s.abs()));
        rings.write(c, w, chan);
        rings.silence_channel(c, w.wrapping_sub(RING / 2), chan.len());
    }
    peak
}

/// Silence from `at`, `len` samples, on the channels the desk hasn't (`taken`).
fn silence_free(rings: &Rings, tx: usize, at: usize, len: usize, taken: Option<Claim>) {
    for c in (0..tx).filter(|&c| taken.is_none_or(|k| !k.has(c))) {
        rings.silence_channel(c, at, len);
    }
}

/// The routes whose receiver channel the desk has (`taken`): left out while it does.
pub fn routes_taken(routes: &[Route], taken: Option<Claim>) -> Vec<Route> {
    let Some(k) = taken else {
        return Vec::new();
    };
    let mut r: Vec<Route> = routes
        .iter()
        .filter(|r| k.has(usize::from(r.ch)))
        .cloned()
        .collect();
    r.sort();
    r
}

/// Said once each time [`routes_taken`] changes.
pub fn routes_taken_line(taken: &[Route]) -> String {
    if taken.is_empty() {
        return "no IDN route plays on the desk's channels".into();
    }
    let each: Vec<String> = taken
        .iter()
        .map(|r| {
            format!(
                "{} {} on {}",
                r.tx,
                u32::from(r.tx_ch) + 1,
                u32::from(r.ch) + 1
            )
        })
        .collect();
    format!(
        "IDN routes left out while the desk has their channels: {}",
        each.join(", ")
    )
}

/// What the writing thread needs besides the rings.
pub struct Writer {
    pub clock: Arc<SiteClock>,
    pub stop: Arc<AtomicBool>,
    pub counts: Arc<Counts>,
    /// The largest packet any receiver has asked for (0 before the first).
    pub max_fpp: Arc<AtomicUsize>,
    pub tx: usize,
    /// The receiving devices' latency, samples.
    pub receivers_latency: usize,
    /// What plays the routes.
    pub pulled: PulledOut,
}

/// Fills `planes`, one buffer per transmit channel, with what `add` adds to a silent block of
/// the same length, its channels side by side in `mix` (room kept from block to block).
fn fill_planes(planes: &mut [Vec<f32>], mix: &mut [f32], add: impl FnOnce(&mut [f32])) {
    mix.fill(0.0);
    add(mix);
    let channels = planes.len().max(1);
    for (c, plane) in planes.iter_mut().enumerate() {
        for (x, frame) in plane.iter_mut().zip(mix.chunks_exact(channels)) {
            *x = frame[c];
        }
    }
}

/// The writing thread, until `stop`.
pub fn spawn(rings: &'static Rings, w: Writer) -> std::io::Result<std::thread::JoinHandle<()>> {
    let Writer {
        clock,
        stop,
        counts,
        max_fpp,
        tx,
        receivers_latency,
        mut pulled,
    } = w;
    std::thread::Builder::new()
        .name("idn-aoip-out".into())
        .spawn(move || {
            idn_common::rt::audio_this_thread();
            idn_common::rt::flush_denormals();
            // The routes' sound per transmit channel, and side by side as it is made.
            let mut planes = vec![vec![0.0f32; block()]; tx];
            let mut mix = vec![0.0f32; block() * tx];
            let mut written: Option<usize> = None;
            let mut lead_now = lead(0);
            let mut desk = DeskWatch::new(rings.desk_beats());
            while !stop.load(Ordering::Relaxed) {
                let wait = match (clock.now(), written) {
                    (Some(now), Some(w)) => {
                        let due = w.wrapping_add(block()).wrapping_sub(lead_now) as u64;
                        Duration::from_nanos(
                            due.saturating_sub(now) * 1_000_000_000 / u64::from(rate()),
                        )
                        .clamp(Duration::from_micros(50), Duration::from_millis(2))
                    }
                    _ => Duration::from_millis(1),
                };
                std::thread::sleep(wait);
                let fpp = max_fpp.load(Ordering::Acquire);
                rings.set_packet(fpp.max(FPP_USUAL));
                if desk.look(rings.desk_beats(), std::time::Instant::now()) == Some(false) {
                    // From the clock again, all channels silent around it.
                    written = None;
                }
                // Read at every wake (one word): a desk started again with other outputs
                // moves its claim without its beat ever stopping.
                let taken = desks_channels(rings, desk.there);
                counts
                    .desk
                    .store(taken.map_or(0, |k| k.word()), Ordering::Relaxed);
                let Some(began) = clock.sample_now() else {
                    // (No clock: nothing is written, and it begins anew with one.)
                    continue;
                };
                let now = began.0;
                if lead(fpp) > lead_now {
                    lead_now = lead(fpp);
                    counts.lead.store(lead_now, Ordering::Relaxed);
                    counts.fpp.store(fpp, Ordering::Release);
                }
                let target = (now as usize).wrapping_add(lead_now);
                let blocks = match plan(target, written, lead_now) {
                    Step::Resync => {
                        if written.is_some() {
                            counts.skipped.fetch_add(1, Ordering::Relaxed);
                        }
                        // (A desk that left is no fault.)
                        match written {
                            Some(_) => pulled.skipped(),
                            None => pulled.begin_anew(),
                        }
                        silence_free(
                            rings,
                            tx,
                            target.wrapping_sub(lead_now),
                            2 * lead_now + block(),
                            taken,
                        );
                        written = Some(target);
                        continue;
                    }
                    Step::Write(n) => n,
                };
                let mut w = written.unwrap_or(target);
                if blocks > 0 && late(target, w, lead_now, fpp) {
                    counts.late.fetch_add(1, Ordering::Relaxed);
                }
                // The desk has them all: the routes' sound is only taken (it plays on in
                // time, for when the desk leaves).
                let all = taken.is_some_and(|k| (0..tx).all(|c| k.has(c)));
                for _ in 0..blocks {
                    // (With the moment it was due, as a desk says it: this thread's own late
                    // wakes aren't the sound's lateness.)
                    let due = due_at(w, lead_now, began);
                    // (Heard when the receiving devices play it.)
                    let heard = output_delay(lead_now, receivers_latency).as_nanos() as i64;
                    fill_planes(&mut planes, &mut mix, |mix| pulled.add_due(mix, due, heard));
                    if all {
                        w = w.wrapping_add(block());
                        continue;
                    }
                    let peak = write_block(rings, &planes, w, taken);
                    counts.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
                    counts.blocks.fetch_add(1, Ordering::Relaxed);
                    w = w.wrapping_add(block());
                }
                written = Some(w);
            }
        })
}

/// Whether a desk writes the transmit rings: its beat in the rings' head moved within the
/// last 100 ms.
struct DeskWatch {
    beats: u64,
    moved: Option<std::time::Instant>,
    there: bool,
}

impl DeskWatch {
    fn new(beats: u64) -> DeskWatch {
        DeskWatch {
            beats,
            moved: None,
            there: false,
        }
    }

    /// The desk's beats now: `Some(true)` when it came, `Some(false)` when it left.
    fn look(&mut self, beats: u64, now: std::time::Instant) -> Option<bool> {
        if beats != self.beats {
            self.beats = beats;
            self.moved = Some(now);
        }
        let there = self
            .moved
            .is_some_and(|m| now.duration_since(m) < Duration::from_millis(100));
        (there != self.there).then(|| {
            self.there = there;
            there
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_site_s_delay_is_taken_as_it_is() {
        assert_eq!(delay_mode(None), DelayMode::Auto);
        assert_eq!(delay_mode(Some(12)), DelayMode::Set(12));
    }

    /// In pretend time: two transmitters, one's blocks 3 ms later on the way than the
    /// other's, click at the same moments. Both clicks are played by the receiving devices
    /// in the same frame, at the delay set after they were taken, although the writer wakes
    /// up to 2 ms late; and nothing of the block before stays in the next.
    #[test]
    fn clicks_are_played_on_the_network_together_at_the_delay_set() {
        use idn_audio::timed_pull::{PullSettings, ends};
        use idn_audio::timed_recv::Arrival;
        use idn_sound::time::{Account, Clock, Ns, length_ns};
        const MS: i64 = 1_000_000;
        const START_S: i64 = 1_000;
        const SITE: Clock = Clock::Site(0x51DE);
        let hz = i64::from(rate());
        let start = Ns::from(START_S) * 1_000_000_000;
        let (routed, mut pulled) = ends(rate(), 2, PullSettings::by_due_times());
        let heard_after = output_delay(lead(0), 96).as_nanos() as i64;
        let sources = [("A (Mic)", 0u16, MS), ("B (Mic)", 1, 4 * MS)];
        let mut sent = [0i64; 2];
        let mut heard = [Vec::new(), Vec::new()];
        let mut mix = vec![0.0f32; block() * 2];
        for k in 0..5_000i64 {
            let frame = k * block() as i64;
            let due = length_ns(frame, rate());
            for (&(source, to, way), sent) in sources.iter().zip(&mut sent) {
                while (*sent + 1) * 10 * MS + way <= due {
                    let first = START_S * hz + *sent * 480;
                    *sent += 1;
                    let row: Vec<f32> = (0..480)
                        .map(|i| f32::from((first + i) % hz == 0) * 0.8)
                        .collect();
                    let arrival = Arrival {
                        source,
                        account: &Account::taken(first, rate(), SITE),
                        trip: None,
                        channels: std::slice::from_ref(&row),
                        numbers: None,
                        map: &[(0, to)],
                        mode: delay_mode(Some(40)),
                    };
                    routed.arrived_at(&arrival, start + Ns::from(*sent * 10 * MS + way), SITE);
                }
            }
            let late = [0, 2 * MS, MS, 2 * MS][(k % 4) as usize];
            let mut planes = vec![vec![0.125f32; block()]; 2];
            fill_planes(&mut planes, &mut mix, |mix| {
                pulled.add_at(mix, late, heard_after, start + Ns::from(due + late), SITE);
            });
            for (plane, heard) in planes.iter().zip(&mut heard) {
                for (i, x) in plane.iter().enumerate() {
                    if *x > 0.5 {
                        heard.push(due + heard_after + length_ns(i as i64, rate()));
                    }
                }
                assert!(k > 40 || plane.iter().all(|x| *x == 0.0));
            }
        }
        for second in 2..5 {
            let want = second * 1_000 * MS + 40 * MS;
            for heard in &heard {
                let near = heard.iter().map(|at| (at - want).abs()).min();
                assert!(near.is_some_and(|off| off <= MS / 20), "{near:?} ns off");
            }
        }
    }

    #[test]
    fn a_desk_is_seen_coming_and_going() {
        let t0 = std::time::Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut d = DeskWatch::new(7);
        // The count as it was (a desk that ran before this program started): none.
        assert_eq!(d.look(7, ms(0)), None);
        assert!(!d.there);
        // Its beat moves: there; still moving: no news.
        assert_eq!(d.look(8, ms(1)), Some(true));
        assert_eq!(d.look(9, ms(3)), None);
        // Still for under 100 ms (a late block): there; then gone.
        assert_eq!(d.look(9, ms(90)), None);
        assert_eq!(d.look(9, ms(104)), Some(false));
        assert_eq!(d.look(9, ms(500)), None);
        assert_eq!(d.look(10, ms(501)), Some(true));
    }

    /// R.33: a desk claiming channels 3..5 of 8 (TX 4–5) has those; the routes' sound
    /// goes on the others, and their block half a ring behind is silenced, not the desk's.
    #[test]
    fn a_desk_has_only_the_channels_it_claims() {
        let tx = 8;
        let rings = Rings::create(0, tx, 48_000, 96).unwrap();
        let desk = Rings::open(&rings.descriptor()).unwrap();
        let n = 48;
        let w = 10_000usize;
        let tx_at = |c: usize, i: usize| {
            rings.ring(false, c).unwrap()[i & (RING - 1)].load(Ordering::Relaxed)
        };
        // The desk's sound on its channels, now and half a ring behind (what it wrote then).
        desk.set_claim(Claim { first: 3, count: 2 });
        for c in 3..5 {
            desk.write(c, w, &[0.7; 48]);
            desk.write(c, w.wrapping_sub(RING / 2), &[0.7; 48]);
        }
        // A ring ago, on a route's channel.
        rings.write(0, w.wrapping_sub(RING / 2), &[0.3; 48]);
        let routes = vec![vec![0.25f32; n]; tx];
        let k = desks_channels(&rings, true);
        assert_eq!(k, Some(Claim { first: 3, count: 2 }));
        let peak = write_block(&rings, &routes, w, k);
        assert!((peak - 0.25).abs() < 1e-6);
        for c in 0..tx {
            let want = if (3..5).contains(&c) { 0.7 } else { 0.25 };
            assert_eq!(
                tx_at(c, w + n - 1),
                idn_common::netrings::to_sample(want),
                "{c}"
            );
            let behind = if (3..5).contains(&c) {
                idn_common::netrings::to_sample(0.7)
            } else {
                0
            };
            assert_eq!(tx_at(c, w.wrapping_sub(RING / 2)), behind, "{c}");
        }
        // A resync silences the routes' channels only.
        silence_free(&rings, tx, w, n, k);
        assert_eq!(tx_at(0, w), 0);
        assert_eq!(tx_at(3, w), idn_common::netrings::to_sample(0.7));
        // No desk, or a beat before any claim: everything is the routes'.
        assert_eq!(desks_channels(&rings, false), None);
        let fresh = Rings::create(0, tx, 48_000, 96).unwrap();
        assert_eq!(desks_channels(&fresh, true), None);
    }

    #[test]
    fn routes_on_the_desks_channels_are_named() {
        let r = |ch: u16, tx: &str, tx_ch: u16| Route {
            ch,
            tx: tx.into(),
            tx_ch,
        };
        let routes = vec![r(0, "A (x)", 0), r(4, "B (y)", 1), r(3, "B (y)", 0)];
        let k = Some(Claim { first: 3, count: 2 });
        let t = routes_taken(&routes, k);
        assert_eq!(t, vec![r(3, "B (y)", 0), r(4, "B (y)", 1)]);
        assert_eq!(
            routes_taken_line(&t),
            "IDN routes left out while the desk has their channels: B (y) 1 on 4, B (y) 2 on 5"
        );
        assert!(routes_taken(&routes, None).is_empty());
        assert_eq!(
            routes_taken_line(&[]),
            "no IDN route plays on the desk's channels"
        );
    }

    #[test]
    fn the_lead_follows_the_packets() {
        // 32-frame packets (what the device advertises): 3.7 ms; the largest: 8.3 ms.
        assert_eq!(lead(0), 176);
        assert_eq!(lead(32), 176);
        assert_eq!(lead(256), 400);
        // Heard: the lead less a block and a half, and the receivers' latency.
        assert_eq!(
            output_delay(176, 96).as_micros(),
            (176 - 72 + 96) * 1_000_000 / 48_000
        );
    }

    /// A block is due when the clock is the lead before its end, however late it is taken,
    /// and the blocks of one wake a block apart.
    #[test]
    fn a_block_s_moment_is_when_it_was_due() {
        let (l, w) = (lead(32), 10_000_000usize);
        let at = (w + block() - l) as u64;
        assert_eq!(due_at(w, l, (at, 5_000_000_000)), 5_000_000_000);
        // Woken 24 samples (half a millisecond) late.
        assert_eq!(due_at(w, l, (at + 24, 5_000_500_000)), 5_000_000_000);
        // The next one of the same wake.
        assert_eq!(due_at(w + block(), l, (at, 5_000_000_000)), 5_001_000_000);
    }

    /// The writer's news in words, once each.
    #[test]
    fn what_the_writer_did_is_said_once() {
        let (c, mut s) = (Counts::default(), Said::default());
        assert!(s.lines(&c, 8).is_empty());
        let word = |first, count| Claim { first, count }.word();
        c.desk.store(word(3, 2), Ordering::Relaxed);
        assert!(s.lines(&c, 8)[0].contains("of 8"));
        assert!(s.lines(&c, 8).is_empty());
        c.desk.store(word(0, 8), Ordering::Relaxed);
        assert!(s.lines(&c, 8)[0].contains("all 8 channels"));
        c.desk.store(0, Ordering::Relaxed);
        c.lead.store(400, Ordering::Relaxed);
        c.fpp.store(256, Ordering::Release);
        let l = s.lines(&c, 8);
        assert!(l[0].starts_with("the desk left"));
        assert!(l[1].contains("256 samples: writing 8.3 ms"), "{l:?}");
        assert!(s.lines(&c, 8).is_empty());
    }

    #[test]
    fn the_writer_keeps_ahead_and_resyncs_after_a_stall() {
        let (l, t) = (lead(32), 10_000_000usize);
        assert_eq!(plan(t, None, l), Step::Resync);
        // At the boundary: a block; before it: none.
        assert_eq!(plan(t, Some(t - block()), l), Step::Write(1));
        assert_eq!(plan(t, Some(t - block() + 1), l), Step::Write(0));
        assert_eq!(plan(t, Some(t), l), Step::Write(0));
        // 3 ms late: caught up. Past the lead and four blocks, or the clock stepped back
        // or far ahead: a resync.
        assert_eq!(plan(t, Some(t - 3 * block()), l), Step::Write(3));
        assert_eq!(plan(t, Some(t - l - 4 * block() - 1), l), Step::Resync);
        assert_eq!(plan(t, Some(t + RING / 2 + 1), l), Step::Resync);
        assert_eq!(plan(t, Some(t.wrapping_sub(RING)), l), Step::Resync);
        // Just ahead of the target (the lead grew less than what is written): it waits.
        assert_eq!(plan(t, Some(t + 100), l), Step::Write(0));
    }
}
