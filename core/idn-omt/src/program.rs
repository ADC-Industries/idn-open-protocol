//! `idn omt`: the bridge between Open Media Transport and IDN (spec/extensions/
//! idn-omt.md §O.5). `idn omt recv` offers an OMT source as an IDN source; `idn omt send`
//! offers an IDN source as an OMT source; tally goes back the other way in both. The IDN
//! Node runs one for each of its `omt.recvs` and `omt.sends`.
//!
//!   idn omt list
//!   idn omt recv "HOST (Name)" | omt://host:port [--name NAME] [--no-node] [--seconds S]
//!   idn omt send "HOST (Source)" [--name NAME] [--quality low|standard|high] [--no-node] [--seconds S]

use crate::vmx::{Profile, planes_to_wire, to_uyvy, uyvy_to_planes};
use crate::{Event, Receiver, Sender, SenderConfig};
use idn_open_protocol::api::AudioOptions;
use idn_open_protocol::api::{
    AudioBlock, Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig,
};
use idn_open_protocol::color::{ColorConfig, Matrix};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use idn_open_protocol::shq::{Fourcc, Plane};
use std::sync::Arc;
use std::time::{Duration, Instant};

const USAGE: &str = "\
usage: idn omt list
       idn omt recv \"HOST (Name)\" | omt://host:port [--name NAME] [--no-node] [--seconds S]
       idn omt send \"HOST (Source)\" [--name NAME] [--quality low|standard|high] [--no-node] [--seconds S]

  Open Media Transport (OMT) and IDN, both ways. list: the OMT sources on the network.
  recv: an OMT source as the IDN source NAME (default: \"OMT NAME\", its own name);
  send: an IDN source as the OMT source NAME (default: the IDN source's name), coded with
  VMX at the quality receivers ask for (else --quality, default standard). Tally goes
  back the other way. With the machine's IDN Node (unless --no-node): its site identity.";

/// At most one line per this for pictures `idn omt send` (or `recv`) can't send.
const SEND_ERROR_EVERY: Duration = Duration::from_secs(10);

fn fail(m: &str) -> ! {
    idn_common::err_line!("idn-omt: {m}");
    idn_common::log::exit(1)
}

pub fn main() {
    idn_open_protocol::log::set_logger(idn_open_protocol::log::eprint_logger);
    idn_open_protocol::diag::init("idn-omt");
    let (mut cmd, mut source, mut name, mut node, mut secs) = (
        None::<String>,
        None::<String>,
        None::<String>,
        true,
        u64::MAX,
    );
    let mut quality = Profile::Standard;
    // (Bad or missing values print the usage and stop; `--version` answers.)
    let mut it = idn_open_protocol::cli::Args::new(USAGE);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--name" => name = Some(it.value::<String>(&a)),
            "--no-node" => node = false,
            "--seconds" => secs = it.value(&a),
            "--quality" => {
                quality = match it.value::<String>(&a).as_str() {
                    "low" => Profile::Low,
                    "standard" => Profile::Standard,
                    "high" => Profile::High,
                    q => fail(&format!("--quality {q:?}: low, standard or high")),
                }
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            c if cmd.is_none() => cmd = Some(c.to_owned()),
            s if source.is_none() => source = Some(s.to_owned()),
            other => fail(&format!("unknown argument {other:?}\n{USAGE}")),
        }
    }
    // (`recv` sends what it receives as an IDN source: only with the Node's encryption.)
    let sends = cmd.as_deref() == Some("recv");
    let node = node
        .then(|| match sends {
            true => idn_open_protocol::cli::node_to_send("idn-omt"),
            false => idn_open_protocol::node::Node::connect("idn-omt").ok(),
        })
        .flatten();
    let until = Instant::now() + Duration::from_secs(secs.min(10 * 365 * 86400));
    match cmd.as_deref() {
        Some("list") => {
            for s in crate::receiver::sources(Duration::from_secs(2)) {
                println!("{s}");
            }
        }
        Some("recv") => {
            let src = source.unwrap_or_else(|| fail(USAGE));
            let own = own_name(&src).to_owned();
            recv(
                &src,
                &name.unwrap_or(format!("OMT {own}")),
                node.as_ref(),
                until,
            );
        }
        Some("send") => {
            let src = source.unwrap_or_else(|| fail(USAGE));
            let own = own_name(&src).to_owned();
            send(&src, &name.unwrap_or(own), quality, node.as_ref(), until);
        }
        _ => {
            idn_common::err_line!("{USAGE}");
            idn_common::log::exit(2)
        }
    }
}

/// The name part of source `src` (`HOST (name)`), or `src` itself (an address).
fn own_name(src: &str) -> &str {
    let src = src.trim();
    idn_open_protocol::discovery::split_full_name(src).map_or(src, |(_, name)| name)
}

/// An OMT source as an IDN source, until `until`.
fn recv(src: &str, name: &str, node: Option<&idn_open_protocol::node::Node>, until: Instant) {
    let rx = Receiver::start(src, true).unwrap_or_else(|e| fail(&e.to_string()));
    let publisher = Publisher::new(PublisherConfig {
        secure: node.map(|n| n.secure_config()),
        ..Default::default()
    })
    .unwrap_or_else(|e| fail(&e.to_string()));
    idn_common::err_line!("idn-omt: taking in {src} as {name:?}");
    // Made with the first picture's frame rate.
    // The output, its frame rate and whether it carries alpha.
    let mut out: Option<(Output, (u32, u32), bool)> = None;
    // The planes last handed to the output: their memory is used again.
    let mut sent: Option<Arc<Vec<Plane>>> = None;
    // A new frame rate seen, and in how many pictures in a row.
    let mut rate_seen: Option<((u32, u32), u32)> = None;
    let mut tally_at = Instant::now();
    // A picture the output refuses is refused every frame: logged at most once per period,
    // with a count, as `send` does.
    let mut failed = idn_open_protocol::log::Throttle::new(SEND_ERROR_EVERY);
    // Pictures and sound stamped with the sender's timing on this machine's clock, both
    // on one anchor (made afresh at each connection); each one's stamps never go back.
    let mut anchor = Anchor::new();
    let (mut last_picture, mut last_sound) = (i64::MIN, i64::MIN);
    while Instant::now() < until {
        // Tally is passed on whether pictures come or not.
        let e = rx.recv(Duration::from_millis(200));
        match e {
            None => {}
            Some(Event::Connected) => {
                anchor = Anchor::new();
                idn_common::err_line!("idn-omt: connected to {src}");
            }
            Some(Event::Disconnected(why)) => idn_common::err_line!("idn-omt: {src}: {why}"),
            Some(Event::Video(p)) => 'picture: {
                let stamp = anchor.stamp(p.timestamp, p.arrived).max(last_picture);
                last_picture = stamp;
                // A new rate taken after 3 pictures at it, not at every wobble (each new
                // output disconnected every IDN receiver).
                let changed = out.as_ref().is_some_and(|(_, r, _)| *r != p.rate);
                if changed {
                    rate_seen = match rate_seen {
                        Some((r, n)) if r == p.rate => Some((r, n + 1)),
                        _ => Some((p.rate, 1)),
                    };
                } else {
                    rate_seen = None;
                }
                if out.is_none() {
                    let o = Output::new(
                        &publisher,
                        OutputConfig {
                            frame_rate: p.rate,
                            alpha: p.alpha,
                            ..OutputConfig::new(name)
                        },
                    )
                    .unwrap_or_else(|e| fail(&e.to_string()));
                    out = Some((o, p.rate, p.alpha));
                }
                // A new rate (after 3 pictures at it) or alpha coming or going: the same
                // output changed, its receivers kept (an output made
                // with the first sound kept "no alpha" for good, and a new rate made a new
                // output, every IDN receiver disconnected).
                let (o, rate, has_alpha) = out.as_mut().expect("made above");
                if rate_seen.is_some_and(|(_, n)| n >= 3) {
                    rate_seen = None;
                    o.set_frame_rate(p.rate);
                    *rate = p.rate;
                }
                if *has_alpha != p.alpha {
                    o.set_alpha(p.alpha);
                    *has_alpha = p.alpha;
                }
                // An interlaced picture is a whole frame here and goes on as its two fields.
                o.set_interlaced(p.interlaced);
                let o = &*o;
                // Nothing takes it: not converted (the tally below still goes).
                if o.picture_rests(p.width, p.height) {
                    break 'picture;
                }
                let (mut y, mut cb, mut cr, a) =
                    uyvy_to_planes(&p.uyvy, p.width, p.height, p.alpha);
                let (w, h) = (p.width, p.height);
                // An IDN output carries straight alpha and BT.709 (a BT.601 picture's
                // planes sent as they were came out with its colours off). Premultiplied
                // or BT.601 pictures are put right on the planes themselves; the rest go
                // as they came. (They went through RGBA and back, three whole-picture
                // conversions, for graphics with alpha that needed none.)
                let premultiplied = a.is_some() && p.premultiplied;
                let bt601 = p.color_space == 601;
                if premultiplied || bt601 {
                    planes_to_wire(
                        &mut y,
                        &mut cb,
                        &mut cr,
                        a.as_deref(),
                        w,
                        premultiplied,
                        bt601,
                    );
                }
                let plane = |data: Vec<u8>, pw: usize| Plane {
                    width: pw,
                    height: h,
                    data,
                };
                let mut planes = vec![plane(y, w), plane(cb, w / 2), plane(cr, w / 2)];
                // With alpha (graphics for keying) as SHQ7, the alpha plane as it is.
                let layout = match a {
                    Some(a) => {
                        planes.push(plane(a, w));
                        Fourcc::Shq7
                    }
                    None => Fourcc::Shq2,
                };
                let planes = Arc::new(planes);
                // The last picture's memory for the next one's, once nothing sends it still.
                if let Some(old) = sent
                    .replace(planes.clone())
                    .and_then(|p| Arc::try_unwrap(p).ok())
                {
                    old.into_iter().for_each(Plane::recycle);
                }
                let r = o.send_planes(PlanarFrame {
                    layout,
                    width: w,
                    height: h,
                    planes,
                    timestamp: Some(stamp),
                    timecode: None,
                    own_clock: false,
                    audio: None,
                    coded: None,
                    color: None,
                });
                if let Err(e) = r {
                    failed.log(&format!("idn-omt: {e}"), "pictures not sent");
                }
            }
            Some(Event::Audio {
                sample_rate,
                channels,
                timestamp,
                arrived,
            }) => {
                let stamp = anchor.stamp(timestamp, arrived).max(last_sound);
                last_sound = stamp;
                // A source of sound alone: its output made with the first sound (it was
                // made only with a picture, and sound alone never reached IDN).
                if out.is_none() {
                    match Output::new(&publisher, OutputConfig::new(name)) {
                        Ok(o) => out = Some((o, (30, 1), false)),
                        Err(e) => fail(&e.to_string()),
                    }
                }
                if let Some((o, _, _)) = &out {
                    let _ = o.send_audio(
                        AudioBlock::new(sample_rate, channels),
                        AudioOptions {
                            timestamp: Some(stamp),
                            ..AudioOptions::default()
                        },
                    );
                }
            }
            Some(Event::Metadata(_)) => {}
        }
        // The IDN receivers' tally back to the OMT source.
        if tally_at.elapsed() >= Duration::from_millis(250) {
            tally_at = Instant::now();
            if let Some((o, _, _)) = &out {
                let (program, preview) = o.tally();
                rx.set_tally(program, preview);
            }
        }
    }
    failed.flush();
}

/// A frame further than this from where the anchor puts it (the sender's clock or the
/// network jumped): the anchor made afresh on it.
const JUMP_NS: i64 = 500_000_000;
/// Every frame of a window later than this after where the anchor puts it (the two
/// clocks drifting apart, a slower route): the anchor moved later, smoothly.
const DRIFT_NS: i64 = 50_000_000;
/// The frames (pictures and sound blocks) in a window.
const WINDOW: u32 = 100;
/// The most the anchor moves later at one frame while catching up: pictures 1 ms
/// closer together than the sender's spacing, not a jump.
const SLEW_NS: i64 = 1_000_000;

/// The sender's timing carried onto this machine's clock: the first frame's (OMT
/// timestamp, arrival) is the anchor, and each later frame is stamped at the anchor plus
/// its timestamp's distance from the first, so the sender's spacing between pictures and
/// between picture and sound survives the network's jitter. Never later than the frame
/// came: a frame that came sooner than the anchor puts it (the anchor's own frame was
/// held up, or the sender's clock runs fast) moves the anchor back to it at once. A frame
/// more than [`JUMP_NS`] away anchors afresh, at once. When every frame of a window of
/// [`WINDOW`] came more than [`DRIFT_NS`] after where the anchor puts it (the sender's
/// clock runs slow, the route got longer), the anchor moves later by the least of them,
/// [`SLEW_NS`] a frame: no jump in the stamps for a drift that took minutes to build.
#[derive(Debug)]
struct Anchor {
    /// (OMT timestamp, 100 ns; monotonic ns) the stamps count from.
    at: Option<(i64, i64)>,
    /// The least lateness (ns) of the window so far, and its frames.
    least: i64,
    frames: u32,
    /// Lateness (ns) still to be taken up.
    catch_up: i64,
}

impl Anchor {
    fn new() -> Anchor {
        Anchor {
            at: None,
            least: i64::MAX,
            frames: 0,
            catch_up: 0,
        }
    }

    /// The frame timestamp of a frame the sender timestamped `ts` (100 ns) that came at
    /// `arrived` (monotonic ns, before it was decoded).
    fn stamp(&mut self, ts: i64, arrived: i64) -> i64 {
        idn_open_protocol::api::timestamp_at(self.moment(ts, arrived))
    }

    /// The moment (monotonic ns) for a frame the sender timestamped `ts` (100 ns) that
    /// came at `arrived` (monotonic ns): never after it came. A frame with no timestamp
    /// (0) is stamped when it came, the anchor left as it is.
    fn moment(&mut self, ts: i64, arrived: i64) -> i64 {
        if ts <= 0 {
            return arrived;
        }
        let Some((ts0, mut mono0)) = self.at else {
            return self.anchor(ts, arrived);
        };
        // Catching up: the anchor a little later at each frame.
        let step = self.catch_up.min(SLEW_NS);
        self.catch_up -= step;
        mono0 += step;
        let Some(m) = ts
            .checked_sub(ts0)
            .and_then(|d| d.checked_mul(100))
            .and_then(|d| mono0.checked_add(d))
        else {
            return self.anchor(ts, arrived);
        };
        let late = arrived.saturating_sub(m);
        if late.unsigned_abs() > JUMP_NS as u64 {
            return self.anchor(ts, arrived);
        }
        if late < 0 {
            mono0 += late;
            self.catch_up = 0;
        }
        self.at = Some((ts0, mono0));
        self.least = self.least.min(late.max(0));
        self.frames += 1;
        if self.frames >= WINDOW {
            if self.least > DRIFT_NS && self.catch_up == 0 {
                self.catch_up = self.least;
            }
            self.least = i64::MAX;
            self.frames = 0;
        }
        m.min(arrived)
    }

    /// Anchored afresh on a frame timestamped `ts` that came at `arrived`: its moment.
    fn anchor(&mut self, ts: i64, arrived: i64) -> i64 {
        *self = Anchor::new();
        self.at = Some((ts, arrived));
        arrived
    }
}

/// The colour matrix a picture's OMT frame is marked with: the picture's own, BT.709
/// unless its source says otherwise, whatever its size. OMT knows no BT.2020: marked as
/// the nearer, BT.709.
fn omt_matrix(rgb: &ColorConfig) -> u16 {
    match rgb.matrix {
        Matrix::Bt601 => 601,
        Matrix::Bt709 | Matrix::Bt2020 => 709,
    }
}

/// An IDN source as an OMT source, until `until`.
fn send(
    src: &str,
    name: &str,
    quality: Profile,
    node: Option<&idn_open_protocol::node::Node>,
    until: Instant,
) {
    let tx = Sender::start(SenderConfig {
        profile: quality,
        ..SenderConfig::new(name)
    })
    .unwrap_or_else(|e| fail(&e.to_string()));
    let input = Input::open(InputConfig {
        receiver_name: format!("OMT {name}"),
        secure: node.map(|n| n.secure_config()),
        ..InputConfig::new(src)
    })
    .unwrap_or_else(|e| fail(&e.to_string()));
    idn_common::err_line!(
        "idn-omt: offering {src} as the OMT source {name:?} (port {})",
        tx.port()
    );
    let mut tally_at = Instant::now();
    // A picture OMT can't carry fails every frame: logged at most once per period, with a
    // count.
    let mut failed = idn_open_protocol::log::Throttle::new(SEND_ERROR_EVERY);
    while Instant::now() < until {
        match input.recv(Duration::from_millis(200)) {
            Some(InputEvent::Video(v)) => {
                let matrix = omt_matrix(&v.rgb);
                let (header, p) = (v.header, v.picture);
                // (A whole frame, its fields woven, as OMT carries it.)
                let interlaced = header.interlaced();
                // (Two fields of the same height: an odd line over has no pair.)
                let h = if interlaced { p.height & !1 } else { p.height };
                let w = p.width & !1;
                if p.planes.len() < 3 || w < 16 || h < 16 {
                    continue;
                }
                let a = matches!(p.fourcc, Fourcc::Shq7 | Fourcc::Shq9)
                    .then(|| p.planes.get(3))
                    .flatten();
                let mut uyvy = to_uyvy(p.fourcc, &p.planes, a, w, h);
                let rate = (header.frame_rate_n.max(1), header.frame_rate_d.max(1));
                tx.set_color_space(Some(matrix));
                if let Err(e) = tx.send_video(
                    &mut uyvy,
                    w,
                    h,
                    rate,
                    a.is_some(),
                    interlaced,
                    header.timestamp,
                ) {
                    failed.log(&format!("idn-omt: {e}"), "pictures not sent");
                }
                // Both pictures' memory for the next ones.
                Plane {
                    width: w,
                    height: h,
                    data: uyvy,
                }
                .recycle();
                p.recycle();
            }
            Some(InputEvent::Audio(a)) => {
                tx.send_audio(&a.channels, a.header.sample_rate, a.header.timestamp);
            }
            Some(InputEvent::Error(e)) => idn_common::err_line!("idn-omt: {src}: {e}"),
            _ => {}
        }
        // The OMT receivers' tally back to the IDN source.
        if tally_at.elapsed() >= Duration::from_millis(250) {
            tally_at = Instant::now();
            let (program, preview) = tx.tally();
            input.set_tally(program, preview);
        }
    }
    failed.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_is_marked_with_its_own_matrix() {
        let with = |matrix| {
            omt_matrix(&ColorConfig {
                matrix,
                ..Default::default()
            })
        };
        assert_eq!(omt_matrix(&ColorConfig::default()), 709);
        assert_eq!(with(Matrix::Bt601), 601);
        assert_eq!(with(Matrix::Bt2020), 709);
    }

    /// 30 fps from the sender (100 ns units), arriving here (ns) `jitter` late.
    const FRAME_TS: i64 = 333_333;
    const FRAME_NS: i64 = 33_333_300;
    const BASE: i64 = 1_000_000_000_000;

    #[test]
    fn the_senders_spacing_survives_network_jitter() {
        let mut a = Anchor::new();
        for n in 0..1000i64 {
            let jitter = [0, 3_000_000, 7_000_000, 1_000_000][(n % 4) as usize];
            let arrived = BASE + n * FRAME_NS + jitter;
            assert_eq!(a.moment(5_000 + n * FRAME_TS, arrived), BASE + n * FRAME_NS);
        }
    }

    #[test]
    fn a_held_up_first_frame_is_measured_from_the_next_sooner_one() {
        let mut a = Anchor::new();
        // The first held up 8 ms, the rest on time: from the second on, the sender's
        // spacing from when that one came; never after a frame came.
        assert_eq!(a.moment(7, BASE + 8_000_000), BASE + 8_000_000);
        for n in 1..300i64 {
            let jitter = if n % 3 == 0 { 4_000_000 } else { 0 };
            let arrived = BASE + n * FRAME_NS + jitter;
            let m = a.moment(7 + n * FRAME_TS, arrived);
            assert!(m <= arrived, "frame {n} stamped after it came");
            assert_eq!(m, BASE + n * FRAME_NS, "frame {n}");
        }
    }

    #[test]
    fn a_jump_anchors_afresh_at_once() {
        let mut a = Anchor::new();
        a.moment(1, BASE);
        a.moment(1 + FRAME_TS, BASE + FRAME_NS);
        // The sender's clock jumped 10 s on (a restart): stamped when it came.
        let arrived = BASE + 2 * FRAME_NS + 2_000_000;
        assert_eq!(a.moment(1 + 100_000_000 + 2 * FRAME_TS, arrived), arrived);
        // And counted from there.
        assert_eq!(
            a.moment(
                1 + 100_000_000 + 3 * FRAME_TS,
                arrived + FRAME_NS + 5_000_000
            ),
            arrived + FRAME_NS
        );
        // A gap in the sender's timestamps of more than 500 ms from where it arrives too.
        let later = arrived + 2 * FRAME_NS;
        assert_eq!(a.moment(1 + 100_000_000 + 30 * FRAME_TS, later), later);
        // No timestamp: when it came, the anchor kept.
        assert_eq!(a.moment(0, later + 9), later + 9);
        assert_eq!(
            a.moment(1 + 100_000_000 + 31 * FRAME_TS, later + FRAME_NS),
            later + FRAME_NS
        );
    }

    #[test]
    fn a_slow_senders_drift_is_taken_up_smoothly() {
        // 10 ms blocks, the sender's clock 0.1 % slow: each came 10 µs later than the last
        // says, 50 ms after 5000 of them.
        let mut a = Anchor::new();
        let mut prev: Option<i64> = None;
        let mut worst_late = 0i64;
        let mut caught_up = false;
        for n in 0..20_000i64 {
            let arrived = BASE + n * 10_010_000;
            let m = a.moment(1 + n * 100_000, arrived);
            assert!(m <= arrived, "block {n} stamped after it came");
            worst_late = worst_late.max(arrived - m);
            if let Some(p) = prev {
                let step = m - p;
                assert!(
                    (step - 10_000_000).abs() <= SLEW_NS + 10_000,
                    "block {n}: {step} ns after the last"
                );
                caught_up |= step > 10_100_000;
            }
            prev = Some(m);
        }
        assert!(caught_up, "the drift was taken up");
        assert!(worst_late < 55_000_000, "within about 50 ms: {worst_late}");
    }

    #[test]
    fn a_fast_senders_drift_never_stamps_ahead_of_arrival() {
        let mut a = Anchor::new();
        for n in 0..20_000i64 {
            let arrived = BASE + n * 9_990_000;
            let m = a.moment(1 + n * 100_000, arrived);
            assert!(m <= arrived);
            assert!(
                arrived - m < 1_000_000,
                "block {n}: {} ns early",
                arrived - m
            );
        }
    }

    #[test]
    fn picture_and_sound_keep_the_senders_relation() {
        // Pictures every 40 ms, sound blocks every 10 ms starting 5 ms after: sound sent
        // on a quicker connection (2 ms) than pictures (12 ms, ±4 ms).
        let mut a = Anchor::new();
        let mut pictures = Vec::new();
        let mut sound = Vec::new();
        for n in 0..400i64 {
            let ts = n * 100_000 + 50_000;
            sound.push((
                ts,
                a.moment(ts, BASE + n * 10_000_000 + 5_000_000 + 2_000_000),
            ));
            if n % 4 == 0 {
                let ts = 1 + n * 100_000;
                let jitter = [0, 4_000_000, 2_000_000][(n / 4 % 3) as usize];
                let arrived = BASE + n * 10_000_000 + 12_000_000 + jitter;
                pictures.push((ts, a.moment(ts, arrived)));
            }
        }
        // From the first sound block on (the quickest to come), every frame is where
        // the sender put it relative to it.
        let (ts0, m0) = sound[0];
        for &(ts, m) in pictures.iter().chain(&sound) {
            assert_eq!(m - m0, (ts - ts0) * 100, "timestamp {ts}");
        }
    }
}
