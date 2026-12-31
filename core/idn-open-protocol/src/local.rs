//! Outputs and inputs in one process: an input opened with [`InputConfig::local`] on the
//! address of an output of the same process takes that output's pictures and sound
//! straight from it — no encode, no connection, no decode. A switcher playing a file
//! received the player's output through a video encode and a decode again (a 4K60 file:
//! three cores and the GPU's encoder and decoder for one input).
//!
//! [`InputConfig::local`]: crate::input::InputConfig::local

use crate::input::{AudioHeader, Command, ConnectionState, InputEvent, VideoHeader};
use crate::sender::{MediaFrame, Sender};
use crate::shq::{Format, Picture, Plane};
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// This process's outputs, by port.
static OUTPUTS: Mutex<BTreeMap<u16, Weak<Sender>>> = Mutex::new(BTreeMap::new());

/// Pictures waiting between the output's thread and the input's, at most: more and the
/// oldest picture goes, its sound staying (as a sender's queue does).
const WAITING: usize = 4;

/// Frames of any kind waiting at most (sound sent on its own comes in many small blocks).
const WAITING_ALL: usize = 64;

/// The frames between the output's thread and the input's.
#[derive(Default)]
struct Waiting {
    q: Mutex<std::collections::VecDeque<Arc<MediaFrame>>>,
    cv: std::sync::Condvar,
}

impl Waiting {
    /// Queues `m`; full, the oldest picture is dropped and its sound kept. Dropping the
    /// newest frame, its sound with it, left the input behind and gaps in a switcher's
    /// programme sound.
    fn push(&self, m: Arc<MediaFrame>) {
        let mut q = self.q.lock_ok();
        let picture = |f: &Arc<MediaFrame>| f.width > 0 && !f.planes.is_empty();
        if picture(&m) && q.iter().filter(|f| picture(f)).count() >= WAITING {
            let i = q.iter().position(picture).unwrap();
            match crate::sender::audio_part(&q[i]) {
                Some(a) => q[i] = a,
                None => {
                    q.remove(i);
                }
            }
        }
        if q.len() >= WAITING_ALL {
            q.pop_front();
        }
        q.push_back(m);
        self.cv.notify_one();
    }

    /// The oldest frame, waiting at most `timeout`.
    fn pop(&self, timeout: Duration) -> Option<Arc<MediaFrame>> {
        let q = self.q.lock_ok();
        // (A poisoned queue is still a queue: as `lock_ok`.)
        let (mut q, _) = self
            .cv
            .wait_timeout_while(q, timeout, |q| q.is_empty())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.pop_front()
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
    bits: u8,
    (width, height): (usize, usize),
    planes: Vec<Plane>,
    received: Instant,
) -> crate::input::VideoIn {
    let mut color = crate::ext::ColorInfo {
        bits,
        ..Default::default()
    };
    let named = color.apply_frame_metadata(m.metadata.as_deref());
    let rgb = crate::input::conversion_config(
        &crate::color::ColorConfig::default(),
        &color,
        false,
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
        decode_cpu: Duration::ZERO,
        decoder: "",
        #[cfg(feature = "gpu")]
        gpu: None,
        present_at: None,
        present_site_us: None,
    }
}

/// An output's frame as the input's events: its picture (unless `picture` is false),
/// then its sound (the channels `want` asks for).
/// `bits`: the bits a sample the output says, as a receiver on the network is told them.
fn events(m: &MediaFrame, want: &Want, picture: bool, bits: u8) -> Vec<InputEvent> {
    let mut ev = Vec::with_capacity(2);
    let received = Instant::now();
    // On the GPU (§E.27): handed over as it is, at its size (no samples here to shrink).
    #[cfg(feature = "gpu")]
    let on_gpu = m.gpu.as_ref();
    #[cfg(not(feature = "gpu"))]
    let on_gpu: Option<()> = None;
    if picture && on_gpu.is_some() {
        let planes = m
            .planes
            .iter()
            .map(|p| Plane {
                width: p.width,
                height: p.height,
                data: Vec::new(),
            })
            .collect();
        let v = video_in(m, bits, (m.width, m.height), planes, received);
        #[cfg(feature = "gpu")]
        let v = crate::input::VideoIn {
            gpu: on_gpu.cloned(),
            ..v
        };
        ev.push(InputEvent::Video(v));
    } else if picture && m.width > 0 && !m.planes.is_empty() {
        let k = factor(m.width, m.height, want.max_size);
        let cut = (k > 1)
            .then(|| shrink(&m.planes, m.width, m.height, k))
            .flatten();
        let mut v = match cut {
            Some((planes, w, h)) => video_in(m, bits, (w, h), planes, received),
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
                let mut v = video_in(m, bits, (m.width, m.height), planes, received);
                v.picture.precise = m
                    .precise
                    .as_ref()
                    .filter(|_| want.precise)
                    .map(|p| p.as_ref().clone());
                v
            }
        };
        v.picture.high_precision = m.precise.is_some();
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

/// Taps `s` for an input that takes pictures: on the GPU too for one given a GPU (§E.27).
fn tap_pictures(s: &Sender, f: crate::sender::FrameTap, want: &Want) -> u64 {
    #[cfg(feature = "gpu")]
    if want.gpu {
        return s.tap_gpu(f);
    }
    let _ = want;
    s.tap(f)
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
    let waiting = Arc::new(Waiting::default());
    let tap = sender.upgrade().map(|s| {
        let waiting = waiting.clone();
        let f: crate::sender::FrameTap =
            Arc::new(move |m: &Arc<MediaFrame>| waiting.push(m.clone()));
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
                let bits = color.lock_ok().bits;
                for e in events(&m, &want, picture, bits) {
                    stat(if matches!(e, InputEvent::Video(_)) {
                        Counted::Video
                    } else {
                        Counted::Audio
                    });
                    push(e);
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
    fn behind_the_oldest_picture_goes_and_its_sound_stays() {
        let frame = |n: i64| {
            Arc::new(MediaFrame {
                fourcc: Fourcc::Shq2,
                width: 16,
                height: 8,
                planes: Arc::new(vec![Plane {
                    width: 16,
                    height: 8,
                    data: vec![0; 128],
                }]),
                frame_rate: (30, 1),
                audio: crate::samples::Samples::share(vec![vec![n as f32; 4]]),
                sample_rate: 48_000,
                timecode: n,
                timestamp: n,
                ..Default::default()
            })
        };
        let w = Waiting::default();
        for n in 0..6 {
            w.push(frame(n));
        }
        let got: Vec<(i64, bool, f32)> = std::iter::from_fn(|| w.pop(Duration::ZERO))
            .map(|f| (f.timecode, f.width > 0, f.audio[0][0]))
            .collect();
        assert_eq!(
            got,
            [
                (0, false, 0.0),
                (1, false, 1.0),
                (2, true, 2.0),
                (3, true, 3.0),
                (4, true, 4.0),
                (5, true, 5.0)
            ],
            "the two oldest pictures dropped, their sound kept, in order"
        );
    }

    /// A block's account comes with it, all channels or some, and with the sound kept of a
    /// frame whose picture was dropped.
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
            #[cfg(feature = "gpu")]
            gpu: false,
        };
        for account in [None, Some(account)] {
            let m = MediaFrame {
                audio: crate::samples::Samples::share(vec![vec![0.5; 96]; 2]),
                account,
                ..Default::default()
            };
            let kept = crate::sender::audio_part(&m).unwrap();
            for (m, channels) in [(&m, None), (&m, Some(vec![1])), (&*kept, None)] {
                let ev = events(m, &want(channels), false, 8);
                let [InputEvent::Audio(a)] = &ev[..] else {
                    panic!("one block of sound");
                };
                assert_eq!(a.account, account);
                assert_eq!(a.trip, Some(Trip::HERE));
            }
        }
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
