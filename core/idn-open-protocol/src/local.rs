//! Outputs and inputs in one process: an input opened with [`InputConfig::local`] on the
//! address of an output of the same process takes that output's pictures and sound
//! straight from it — no encode, no connection, no decode. A switcher playing a file
//! received the player's output through a video encode and a decode again (a 4K60 file:
//! three cores and the GPU's encoder and decoder for one input).
//!
//! [`InputConfig::local`]: crate::input::InputConfig::local

use crate::input::{AudioHeader, Command, ConnectionState, InputEvent, VideoHeader};
use crate::sender::{MediaFrame, Sender, sound_len};
use crate::shq::{Format, Picture, Plane};
use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_common::waiting::{Limit, Pictures};
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// This process's outputs, by port.
static OUTPUTS: Mutex<BTreeMap<u16, Weak<Sender>>> = Mutex::new(BTreeMap::new());

/// Pictures waiting between the output's thread and the input's, at most, beside the time
/// they may wait ([`Limit::of`]): the oldest goes then (the sound, in frames of its own, has
/// a bound of its own).
const WAITING: usize = 4;

/// What a frame that is no picture counts for at least in the sound waiting: those without
/// any are bounded too.
const LEAST_SOUND: Duration = Duration::from_micros(100);

/// The frames between the output's thread and the input's.
struct Waiting {
    line: Mutex<Line>,
    cv: std::sync::Condvar,
    /// Sound waiting, at most ([`Want::sound_queue`]).
    sound_most: Option<Duration>,
}

/// Those frames in their order, with how much sound is among them.
struct Line {
    q: Pictures<Arc<MediaFrame>>,
    sound: Duration,
    /// Blocks of sound dropped so far.
    sound_dropped: u64,
}

/// For a frame that is no picture: how long its sound plays (at least [`LEAST_SOUND`]).
fn waits_for(m: &MediaFrame) -> Option<Duration> {
    let picture = m.width > 0 && !m.planes.is_empty();
    (!picture).then(|| sound_len(m).max(LEAST_SOUND))
}

impl Waiting {
    fn new(sound_most: Option<Duration>) -> Self {
        Waiting {
            line: Mutex::new(Line {
                q: Pictures::new(Limit::of(WAITING)),
                sound: Duration::ZERO,
                sound_dropped: 0,
            }),
            cv: std::sync::Condvar::new(),
            sound_most,
        }
    }

    /// Queues `m`, come at `now`; for a picture the oldest ones go when they waited too long
    /// or are too many. Sound comes in frames of its own, which stay: dropping the newest
    /// frame, with sound in it, left the input behind and gaps in a switcher's programme
    /// sound. Its oldest blocks go once more of it waits than may, by the time it plays. (By
    /// the number of frames, 64 blocks of 32 samples were 43 ms.)
    fn push(&self, now: Instant, m: Arc<MediaFrame>) {
        let mut line = self.line.lock_ok();
        match waits_for(&m) {
            None => {
                line.q.put(now, m);
            }
            Some(len) => {
                while self.sound_most.is_some_and(|most| line.sound + len > most)
                    && let Some(old) = line.q.give_up_other()
                {
                    line.took(&old);
                    line.sound_dropped += 1;
                }
                line.sound += len;
                line.q.put_other(m);
            }
        }
        self.cv.notify_one();
    }

    /// Pictures and blocks of sound dropped so far, the input being behind.
    fn dropped(&self) -> (u64, u64) {
        let line = self.line.lock_ok();
        (line.q.waited(Instant::now()).dropped, line.sound_dropped)
    }

    /// The oldest frame, waiting at most `timeout`.
    fn pop(&self, timeout: Duration) -> Option<Arc<MediaFrame>> {
        let line = self.line.lock_ok();
        let (mut line, _) = self
            .cv
            .wait_timeout_while_ok(line, timeout, |l| l.q.is_empty());
        let m = line.q.take()?;
        line.took(&m);
        Some(m)
    }
}

impl Line {
    /// `m` waits no more.
    fn took(&mut self, m: &MediaFrame) {
        self.sound = self.sound.saturating_sub(waits_for(m).unwrap_or_default());
    }
}

pub(crate) fn register(s: &Arc<Sender>) {
    OUTPUTS.lock_ok().insert(s.port(), Arc::downgrade(s));
}

pub(crate) fn unregister(port: u16) {
    OUTPUTS.lock_ok().remove(&port);
}

/// The output of this process at `source` (`127.0.0.1:PORT`, `localhost:PORT`,
/// `[::1]:PORT`: a loopback name, [`crate::access::is_loopback_name`]), if there is one.
pub(crate) fn find(source: &str) -> Option<(u16, Weak<Sender>)> {
    let (host, port) = idn_common::net::split_host(source);
    let port = port?;
    if !crate::access::is_loopback_name(host) {
        return None;
    }
    let outputs = OUTPUTS.lock_ok();
    let w = outputs.get(&port)?;
    w.upgrade().is_some().then(|| (port, w.clone()))
}

/// How often an output that closed is looked for ([`look_again`]).
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// How often its address is tried for a source that isn't this process's.
const ELSEWHERE_EVERY: Duration = Duration::from_secs(2);

/// How long something that answers at the address may still turn out to be an output of
/// this process just starting (it listens a moment before it can be found here).
const STARTING: Duration = Duration::from_millis(500);

/// Where an input goes on after its output closed.
pub(crate) enum Back {
    /// The output is back in this process.
    Here(u16, Weak<Sender>),
    /// Something else answers at its address: a source to receive over the network.
    Elsewhere,
}

/// Looks for the source of an input whose output of this process closed, in this process
/// first, until it is there or `stop` (`None`). Commands go to `note` meanwhile; `missed`
/// is called for each time nothing answered at the address.
pub(crate) fn look_again(
    source: &str,
    stop: &AtomicBool,
    cmds: &mpsc::Receiver<Command>,
    mut note: impl FnMut(&Command),
    missed: impl Fn(),
) -> Option<Back> {
    let port = idn_common::net::split_host(source).1?;
    let at = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let (mut next, mut answered) = (Instant::now(), false);
    while !stop.load(Ordering::Relaxed) {
        while let Ok(c) = cmds.try_recv() {
            note(&c);
        }
        if let Some((port, sender)) = find(source) {
            return Some(Back::Here(port, sender));
        }
        if Instant::now() >= next {
            let there = TcpStream::connect_timeout(&at, Duration::from_secs(1)).is_ok();
            if there && answered {
                return Some(Back::Elsewhere);
            }
            if !there {
                missed();
            }
            answered = there;
            next = Instant::now() + if there { STARTING } else { ELSEWHERE_EVERY };
        }
        std::thread::sleep(LOOK_EVERY);
    }
    None
}

/// What the input asked for, as [`InputConfig`](crate::input::InputConfig) has it: what
/// it would ask an output over the network for (`ndi_enabled_streams`, §1.5, §E.16,
/// §E.21), applied here.
#[derive(Clone, Debug)]
pub(crate) struct Want {
    /// It takes pictures ([`InputConfig::receive_video`]).
    ///
    /// [`InputConfig::receive_video`]: crate::input::InputConfig::receive_video
    pub video: bool,
    /// The largest picture it needs ([`Input::set_max_size`] changes it).
    ///
    /// [`Input::set_max_size`]: crate::input::Input::set_max_size
    pub max_size: Option<(u32, u32)>,
    /// The picture above 8 bits too, when the output has it.
    pub precise: bool,
    /// At most this many pictures a second ([`InputConfig::picture_rate`]).
    ///
    /// [`InputConfig::picture_rate`]: crate::input::InputConfig::picture_rate
    pub picture_rate: Option<(u32, u32)>,
    /// One picture in this many ([`InputConfig::picture_every`], `x_idn_every`).
    ///
    /// [`InputConfig::picture_every`]: crate::input::InputConfig::picture_every
    pub every: Option<u32>,
    /// The source channels it takes, in its order ([`Input::set_audio_channels`]
    /// changes them; `channels/1`, §E.21). `None`: all.
    ///
    /// [`Input::set_audio_channels`]: crate::input::Input::set_audio_channels
    pub channels: Option<Vec<u16>>,
    /// It takes 4:2:0 pictures ([`InputConfig::accept_420`], §E.16.4): off, the output
    /// counts it as a receiver that needs 4:2:2.
    ///
    /// [`InputConfig::accept_420`]: crate::input::InputConfig::accept_420
    pub takes_420: bool,
    /// How much sound may wait, by the time it plays ([`InputConfig::sound_queue`]); `None`:
    /// all of it does ([`InputConfig::keep_media`]).
    ///
    /// [`InputConfig::sound_queue`]: crate::input::InputConfig::sound_queue
    /// [`InputConfig::keep_media`]: crate::input::InputConfig::keep_media
    pub sound_queue: Option<Duration>,
    /// It takes pictures on the GPU (§E.27; its application gave it a GPU).
    #[cfg(feature = "gpu")]
    pub gpu: bool,
}

/// What [`run`] counts.
pub(crate) enum Counted {
    Video,
    Audio,
    /// A picture left out above the rate wanted.
    Thinned,
    /// This many pictures dropped before they got here, or not there any more as they were to
    /// be read, this input being behind.
    Late(usize),
    /// This many blocks of sound dropped before they got here, likewise.
    SoundLate(usize),
}

/// The whole factor a `w` × `h` picture is cut down by to fit inside `max` (1: as it
/// is). Over the network the output scales to fit (`adapt/1`); taken in-process, a 4K
/// file not on air went on at full size to the switcher's thumbnails.
fn factor(w: usize, h: usize, max: Option<(u32, u32)>) -> usize {
    let Some((mw, mh)) = max.filter(|m| m.0 > 0 && m.1 > 0) else {
        return 1;
    };
    w.div_ceil(mw as usize).max(h.div_ceil(mh as usize)).max(1)
}

/// The planes of a `w` × `h` picture cut down `k` times: every `k`th sample, averaged
/// with its right and lower neighbours (thumbnails: cheap rather than fine). The
/// picture's new size; `None` for planes not laid out as their size says.
fn shrink(planes: &[Plane], w: usize, h: usize, k: usize) -> Option<(Vec<Plane>, usize, usize)> {
    let (ow, oh) = (((w / k) & !1).max(2), (h / k).max(1));
    let mut out = Vec::with_capacity(planes.len());
    for p in planes {
        if p.width == 0 || p.height == 0 || p.data.len() < p.width * p.height {
            return None;
        }
        let (pw, ph) = ((p.width * ow / w).max(1), (p.height * oh / h).max(1));
        let mut data = Vec::with_capacity(pw * ph);
        for oy in 0..ph {
            let y0 = (oy * k).min(p.height - 1);
            let y1 = (y0 + 1).min(p.height - 1);
            let r0 = &p.data[y0 * p.width..][..p.width];
            let r1 = &p.data[y1 * p.width..][..p.width];
            for ox in 0..pw {
                let x0 = (ox * k).min(p.width - 1);
                let x1 = (x0 + 1).min(p.width - 1);
                let sum = r0[x0] as u16 + r0[x1] as u16 + r1[x0] as u16 + r1[x1] as u16;
                data.push(((sum + 2) >> 2) as u8);
            }
        }
        out.push(Plane {
            width: pw,
            height: ph,
            data,
        });
    }
    Some((out, ow, oh))
}

/// The `field_id` of a whole frame handed over: two woven fields, or progressive.
fn whole_field_id(interlaced: bool) -> u32 {
    if interlaced {
        VideoHeader::BOTH_FIELDS
    } else {
        0
    }
}

/// The picture of an output's frame as the input's, of `size` with `planes`: as the frame
/// has it, or cut down.
fn video_in(
    m: &MediaFrame,
    said: &crate::ext::ColorInfo,
    (width, height): (usize, usize),
    planes: Vec<Plane>,
    received: Instant,
) -> crate::input::VideoIn {
    // (Range, bits and alpha as the output says them; only the bits were taken, so a full
    // range output of this program was read as limited.)
    let mut color = said.clone();
    let named = color.apply_frame_metadata(m.metadata.as_deref());
    let rgb = crate::input::conversion_config(
        &crate::color::ColorConfig::default(),
        &color,
        true,
        named.then_some(color.matrix.as_str()),
    );
    crate::input::VideoIn {
        color,
        header: VideoHeader {
            fourcc: m.fourcc.bytes(),
            width: width as u32,
            height: height as u32,
            frame_rate_n: m.frame_rate.0,
            frame_rate_d: m.frame_rate.1,
            aspect_ratio: m.width as f32 / m.height.max(1) as f32,
            // (Cut down, its lines are averaged over both fields.)
            field_id: whole_field_id(m.interlaced && height == m.height),
            stream: 1,
            timecode: m.timecode,
            timestamp: m.timestamp,
            metadata: m.metadata.clone(),
        },
        picture: Picture {
            fourcc: m.fourcc,
            width,
            height,
            format: Format::New,
            quality: 99,
            short_dc: false,
            high_precision: false,
            planes,
            precise: None,
            coefficients: None,
        },
        rgba: None,
        rgb,
        via: "local",
        received,
        ready: received,
        decode_cpu: Duration::ZERO,
        decoder: "",
        #[cfg(feature = "gpu")]
        gpu: None,
        present_at: None,
        present_site_us: None,
    }
}

/// A picture on the GPU, where there are any.
#[cfg(feature = "gpu")]
type OnGpu = crate::gpu::GpuPicture;
#[cfg(not(feature = "gpu"))]
type OnGpu = std::convert::Infallible;

/// `m`'s picture on the GPU as an input that asks for `want` takes it: none for one that
/// takes none there, with 16 bits a sample for one that takes more than 8, else in 8 as
/// `eight` gives it.
#[cfg(feature = "gpu")]
fn on_gpu(
    m: &Arc<MediaFrame>,
    want: &Want,
    eight: impl Fn(&Arc<MediaFrame>) -> Option<OnGpu>,
) -> Option<OnGpu> {
    if !want.gpu {
        return None;
    }
    if want.precise {
        return m.gpu.clone();
    }
    eight(m)
}

/// An output's frame as the input's events: its picture (unless `picture` is false), on the
/// GPU when it is given there (`on_gpu`), then its sound (the channels `want` asks for).
/// `said`: the colours the output says, as a receiver on the network is told them.
fn events(
    m: &MediaFrame,
    want: &Want,
    picture: bool,
    said: &crate::ext::ColorInfo,
    on_gpu: Option<OnGpu>,
) -> Vec<InputEvent> {
    let mut ev = Vec::with_capacity(2);
    let received = Instant::now();
    // Above 8 bits, whether they are handed over or not.
    #[cfg(feature = "gpu")]
    let deep = |g: &OnGpu| g.desc.depth == crate::picture::Depth::Sixteen;
    #[cfg(feature = "gpu")]
    let deep = m.precise.is_some() || m.gpu.as_ref().is_some_and(deep);
    #[cfg(not(feature = "gpu"))]
    let deep = m.precise.is_some();
    // On the GPU (§E.27): handed over at its size (no samples here to shrink).
    if picture && let Some(g) = on_gpu {
        let planes = crate::picture::sizes_only(&m.planes.sizes());
        let mut v = video_in(m, said, (m.width, m.height), planes, received);
        v.picture.high_precision = deep;
        #[cfg(feature = "gpu")]
        {
            v.gpu = Some(g.with_color(v.rgb));
        }
        #[cfg(not(feature = "gpu"))]
        let _ = &g;
        ev.push(InputEvent::Video(v));
    } else if picture && m.width > 0 && m.planes.bring() {
        let k = factor(m.width, m.height, want.max_size);
        let cut = (k > 1)
            .then(|| shrink(&m.planes, m.width, m.height, k))
            .flatten();
        let mut v = match cut {
            Some((planes, w, h)) => video_in(m, said, (w, h), planes, received),
            // The output keeps its own (a network receiver may still want them): copied
            // into memory pictures handed back (the switcher's frames give theirs back
            // when dropped), not fresh pages each picture (the one
            // copy left; the receiver owns its planes).
            None => {
                let planes = m
                    .planes
                    .iter()
                    .map(|p| {
                        let mut data = Plane::buffer(p.data.len());
                        data.copy_from_slice(&p.data);
                        Plane {
                            width: p.width,
                            height: p.height,
                            data,
                        }
                    })
                    .collect();
                let mut v = video_in(m, said, (m.width, m.height), planes, received);
                v.picture.precise = m
                    .precise
                    .as_ref()
                    .filter(|_| want.precise)
                    .map(|p| p.as_ref().clone());
                v
            }
        };
        v.picture.high_precision = deep;
        ev.push(InputEvent::Video(v));
    }
    // The channels asked for, said in the block's metadata as an output says them to a
    // receiver over the network (`channels/1`, §E.21.2): none the source has, no block.
    let (channels, metadata): (Vec<Vec<f32>>, _) = match want.channels.as_deref() {
        Some(list) => {
            let (picked, meta) = crate::sender::channels_picked(&m.audio, list);
            (
                picked.into_iter().map(<[f32]>::to_vec).collect(),
                Some(meta),
            )
        }
        None => (m.audio.iter().map(|c| c.to_vec()).collect(), None),
    };
    let samples = channels.first().map_or(0, Vec::len);
    if samples > 0 {
        let mut block = crate::input::AudioIn::new(
            AudioHeader {
                fourcc: AudioHeader::FOWT,
                samples: samples as u32,
                channels: channels.len() as u32,
                sample_rate: m.sample_rate,
                timecode: m.timecode,
                timestamp: m.timestamp,
                metadata,
                account: m.account,
            },
            channels,
            "local",
            received,
        );
        block.trip = Some(idn_sound::time::Trip::HERE);
        ev.push(InputEvent::Audio(block));
    }
    ev
}

/// Taps `s` for an input that takes pictures: on the GPU too for one given a GPU (§E.27), else
/// as one that reads samples left where the GPU wrote them itself ([`events`], on its own
/// thread): a switcher's program went into memory on the thread that makes its frames for
/// one such input.
fn tap_pictures(s: &Sender, f: crate::sender::FrameTap, want: &Want) -> u64 {
    #[cfg(feature = "gpu")]
    if want.gpu {
        return s.tap_gpu(f);
    }
    let _ = want;
    let id = s.tap(f);
    s.tap_reads_later(id);
    id
}

/// Takes output `port`'s frames until `stop`, handing each to `push` (on this thread),
/// with `stat` counting them: connected first, lost when the output closes. `note` is told
/// each command as it comes (what the application asks outlasts the output).
#[allow(clippy::too_many_arguments)] // one call site; a struct would add nothing
pub(crate) fn run(
    port: u16,
    sender: Weak<Sender>,
    stop: &AtomicBool,
    mut want: Want,
    cmds: &mpsc::Receiver<Command>,
    mut note: impl FnMut(&Command),
    push: impl Fn(InputEvent),
    stat: impl Fn(Counted),
) {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let waiting = Arc::new(Waiting::new(want.sound_queue));
    let tap = sender.upgrade().map(|s| {
        let waiting = waiting.clone();
        let f: crate::sender::FrameTap =
            Arc::new(move |m: &Arc<MediaFrame>| waiting.push(Instant::now(), m.clone()));
        if !want.video {
            // Sound only: the output's pictures need not be brought back from its GPU
            // for this input.
            return (s.tap_while(Arc::new(|| false), f), s.color());
        }
        let id = tap_pictures(&s, f, &want);
        // As a receiver over the network that didn't say `x_idn_420` (§E.16.4).
        if !want.takes_420 {
            s.tap_needs_422(id);
        }
        (id, s.color())
    });
    // (Not the output itself: it would never close.)
    #[cfg(feature = "gpu")]
    let eight = sender.upgrade().map(|s| s.gpu_in_eight());
    let Some((tap, color)) = tap else {
        return push(InputEvent::State(ConnectionState::Lost(
            "the output closed".into(),
        )));
    };
    push(InputEvent::Log(format!(
        "{addr}: an output of this process: its pictures and sound taken as they are"
    )));
    push(InputEvent::State(ConnectionState::Connected(addr)));
    let gone = || {
        sender.strong_count() == 0
            || OUTPUTS
                .lock_ok()
                .get(&port)
                .is_none_or(|w| !w.ptr_eq(&sender))
    };
    let mut thin = want.picture_rate.and_then(crate::thin::Thin::new);
    // Pictures the output had for this input, for `every`.
    let mut offered = 0u64;
    // Pictures and blocks of sound dropped on the way here, as last counted.
    let mut dropped = (0u64, 0u64);
    while !stop.load(Ordering::Relaxed) {
        // Of the input's asks only its size and its channels matter here.
        while let Ok(c) = cmds.try_recv() {
            note(&c);
            match c {
                Command::MaxSize(size) => want.max_size = size,
                Command::PictureEvery(every) => {
                    want.every = every;
                    offered = 0;
                }
                Command::AudioChannels(list) => want.channels = list,
                _ => {}
            }
        }
        match waiting.pop(Duration::from_millis(50)) {
            Some(m) => {
                let now_dropped = waiting.dropped();
                if now_dropped.0 > dropped.0 && want.video {
                    stat(Counted::Late((now_dropped.0 - dropped.0) as usize));
                }
                if now_dropped.1 > dropped.1 {
                    stat(Counted::SoundLate((now_dropped.1 - dropped.1) as usize));
                }
                dropped = now_dropped;
                let mut picture = want.video;
                if picture && m.width > 0 && !m.planes.is_empty() {
                    // One picture in N, as an output sends them over the network
                    // (`x_idn_every`, §E.16.2): the others never reach the input.
                    if let Some(n) = want.every {
                        offered += 1;
                        picture = (offered - 1).is_multiple_of(u64::from(n));
                    }
                    if picture && let Some(t) = &mut thin {
                        t.arrived(m.timecode);
                        picture = t.keep(m.timecode);
                        if !picture {
                            stat(Counted::Thinned);
                        }
                    }
                }
                let said = color.lock_ok().clone();
                #[cfg(feature = "gpu")]
                let there = picture
                    .then(|| on_gpu(&m, &want, |m| eight.as_ref().and_then(|e| e(m))))
                    .flatten();
                #[cfg(not(feature = "gpu"))]
                let there: Option<OnGpu> = None;
                let mut came = false;
                for e in events(&m, &want, picture, &said, there) {
                    let video = matches!(e, InputEvent::Video(_));
                    came |= video;
                    stat(if video {
                        Counted::Video
                    } else {
                        Counted::Audio
                    });
                    push(e);
                }
                // Its samples were left where they were, and taken back for a newer picture
                // before this input came to read them.
                if picture && !came && m.planes.taken_back() {
                    stat(Counted::Late(1));
                }
            }
            // Its taps go with the output.
            None if !gone() => {}
            None => {
                push(InputEvent::State(ConnectionState::Lost(
                    "the output closed".into(),
                )));
                break;
            }
        }
    }
    if let Some(s) = sender.upgrade() {
        s.untap(tap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shq::Fourcc;

    #[test]
    fn behind_the_oldest_picture_goes_and_the_sound_stays() {
        // Picture `n`, or a block of sound.
        let frame = |n: i64, picture: bool| {
            let mut f = MediaFrame {
                fourcc: Fourcc::Shq2,
                frame_rate: (30, 1),
                sample_rate: 48_000,
                timecode: n,
                timestamp: n,
                ..Default::default()
            };
            if picture {
                (f.width, f.height) = (16, 8);
                f.planes = vec![Plane {
                    width: 16,
                    height: 8,
                    data: vec![0; 128],
                }]
                .into();
            } else {
                f.audio = crate::samples::Samples::share(vec![vec![n as f32; 4]]);
            }
            Arc::new(f)
        };
        let all = |w: &Waiting| -> Vec<(i64, bool)> {
            std::iter::from_fn(|| w.pop(Duration::ZERO))
                .map(|f| (f.timecode, f.width > 0))
                .collect()
        };
        let w = Waiting::new(Some(Duration::from_millis(500)));
        let t = Instant::now();
        for n in 0..6 {
            w.push(t, frame(n, false));
            w.push(t, frame(n, true));
        }
        let want: Vec<(i64, bool)> = (0..6)
            .flat_map(|n| [(n, false), (n, true)])
            .filter(|&(n, picture)| !picture || n >= 2)
            .collect();
        assert_eq!(all(&w), want, "the two oldest pictures dropped, no sound");
        assert_eq!(w.dropped(), (2, 0));
        // Few, but the oldest waited longer than any may.
        w.push(t, frame(6, true));
        w.push(t, frame(6, false));
        w.push(t + Duration::from_secs(10), frame(7, true));
        assert_eq!(all(&w), [(6, false), (7, true)]);
        assert_eq!(w.dropped(), (3, 0));
    }

    /// A burst of small blocks waits whole, up to the time it may play: past that its oldest
    /// go, and are counted, never the pictures among them.
    #[test]
    fn sound_waits_by_the_time_it_plays() {
        // (32 samples: two thirds of a millisecond.)
        let block = |n: i64| {
            Arc::new(MediaFrame {
                sample_rate: 48_000,
                timecode: n,
                audio: crate::samples::Samples::share(vec![vec![0.5; 32]]),
                ..Default::default()
            })
        };
        let picture = || {
            let plane = Plane {
                width: 16,
                height: 8,
                data: vec![0; 128],
            };
            Arc::new(MediaFrame {
                width: 16,
                height: 8,
                timecode: -1,
                planes: vec![plane].into(),
                ..Default::default()
            })
        };
        let t = Instant::now();
        // After a picture and 200 blocks (133 ms): what waits, and what was dropped.
        let burst = |most: Option<u64>| {
            let w = Waiting::new(most.map(Duration::from_millis));
            for _ in 0..2 {
                w.push(t, picture());
                (0..200).for_each(|n| w.push(t, block(n)));
                let waits = std::iter::from_fn(|| w.pop(Duration::ZERO));
                let waits: Vec<i64> = waits.map(|f| f.timecode).collect();
                assert_eq!(waits[0], -1, "the picture stays");
                assert!(waits[1..].iter().copied().eq(201 - waits.len() as i64..200));
                // (Nothing of it is left for the next burst.)
                assert_eq!(w.line.lock_ok().sound, Duration::ZERO);
            }
            w.dropped()
        };
        assert_eq!(burst(Some(500)), (0, 0));
        assert_eq!(burst(None), (0, 0));
        // (15 of them play just under 10 ms.)
        assert_eq!(burst(Some(10)), (0, 2 * 185));
    }

    /// A block's account comes with it, all channels or some.
    #[test]
    fn a_blocks_account_comes_with_it() {
        use idn_sound::time::{Account, Clock, Trip};
        let account = Account::taken(96_000, 48_000, Clock::Own(7)).after(1_000);
        let want = |channels| Want {
            video: false,
            max_size: None,
            precise: false,
            picture_rate: None,
            every: None,
            channels,
            takes_420: true,
            sound_queue: None,
            #[cfg(feature = "gpu")]
            gpu: false,
        };
        for account in [None, Some(account)] {
            let m = MediaFrame {
                audio: crate::samples::Samples::share(vec![vec![0.5; 96]; 2]),
                account,
                ..Default::default()
            };
            for channels in [None, Some(vec![1])] {
                let ev = events(&m, &want(channels), false, &Default::default(), None);
                let [InputEvent::Audio(a)] = &ev[..] else {
                    panic!("one block of sound");
                };
                assert_eq!(a.account, account);
                assert_eq!(a.trip, Some(Trip::HERE));
            }
        }
    }

    /// A picture on the GPU in 16 bits a sample goes so to an input that asked for more than
    /// 8, rounded to one that didn't, and to one without a GPU from its samples, when it has
    /// any.
    #[cfg(feature = "gpu")]
    #[test]
    fn an_input_gets_the_depth_it_asked_for() {
        use crate::gpu::{GpuPicture, PlaneNarrow, open_device, slot_layout};
        use crate::picture::{Depth, Planes8, sizes_only};
        let Some(hand) = open_device("test", true) else {
            idn_common::testing::skip("gpu", "no GPU here");
            return;
        };
        let (at, bytes) = slot_layout(&[(16, 8), (8, 8), (8, 8)], Depth::Sixteen);
        let buffer = hand.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test"),
            size: bytes,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sample = 0x6480u16;
        let data = sample.to_le_bytes().repeat(bytes as usize / 2);
        hand.queue.write_buffer(&buffer, 0, &data);
        let mut pic = GpuPicture::eight(Arc::new(buffer), at);
        (pic.desc.depth, pic.desc.bits) = (Depth::Sixteen, 10);
        let sixteen: Vec<crate::shq::Plane16> = [(16, 8), (8, 8), (8, 8)]
            .into_iter()
            .map(|(width, height)| crate::shq::Plane16 {
                width,
                height,
                data: vec![sample; width * height],
            })
            .collect();
        let sixteen = Arc::new(sixteen);
        let narrow = PlaneNarrow::new(&hand.device);
        let eight = |m: &Arc<MediaFrame>| narrow.run(&hand, m.gpu.as_ref()?).ok();
        let got = |samples: bool, gpu: bool, precise: bool| {
            let planes = if samples {
                Planes8::from_sixteen(sixteen.clone())
            } else {
                sizes_only(&[(16, 8), (8, 8), (8, 8)]).into()
            };
            let m = Arc::new(MediaFrame {
                fourcc: Fourcc::Shq2,
                width: 16,
                height: 8,
                planes,
                precise: samples.then(|| sixteen.clone()),
                gpu: Some(pic.clone()),
                frame_rate: (30, 1),
                ..Default::default()
            });
            let want = Want {
                video: true,
                max_size: None,
                precise,
                picture_rate: None,
                every: None,
                channels: None,
                takes_420: true,
                sound_queue: None,
                gpu,
            };
            let there = on_gpu(&m, &want, eight);
            let mut ev = events(&m, &want, true, &Default::default(), there);
            assert!(ev.len() < 2);
            match ev.pop() {
                Some(InputEvent::Video(v)) => {
                    assert!(v.picture.high_precision);
                    Some(v)
                }
                _ => None,
            }
        };
        for samples in [false, true] {
            let g = got(samples, true, true).and_then(|v| v.gpu).expect("there");
            assert_eq!((g.desc.depth, g.desc.bits), (Depth::Sixteen, 10));
            let g = got(samples, true, false)
                .and_then(|v| v.gpu)
                .expect("there");
            assert_eq!((g.desc.depth, g.desc.bits), (Depth::Eight, 8));
            assert_eq!(g.read_planes(&hand).expect("read back")[1], [0x65; 64]);
        }
        assert!(got(false, false, false).is_none(), "no samples to give");
        let v = got(true, false, false).expect("from its samples");
        assert!(v.gpu.is_none() && v.picture.precise.is_none());
        assert_eq!(v.picture.planes[0].data, [0x65; 128]);
    }

    #[test]
    fn a_picture_is_cut_down_to_fit_whole_times() {
        assert_eq!(factor(1920, 1080, Some((640, 360))), 3);
        assert_eq!(factor(3840, 2160, Some((640, 360))), 6);
        assert_eq!(factor(1920, 1200, Some((640, 360))), 4);
        assert_eq!(factor(640, 360, Some((640, 360))), 1);
        assert_eq!(factor(3840, 2160, None), 1);
        // 4:2:2: chroma half as wide, every plane cut the same.
        let plane = |w: usize, h: usize, v: u8| Plane {
            width: w,
            height: h,
            data: vec![v; w * h],
        };
        let (p, w, h) = shrink(
            &[
                plane(1920, 1080, 10),
                plane(960, 1080, 20),
                plane(960, 1080, 30),
            ],
            1920,
            1080,
            3,
        )
        .unwrap();
        assert_eq!((w, h), (640, 360));
        let sizes: Vec<_> = p.iter().map(|p| (p.width, p.height, p.data[0])).collect();
        assert_eq!(sizes, [(640, 360, 10), (320, 360, 20), (320, 360, 30)]);
        // 4:2:0 too, and an odd width stays even.
        let (p, w, h) = shrink(
            &[plane(1366, 768, 1), plane(683, 384, 2), plane(683, 384, 3)],
            1366,
            768,
            2,
        )
        .unwrap();
        assert_eq!((w, h), (682, 384));
        assert_eq!((p[1].width, p[1].height), (341, 192));
    }
}
