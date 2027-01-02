//! The site's media over the link (`site.media`, spec/extensions/idn-link.md §L.4.7): the
//! messages both ends send, made and read, and a [`Viewer`], a receive-only end for a
//! machine that only shows the site's sources (the Android display off-site,
//! idn-display.md §D.9). The Site Manager's gateway and `idn link connect` run the full
//! session (idn-ffmpeg's `sitelink`) on the same messages.
//!
//! ```no_run
//! # fn run(conn: idn_open_protocol::link::SiteConn) -> std::io::Result<()> {
//! use idn_open_protocol::link::site_media::{Viewer, ViewerEvent};
//! let v = Viewer::start(conn, 40.0)?;
//! v.want(Some("STUDIO (Camera 1)"));
//! while let Some(ev) = v.next(std::time::Duration::from_secs(1)) {
//!     if let ViewerEvent::Video(p) = ev {
//!         println!("{} bytes of {:?}", p.data.len(), p.codec);
//!     }
//! }
//! # Ok(()) }
//! ```

use super::{SiteConn, SiteRecv, SiteSend};
use crate::api::AudioBlock;
use crate::codec::{Codec, CodedAudio};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A picture: `V`, then the codec's FourCC, keyframe, size, frame rate, pts, the
/// parameter sets, the access unit.
pub const MSG_VIDEO: u8 = b'V';
/// Sound as 24-bit samples, one channel after another.
pub const MSG_AUDIO: u8 = b'A';
/// One Opus packet (20 ms, stereo, 48 kHz), to a side whose hello said `opus`.
pub const MSG_OPUS: u8 = b'O';
/// An AAC frame as the source sent it, to a side whose hello said `aac`.
pub const MSG_AAC: u8 = b'C';
/// Application metadata (XML) from the source; it rides the video stream.
pub const MSG_META: u8 = b'M';
/// The source's own time, then the message of a picture or a block of sound it is of, to a
/// side whose hello said `times`.
pub const MSG_TIMED: u8 = b'T';
/// The version a `hello` carries.
pub const VERSION: u32 = 1;
/// A refused subscription is asked for again after this.
pub const REFUSED_WAIT: Duration = Duration::from_secs(30);

/// The longest wait between sessions of the site's media that keep failing.
const RETRY_MOST: Duration = Duration::from_secs(60);
/// A session shorter than this counts as a failed attempt (no gateway: it closes at once).
const HELD: Duration = Duration::from_secs(10);
/// A session longer than this starts the waits again.
const HELD_LONG: Duration = Duration::from_secs(60);
/// The wait after a session that held a while.
const RETRY_SOON: Duration = Duration::from_secs(1);

/// When a lost session of the site's media is opened again, the same for every end that
/// opens one: waits that double up to a minute, each up to a quarter shorter at random
/// (the site's machines don't all come back in the same instant); about a second after a
/// session that held a while, though the waits still grow until one held for a minute.
#[derive(Debug, Clone)]
pub struct Reconnect(Backoff);

impl Reconnect {
    /// The first wait after a session that failed: `first`.
    pub fn new(first: Duration) -> Reconnect {
        Reconnect(Backoff::new(first, RETRY_MOST).jitter(0.25))
    }

    /// The wait before the next try, after a session that lasted `held` (zero: it never
    /// opened).
    pub fn after(&mut self, held: Duration) -> Duration {
        if held > HELD_LONG {
            self.0.reset();
        }
        let grown = self.0.next();
        if held < HELD {
            grown
        } else {
            Backoff::new(RETRY_SOON, RETRY_SOON).jitter(0.25).next()
        }
    }
}

/// A picture as it crossed (borrowed from its message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoMsg<'a> {
    /// H.264, HEVC or AV1.
    pub codec: Codec,
    /// A keyframe: decoding can start here.
    pub keyframe: bool,
    /// The picture's width in pixels.
    pub width: u32,
    /// The picture's height in pixels.
    pub height: u32,
    /// Frame rate, numerator and denominator.
    pub fps: (u32, u32),
    /// The sending end's time, 100 ns units.
    pub pts: i64,
    /// The parameter sets, as sent beside the access unit.
    pub extra: &'a [u8],
    /// The access unit, Annex B.
    pub data: &'a [u8],
}

/// `V`, codec, keyframe, width, height, frame rate, pts, the parameter sets, the access unit.
pub fn video_message(
    codec: Codec,
    key: bool,
    size: (usize, usize),
    fps: (u32, u32),
    pts: i64,
    extra: &[u8],
    data: &[u8],
) -> Vec<u8> {
    let mut m = Vec::with_capacity(34 + extra.len() + data.len());
    m.push(MSG_VIDEO);
    m.extend_from_slice(&codec.fourcc());
    m.push(key as u8);
    for x in [size.0 as u32, size.1 as u32, fps.0, fps.1] {
        m.extend_from_slice(&x.to_le_bytes());
    }
    m.extend_from_slice(&pts.to_le_bytes());
    m.extend_from_slice(&(extra.len() as u32).to_le_bytes());
    m.extend_from_slice(extra);
    m.extend_from_slice(data);
    m
}

/// A `V` message read; `None` if it is cut short or names no codec known here.
pub fn parse_video(m: &[u8]) -> Option<VideoMsg<'_>> {
    let u32_at = |i: usize| Some(u32::from_le_bytes(m.get(i..i + 4)?.try_into().ok()?));
    let codec = Codec::from_fourcc(m.get(1..5)?.try_into().ok()?)?;
    let keyframe = *m.get(5)? != 0;
    let (width, height) = (u32_at(6)?, u32_at(10)?);
    let fps = (u32_at(14)?, u32_at(18)?);
    let pts = i64::from_le_bytes(m.get(22..30)?.try_into().ok()?);
    // (Checked: a length from the wire must not overflow a 32-bit device's sizes.)
    let end = 34usize.checked_add(u32_at(30)? as usize)?;
    Some(VideoMsg {
        codec,
        keyframe,
        width,
        height,
        fps,
        pts,
        extra: m.get(34..end)?,
        data: m.get(end..)?,
    })
}

/// `A`, sample rate, channels, samples a channel, then the samples: 24-bit, planar.
pub fn audio_message(rate: u32, channels: &[Vec<f32>]) -> Vec<u8> {
    let n = channels.first().map_or(0, |c| c.len());
    let mut m = Vec::with_capacity(11 + channels.len() * n * 3);
    m.push(MSG_AUDIO);
    m.extend_from_slice(&rate.to_le_bytes());
    m.extend_from_slice(&(channels.len() as u16).to_le_bytes());
    m.extend_from_slice(&(n as u32).to_le_bytes());
    for c in channels {
        let c = &c[..n.min(c.len())];
        idn_common::pcm::write(idn_common::pcm::Pcm::I24, false, c, &mut m);
        // (A shorter channel padded, so the planes stay where the count says.)
        m.resize(m.len() + (n - c.len()) * 3, 0);
    }
    m
}

/// An `A` message read; `None` if it is cut short.
pub fn parse_audio(m: &[u8]) -> Option<AudioBlock> {
    let rate = u32::from_le_bytes(m.get(1..5)?.try_into().ok()?);
    let ch = u16::from_le_bytes(m.get(5..7)?.try_into().ok()?) as usize;
    let n = u32::from_le_bytes(m.get(7..11)?.try_into().ok()?) as usize;
    let plane = n.checked_mul(3)?;
    let body = m.get(11..11usize.checked_add(ch.checked_mul(plane)?)?)?;
    let channels = (0..ch)
        .map(|c| {
            let mut v = Vec::with_capacity(n);
            idn_common::pcm::read(
                idn_common::pcm::Pcm::I24,
                false,
                &body[c * plane..(c + 1) * plane],
                &mut v,
            );
            v
        })
        .collect();
    Some(AudioBlock::new(rate, channels))
}

/// `C`, sample rate, channels, samples a channel, the AudioSpecificConfig's length, the
/// config, then one raw AAC frame: an NDI|HX source's sound as it came.
pub fn aac_message(c: &CodedAudio) -> Vec<u8> {
    let mut m = Vec::with_capacity(15 + c.config.len() + c.data.len());
    m.push(MSG_AAC);
    m.extend_from_slice(&c.sample_rate.to_le_bytes());
    m.extend_from_slice(&(c.channels as u16).to_le_bytes());
    m.extend_from_slice(&c.samples.to_le_bytes());
    m.extend_from_slice(&(c.config.len() as u32).to_le_bytes());
    m.extend_from_slice(&c.config);
    m.extend_from_slice(&c.data);
    m
}

/// A `C` message read; `None` if it is cut short.
pub fn parse_aac(m: &[u8]) -> Option<CodedAudio> {
    let u32_at = |i: usize| Some(u32::from_le_bytes(m.get(i..i + 4)?.try_into().ok()?));
    let sample_rate = u32_at(1)?;
    let channels = u16::from_le_bytes(m.get(5..7)?.try_into().ok()?) as u32;
    let samples = u32_at(7)?;
    let end = 15usize.checked_add(u32_at(11)? as usize)?;
    Some(CodedAudio {
        config: m.get(15..end)?.to_vec(),
        data: m.get(end..)?.to_vec(),
        samples,
        channels,
        sample_rate,
    })
}

/// `O`, then one Opus packet.
pub fn opus_message(packet: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(1 + packet.len());
    m.push(MSG_OPUS);
    m.extend_from_slice(packet);
    m
}

/// `M`, then the source's metadata XML.
pub fn meta_message(xml: &str) -> Vec<u8> {
    let mut m = Vec::with_capacity(1 + xml.len());
    m.push(MSG_META);
    m.extend_from_slice(xml.as_bytes());
    m
}

/// When a source made a picture or the first sample of a block of sound, as the source
/// itself stamped it: both of one source on one clock, so what is between them is kept
/// across the link however long each took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceTime {
    /// The source's timestamp, 100 ns units.
    pub stamp: i64,
    /// The site clock it was taken on
    /// ([`clock_number`](crate::node::clock::clock_number)); 0: none that is known.
    pub clock: u64,
}

impl SourceTime {
    /// From a picture's or a block's header; `None` when the source gives no time.
    pub fn of(timestamp: i64, metadata: Option<&str>) -> Option<SourceTime> {
        idn_sound::counted::stamp_of(timestamp)?;
        Some(SourceTime {
            stamp: timestamp,
            clock: crate::node::clock::clock_number(metadata).unwrap_or(0),
        })
    }
}

/// The length of what goes before a message with its source's time.
const TIMED_HEAD: usize = 17;

/// `T`, the source's timestamp, its clock, then `message` (`V`, `A`, `O` or `C`) as it is.
pub fn timed_message(time: SourceTime, message: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(TIMED_HEAD + message.len());
    m.push(MSG_TIMED);
    m.extend_from_slice(&time.stamp.to_le_bytes());
    m.extend_from_slice(&time.clock.to_le_bytes());
    m.extend_from_slice(message);
    m
}

/// The time a message came with, and the message without it; one that has none, or whose
/// time is cut short, as it is.
pub fn parse_timed(m: &[u8]) -> (Option<SourceTime>, &[u8]) {
    let Some((head, message)) = m.split_first_chunk::<TIMED_HEAD>() else {
        return (None, m);
    };
    let [MSG_TIMED, time @ ..] = head else {
        return (None, m);
    };
    let (stamp, clock) = time.split_at(8);
    let word = |b: &[u8]| b.iter().rev().fold(0u64, |w, &x| (w << 8) | u64::from(x));
    let time = SourceTime {
        stamp: word(stamp) as i64,
        clock: word(clock),
    };
    (Some(time), message)
}

/// A source the far side offers, in its catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogueEntry {
    /// The full IDN name, `HOST (name)`.
    pub name: String,
    /// Its groups.
    #[serde(default)]
    pub groups: Vec<String>,
    /// The source's own address at its site (`IP:port`, for a direct path, §L.4.6).
    #[serde(default)]
    pub addr: Option<String>,
}

/// A message on the control stream (JSON, `t` its type).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Control {
    /// First, each way: what this side takes.
    Hello {
        /// [`VERSION`].
        #[serde(default)]
        version: u32,
        /// The link's bandwidth each way, Mbit/s.
        #[serde(default)]
        limit_mbps: f64,
        /// It decodes Opus sound (`O`).
        #[serde(default)]
        opus: bool,
        /// It takes AAC as it came (`C`).
        #[serde(default)]
        aac: bool,
        /// It answers `want`: a source it sends can be asked for smaller, or with fewer
        /// pictures.
        #[serde(default)]
        want: bool,
        /// It takes pictures and sound with the source's own time (`T`) and keeps what is
        /// between them.
        #[serde(default)]
        times: bool,
    },
    /// The sources this side offers (every 2 s when it changes).
    Catalogue {
        /// The sources.
        #[serde(default)]
        sources: Vec<CatalogueEntry>,
    },
    /// A far source wanted.
    Subscribe {
        /// Its full name.
        #[serde(default)]
        source: String,
    },
    /// A far source no longer wanted.
    Unsubscribe {
        /// Its full name.
        #[serde(default)]
        source: String,
    },
    /// A keyframe wanted (a decoder lost its place).
    Keyframe {
        /// Its full name.
        #[serde(default)]
        source: String,
    },
    /// The far receivers' tally, for the real source.
    Tally {
        /// Its full name.
        #[serde(default)]
        source: String,
        /// On program.
        #[serde(default)]
        program: bool,
        /// On preview.
        #[serde(default)]
        preview: bool,
    },
    /// Metadata from the far receivers, for the real source.
    Meta {
        /// Its full name.
        #[serde(default)]
        source: String,
        /// The XML.
        #[serde(default)]
        xml: String,
    },
    /// A subscription that can't be served (asked again after [`REFUSED_WAIT`]); from the
    /// side that subscribed, with `cant_decode`: what comes can't be decoded there (tried
    /// again as often).
    Refused {
        /// Its full name.
        #[serde(default)]
        source: String,
        /// Why.
        #[serde(default)]
        why: String,
        /// It is about the source this side gets, not one it was asked for (both sides may
        /// have one of the same name).
        #[serde(default)]
        cant_decode: bool,
    },
    /// A subscribed source wanted no larger than a size, or with one picture in N; to a
    /// side whose hello said `want`. It holds until the next one, or the subscription's
    /// end.
    Want {
        /// Its full name.
        #[serde(default)]
        source: String,
        /// The largest picture (width, height); none: as large as it is.
        #[serde(default)]
        size: Option<(u32, u32)>,
        /// One picture in this many ([`EVERY`]); none: every picture.
        #[serde(default)]
        every: Option<u32>,
        /// The most bits a sample of the video wanted (10: also pictures above 8 bits, in
        /// their own colours); none: 8, SDR.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bits: Option<u8>,
        /// The codecs it decodes ([`Codec::name`]), in those `bits` too (H.264 in 8); the far
        /// side takes the best it encodes. None: H.264 or whatever the far side is set to.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        codecs: Vec<String>,
    },
    /// The answer to a `want`: what the source is sent as from now on.
    Serving {
        /// Its full name.
        #[serde(default)]
        source: String,
        /// The largest picture sent (width, height); none: as large as it is.
        #[serde(default)]
        size: Option<(u32, u32)>,
        /// One picture in this many is sent; none: every picture.
        #[serde(default)]
        every: Option<u32>,
        /// The source crosses as it came (compressed at its origin): neither its size
        /// nor its pictures can be changed, and `size` and `every` are none.
        #[serde(default)]
        fixed: bool,
    },
}

/// One picture in this many, at least and at most, in a `want`.
pub const EVERY: std::ops::RangeInclusive<u32> = 2..=600;
/// The smallest side of a `want`'s size.
pub const MIN_SIDE: u32 = 16;

/// What a source is wanted as: the largest picture, one picture in N.
pub type Ask = (Option<(u32, u32)>, Option<u32>);

/// A `want` as it is taken: a size of at least [`MIN_SIDE`] a side, one in N within
/// [`EVERY`] (one in one is every picture).
pub fn ask_taken(size: Option<(u32, u32)>, every: Option<u32>) -> Ask {
    (
        size.map(|(w, h)| (w.max(MIN_SIDE), h.max(MIN_SIDE))),
        every
            .filter(|&n| n >= *EVERY.start())
            .map(|n| n.min(*EVERY.end())),
    )
}

/// What a one-way media stream carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    /// Pictures (and the source's metadata).
    Video,
    /// Sound.
    Audio,
}

/// A media stream's first message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamHeader {
    /// The source's full name.
    pub source: String,
    /// What follows.
    pub kind: StreamKind,
}

// ---------------------------------------------------------------------------------------
// The viewer: receive only.

/// Pictures waiting for the reader at most: past it, pictures are dropped up to the next
/// keyframe (one is asked for).
const QUEUE_VIDEO: usize = 30;
/// Blocks of sound waiting at most: past it, the oldest go.
const QUEUE_AUDIO: usize = 50;
/// Other events waiting at most (catalogues, refusals): past it, the oldest go.
const QUEUE_OTHER: usize = 32;
/// How often the viewer looks at the link and at refusals due again.
const TICK: Duration = Duration::from_millis(250);

/// A picture from the far side, owned.
#[derive(Debug, Clone)]
pub struct ViewerVideo {
    /// The source's full name.
    pub source: String,
    /// H.264, HEVC or AV1.
    pub codec: Codec,
    /// A keyframe: decoding can start here.
    pub keyframe: bool,
    /// The picture's width in pixels.
    pub width: u32,
    /// The picture's height in pixels.
    pub height: u32,
    /// Frame rate, numerator and denominator.
    pub fps: (u32, u32),
    /// The sending end's time, 100 ns units (not this machine's clock, nor site time).
    pub pts: i64,
    /// The parameter sets as sent beside the access unit.
    pub extra: Vec<u8>,
    /// The access unit, Annex B; on a keyframe it carries the parameter sets in-band
    /// (put in from `extra` where the sender left them out).
    pub data: Vec<u8>,
    /// When it arrived here.
    pub received: Instant,
}

/// What a [`Viewer`] hands on, in order.
#[derive(Debug, Clone)]
pub enum ViewerEvent {
    /// The far side's catalogue, as it changed.
    Catalogue(Vec<CatalogueEntry>),
    /// A picture of the wanted source.
    Video(ViewerVideo),
    /// A block of the wanted source's sound: every channel it has.
    Audio {
        /// The source's full name.
        source: String,
        /// The samples.
        block: AudioBlock,
    },
    /// The wanted source's application metadata (XML).
    Meta {
        /// The source's full name.
        source: String,
        /// The XML.
        xml: String,
    },
    /// The far side won't send a source (asked again after [`REFUSED_WAIT`]).
    Refused {
        /// The source's full name.
        source: String,
        /// Why.
        why: String,
    },
    /// The far side's answer to [`Viewer::ask`]: what the source is sent as now.
    Serving {
        /// The source's full name.
        source: String,
        /// The largest picture sent; none: as large as it is.
        size: Option<(u32, u32)>,
        /// One picture in this many is sent; none: every picture.
        every: Option<u32>,
        /// The source crosses as it came: it can't be asked for less.
        fixed: bool,
    },
    /// The link ended, and why: the last event.
    Closed(String),
}

#[derive(Default)]
struct Queue {
    events: VecDeque<ViewerEvent>,
    video: usize,
    audio: usize,
}

#[derive(Default)]
struct Wants {
    catalogue: Vec<CatalogueEntry>,
    /// The source wanted, and the one asked for (once it is in the catalogue).
    wanted: Option<String>,
    subscribed: Option<String>,
    /// Refused sources: not asked for again before then.
    retry: HashMap<String, Instant>,
    /// What the wanted source is asked for, and whether the far side answers that (its
    /// hello).
    ask: Ask,
    far_wants: bool,
}

impl Wants {
    /// The subscription to send now, if one is due.
    fn due(&mut self) -> Vec<Control> {
        let Some(w) = self.wanted.clone() else {
            return Vec::new();
        };
        if self.subscribed.is_some()
            || !self.catalogue.iter().any(|e| e.name == w)
            || self.retry.get(&w).is_some_and(|t| Instant::now() < *t)
        {
            return Vec::new();
        }
        self.retry.remove(&w);
        self.subscribed = Some(w.clone());
        // A keyframe asked at once: a gateway that sends this source to another end
        // already is mid-GOP. What is asked of it goes before, so the first pictures
        // are already as asked.
        let mut msgs = vec![Control::Subscribe { source: w.clone() }];
        msgs.extend(self.want_now());
        msgs.push(Control::Keyframe { source: w });
        msgs
    }

    /// The `want` for the subscribed source, where the far side answers it and something
    /// is asked.
    fn want_now(&self) -> Option<Control> {
        let source = self.subscribed.clone()?;
        (self.far_wants && self.ask != (None, None)).then_some(Control::Want {
            source,
            size: self.ask.0,
            every: self.ask.1,
            // (Its pictures go to a decoder of the machine's own: H.264, 8 bits.)
            bits: None,
            codecs: Vec::new(),
        })
    }
}

struct Inner {
    conn: SiteConn,
    ctl: Mutex<Option<SiteSend>>,
    /// Held from deciding a change of subscription to sending it, so the changes go in
    /// the order decided (a Subscribe decided first could follow an
    /// Unsubscribe, and the far side sent a source nobody wanted until the link ended).
    order: Mutex<()>,
    wants: Mutex<Wants>,
    queue: Mutex<Queue>,
    ready: Condvar,
    ended: AtomicBool,
}

/// A receive-only end of a site link: it offers nothing, asks for one far source at a
/// time, and hands on its pictures as they came (no decoding) and its sound as samples.
/// Its threads read the link at once whatever the reader does: a slow reader loses
/// pictures up to the next keyframe, never holds the link up. Closed when dropped.
pub struct Viewer {
    inner: Arc<Inner>,
}

impl Viewer {
    /// Starts on `conn` (this end dialled it): the control stream opened, the `hello`
    /// sent (no Opus, no AAC: sound comes as samples; and without the source's times).
    /// `limit_mbps`: the bandwidth this end takes.
    pub fn start(conn: SiteConn, limit_mbps: f64) -> io::Result<Viewer> {
        let (send, mut recv) = conn.open_bi()?;
        let inner = Arc::new(Inner {
            conn,
            ctl: Mutex::new(Some(send)),
            order: Mutex::new(()),
            wants: Default::default(),
            queue: Default::default(),
            ready: Condvar::new(),
            ended: AtomicBool::new(false),
        });
        inner.send(&Control::Hello {
            version: VERSION,
            limit_mbps,
            opus: false,
            aac: false,
            want: false,
            times: false,
        });
        let viewer = Viewer {
            inner: inner.clone(),
        };
        // (Dropped on an error below: the link closes, and threads already started end.)
        let me = inner.clone();
        std::thread::Builder::new()
            .name("idn-site-view".into())
            .spawn(move || {
                while let Ok(Some(m)) = recv.recv() {
                    if let Ok(c) = serde_json::from_slice::<Control>(&m) {
                        me.control(c);
                    }
                }
                me.end("the far end went away");
            })?;
        let me = inner.clone();
        std::thread::Builder::new()
            .name("idn-site-view".into())
            .spawn(move || {
                while let Ok(r) = me.conn.accept_uni() {
                    let me = me.clone();
                    let started = std::thread::Builder::new()
                        .name("idn-site-view-rx".into())
                        .spawn(move || me.receive(r));
                    if started.is_err() {
                        break;
                    }
                }
                me.end("the link ended");
            })?;
        let me = inner;
        std::thread::Builder::new()
            .name("idn-site-view".into())
            .spawn(move || {
                while !me.ended.load(Ordering::Relaxed) {
                    if let Some(why) = me.conn.closed() {
                        me.end(&why);
                        break;
                    }
                    {
                        let _order = me.order.lock_ok();
                        let due = me.wants.lock_ok().due();
                        for c in due {
                            me.send(&c);
                        }
                    }
                    std::thread::sleep(TICK);
                }
            })?;
        Ok(viewer)
    }

    /// The far source to receive (its full name), or none: the one before let go. Asked
    /// for once the far catalogue has it, with a keyframe.
    pub fn want(&self, source: Option<&str>) {
        let _order = self.inner.order.lock_ok();
        let mut w = self.inner.wants.lock_ok();
        let new = source.map(str::to_owned);
        if w.wanted == new {
            return;
        }
        let mut msgs = Vec::new();
        if let Some(old) = w.subscribed.take() {
            msgs.push(Control::Unsubscribe { source: old });
        }
        w.wanted = new;
        msgs.extend(w.due());
        drop(w);
        // What's queued of the old source goes now.
        self.inner.keep_only(source);
        for m in msgs {
            self.inner.send(&m);
        }
    }

    /// Asks the far side for the wanted source no larger than `size` (width, height) and
    /// with one picture in `every` ([`EVERY`]); `None`: as it is. It holds for whatever
    /// source is wanted, until changed. Only a far side whose hello said so answers
    /// ([`asks`](Self::asks)); its answer is [`ViewerEvent::Serving`], and the pictures
    /// say their own size and rate.
    pub fn ask(&self, size: Option<(u32, u32)>, every: Option<u32>) {
        let _order = self.inner.order.lock_ok();
        let msg = {
            let mut w = self.inner.wants.lock_ok();
            let new = ask_taken(size, every);
            if w.ask == new {
                return;
            }
            w.ask = new;
            // (Back to "as it is": said too, with nothing in it.)
            w.subscribed
                .clone()
                .filter(|_| w.far_wants)
                .map(|source| Control::Want {
                    source,
                    size: new.0,
                    every: new.1,
                    bits: None,
                    codecs: Vec::new(),
                })
        };
        if let Some(m) = msg {
            self.inner.send(&m);
        }
    }

    /// The far side answers [`ask`](Self::ask) (known once its hello came).
    pub fn asks(&self) -> bool {
        self.inner.wants.lock_ok().far_wants
    }

    /// Tells the real source this end's tally for it.
    pub fn tally(&self, source: &str, program: bool, preview: bool) {
        self.inner.send(&Control::Tally {
            source: source.to_owned(),
            program,
            preview,
        });
    }

    /// Asks the far side for a keyframe of `source` (a decoder starting again).
    pub fn keyframe(&self, source: &str) {
        self.inner.send(&Control::Keyframe {
            source: source.to_owned(),
        });
    }

    /// The far side's catalogue as last sent.
    pub fn catalogue(&self) -> Vec<CatalogueEntry> {
        self.inner.wants.lock_ok().catalogue.clone()
    }

    /// The next event, waiting at most `wait`.
    pub fn next(&self, wait: Duration) -> Option<ViewerEvent> {
        let i = &self.inner;
        let mut q = i.queue.lock_ok();
        if q.events.is_empty() {
            q = i
                .ready
                .wait_timeout(q, wait)
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        let ev = q.events.pop_front()?;
        match &ev {
            ViewerEvent::Video(_) => q.video -= 1,
            ViewerEvent::Audio { .. } => q.audio -= 1,
            _ => {}
        }
        Some(ev)
    }

    /// Why the link ended, once it has.
    pub fn closed(&self) -> Option<String> {
        self.inner.conn.closed()
    }

    /// Ends the link, telling the far side why.
    pub fn close(&self, why: &str) {
        self.inner.end(why);
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.inner.end("the viewer stopped");
    }
}

impl Inner {
    fn send(&self, c: &Control) {
        let Ok(b) = serde_json::to_vec(c) else { return };
        let failed = self
            .ctl
            .lock_ok()
            .as_mut()
            .is_some_and(|s| s.send(&b).is_err());
        if failed {
            self.end("the control stream failed");
        }
    }

    /// The link ends (once): closed, and the reader told.
    fn end(&self, why: &str) {
        if self.ended.swap(true, Ordering::Relaxed) {
            return;
        }
        self.conn.close(why);
        self.push(ViewerEvent::Closed(why.to_owned()));
    }

    fn control(&self, c: Control) {
        match c {
            Control::Hello { want, .. } => {
                let _order = self.order.lock_ok();
                let msg = {
                    let mut w = self.wants.lock_ok();
                    w.far_wants = want;
                    w.want_now()
                };
                if let Some(m) = msg {
                    self.send(&m);
                }
            }
            Control::Serving {
                source,
                size,
                every,
                fixed,
            } => {
                self.push(ViewerEvent::Serving {
                    source,
                    size,
                    every,
                    fixed,
                });
            }
            Control::Catalogue { sources } => {
                let _order = self.order.lock_ok();
                let mut msgs = Vec::new();
                {
                    let mut w = self.wants.lock_ok();
                    w.catalogue = sources.clone();
                    // Gone from the catalogue: let go (asked again if it comes back).
                    if let Some(s) = w.subscribed.clone()
                        && !sources.iter().any(|e| e.name == s)
                    {
                        w.subscribed = None;
                        msgs.push(Control::Unsubscribe { source: s });
                    }
                    msgs.extend(w.due());
                }
                self.push(ViewerEvent::Catalogue(sources));
                for m in msgs {
                    self.send(&m);
                }
            }
            Control::Refused { source, why, .. } => {
                {
                    let mut w = self.wants.lock_ok();
                    if w.subscribed.as_deref() == Some(source.as_str()) {
                        w.subscribed = None;
                    }
                    w.retry
                        .insert(source.clone(), Instant::now() + REFUSED_WAIT);
                }
                crate::log::log(&format!(
                    "site media: {} won't send {source}: {why}",
                    self.conn.peer_name
                ));
                self.push(ViewerEvent::Refused { source, why });
            }
            // This end offers nothing.
            Control::Subscribe { source } => self.send(&Control::Refused {
                source,
                why: "this end sends nothing".into(),
                cant_decode: false,
            }),
            _ => {}
        }
    }

    fn wanted_is(&self, source: &str) -> bool {
        self.wants.lock_ok().wanted.as_deref() == Some(source)
    }

    /// One source's pictures or sound, as they come.
    fn receive(&self, mut r: SiteRecv) {
        let Ok(Some(h)) = r.recv() else { return };
        let Ok(h) = serde_json::from_slice::<StreamHeader>(&h) else {
            return;
        };
        let source = h.source;
        // Dropping pictures until a keyframe (the reader fell behind).
        let mut skipping = false;
        // A keyframe that found no room either: another is asked for once there is room,
        // not left to the encoder's next periodic one.
        let mut ask_on_room = false;
        while let Ok(Some(m)) = r.recv() {
            if !self.wanted_is(&source) {
                continue;
            }
            match m.first().copied() {
                Some(MSG_VIDEO) => {
                    let Some(v) = parse_video(&m) else { continue };
                    if skipping && !v.keyframe {
                        if ask_on_room && self.queue.lock_ok().video < QUEUE_VIDEO {
                            ask_on_room = false;
                            self.send(&Control::Keyframe {
                                source: source.clone(),
                            });
                        }
                        continue;
                    }
                    if self.push(ViewerEvent::Video(owned(&source, &v))) {
                        skipping = false;
                        ask_on_room = false;
                    } else if !skipping {
                        skipping = true;
                        self.send(&Control::Keyframe {
                            source: source.clone(),
                        });
                    } else {
                        ask_on_room = true;
                    }
                }
                Some(MSG_AUDIO) => {
                    if let Some(block) = parse_audio(&m) {
                        self.push(ViewerEvent::Audio {
                            source: source.clone(),
                            block,
                        });
                    }
                }
                Some(MSG_META) => {
                    self.push(ViewerEvent::Meta {
                        source: source.clone(),
                        xml: String::from_utf8_lossy(&m[1..]).into_owned(),
                    });
                }
                // `O` and `C` only go to an end whose hello asked for them.
                _ => {}
            }
        }
    }

    /// Queued for the reader; `false`: a picture with no room (dropped).
    fn push(&self, ev: ViewerEvent) -> bool {
        let mut q = self.queue.lock_ok();
        match &ev {
            ViewerEvent::Video(_) => {
                if q.video >= QUEUE_VIDEO {
                    return false;
                }
                q.video += 1;
            }
            ViewerEvent::Audio { .. } => {
                if q.audio >= QUEUE_AUDIO
                    && let Some(i) = q
                        .events
                        .iter()
                        .position(|e| matches!(e, ViewerEvent::Audio { .. }))
                {
                    q.events.remove(i);
                    q.audio -= 1;
                }
                q.audio += 1;
            }
            _ => {
                if q.events.len() - q.video - q.audio >= QUEUE_OTHER
                    && let Some(i) = q.events.iter().position(|e| {
                        !matches!(e, ViewerEvent::Video(_) | ViewerEvent::Audio { .. })
                    })
                {
                    q.events.remove(i);
                }
            }
        }
        q.events.push_back(ev);
        self.ready.notify_one();
        true
    }

    /// Media of sources other than `source` taken out of the queue.
    fn keep_only(&self, source: Option<&str>) {
        let mut q = self.queue.lock_ok();
        q.events.retain(|e| match e {
            ViewerEvent::Video(v) => Some(v.source.as_str()) == source,
            ViewerEvent::Audio { source: s, .. } | ViewerEvent::Meta { source: s, .. } => {
                Some(s.as_str()) == source
            }
            _ => true,
        });
        q.video = q
            .events
            .iter()
            .filter(|e| matches!(e, ViewerEvent::Video(_)))
            .count();
        q.audio = q
            .events
            .iter()
            .filter(|e| matches!(e, ViewerEvent::Audio { .. }))
            .count();
    }
}

/// A picture as handed on: its parameter sets in-band on a keyframe (the gateway's
/// encoder is expected to put them there; `extra` covers one that doesn't).
fn owned(source: &str, v: &VideoMsg<'_>) -> ViewerVideo {
    let data = match v.codec {
        Codec::H264 | Codec::Hevc if v.keyframe => {
            crate::hx::with_parameter_sets(v.data, v.extra, v.codec == Codec::Hevc)
        }
        _ => v.data.to_vec(),
    };
    ViewerVideo {
        source: source.to_owned(),
        codec: v.codec,
        keyframe: v.keyframe,
        width: v.width,
        height: v.height,
        fps: v.fps,
        pts: v.pts,
        extra: v.extra.to_vec(),
        data,
        received: Instant::now(),
    }
}

#[cfg(test)]
mod tests;
