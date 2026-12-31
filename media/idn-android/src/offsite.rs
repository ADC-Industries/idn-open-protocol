//! Off-site viewing (stage A6a; idn-link.md §L.4.7): a device in its site by the link
//! alone (joined by token, no trust connection on this network) receives its feed from the
//! Site Manager's gateway, on its own link's `site.media` stream, by the same
//! `HOST (name)` it has on the LAN. The gateway sends H.264 (an NDI|HX source's pictures
//! as they came) and sound as samples: nothing is decoded here but by MediaCodec.
//!
//! One session for the device, open while a feed needs it (and a little after, so a
//! quick change of feed keeps it); reconnected with a back-off of 1 s doubling to 60 s.
//! The player takes what it hands on as it takes an input's events.

use idn_common::sync::LockOk as _;
use idn_link::direct::{Direct, asker};
use idn_link::machine::client::LinkClient;
use idn_link::stream::Class;
use idn_open_protocol::input::{
    AudioHeader, AudioIn, CompressedVideo, ConnectionState, InputEvent, InputStats, VideoHeader,
};
use idn_open_protocol::link::site_media::{
    Ask, CatalogueEntry, Reconnect, Viewer, ViewerEvent, ViewerVideo,
};
use idn_open_protocol::link::{SITE_MEDIA, SiteConn};
use idn_open_protocol::secure::SecureConfig;
use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The bandwidth the hello offers, Mbit/s (the gateway keeps to its own limit).
const LIMIT_MBPS: f64 = 40.0;
/// The session stays this long after the last feed let go.
const LINGER: Duration = Duration::from_secs(10);

/// Events waiting for the player at most (it takes them every few ms).
const QUEUE: usize = 256;
/// A keyframe is asked for after a dropped picture at most this often.
const KEYFRAME_EVERY: Duration = Duration::from_secs(1);

/// The device's off-site viewing, on its link.
pub struct Offsite(Arc<Inner>);

struct Inner {
    link: LinkClient,
    /// Direct paths, made at the first one asked for.
    direct: std::sync::OnceLock<Arc<Direct>>,
    /// The site's certificates for `link/1` on a direct path (the slot's files).
    member: Mutex<Option<SecureConfig>>,
    /// The device is on its site's network now (its trust connection up).
    on_lan: AtomicBool,
    state: Mutex<State>,
    stop: AtomicBool,
    ids: AtomicU64,
}

#[derive(Default)]
struct State {
    /// The feed the session serves now (the newest watch).
    want: Option<Wanted>,
    /// The session's thread runs.
    running: bool,
}

#[derive(Clone)]
struct Wanted {
    id: u64,
    source: String,
    feed: Arc<Feed>,
}

#[derive(Default)]
struct Feed {
    events: Mutex<VecDeque<InputEvent>>,
    /// Attempts that failed since pictures last came.
    retries: AtomicUsize,
    /// Sessions that ended while this feed was wanted.
    reconnects: AtomicUsize,
    /// Pictures handed on.
    pictures: AtomicUsize,
    /// The source's own address at its site, as the far catalogue gives it: for a
    /// direct path (idn-link.md §L.4.6).
    addr: Mutex<Option<SocketAddr>>,
    /// What the site is asked to send it as: the largest picture, one picture in N.
    ask: Mutex<Ask>,
    /// The site answers that for this feed: its gateway said so, and the source doesn't
    /// cross as it came.
    asks: AtomicBool,
    /// A picture was dropped (the queue full) or the decoder starts again, and no keyframe
    /// asked for since.
    broken: AtomicBool,
}

impl Feed {
    fn push(&self, e: InputEvent) {
        let mut q = self.events.lock_ok();
        if q.len() >= QUEUE && matches!(q.pop_front(), Some(InputEvent::Compressed(_))) {
            self.broken.store(true, Ordering::Relaxed);
        }
        q.push_back(e);
    }

    /// Whether to ask for a keyframe now, the last one asked for at `asked`: a picture was
    /// dropped since. (The pictures after it are made from it: the decoder showed them broken
    /// until the source's next keyframe.)
    fn wants_keyframe(&self, asked: Option<Instant>, now: Instant) -> bool {
        asked.is_none_or(|t| now.duration_since(t) >= KEYFRAME_EVERY)
            && self.broken.swap(false, Ordering::Relaxed)
    }

    fn lost(&self, why: impl Into<String>) {
        self.push(InputEvent::State(ConnectionState::Lost(why.into())));
    }
}

/// One feed received off-site: its events as an input's. Dropped, the session lets the
/// source go.
pub struct Watch {
    id: u64,
    feed: Arc<Feed>,
    inner: Arc<Inner>,
}

impl Offsite {
    /// Off-site viewing on the device's `link`; nothing opens until a feed is watched.
    pub fn new(link: LinkClient) -> Arc<Offsite> {
        Arc::new(Offsite(Arc::new(Inner {
            link,
            direct: std::sync::OnceLock::new(),
            member: Mutex::new(None),
            on_lan: AtomicBool::new(false),
            state: Mutex::default(),
            stop: AtomicBool::new(false),
            ids: AtomicU64::new(1),
        })))
    }

    /// The device holds a site on its link (it can view off-site).
    pub fn linked(&self) -> bool {
        self.0.link.status().enrolled
    }

    /// Whether the device is on its site's network now (its trust connection up).
    pub fn set_on_lan(&self, on: bool) {
        self.0.on_lan.store(on, Ordering::Relaxed);
    }

    /// Feeds come off site: the device holds its site on the link and isn't on the site's
    /// network (no trust connection up).
    pub fn far(&self) -> bool {
        !self.0.on_lan.load(Ordering::Relaxed) && self.linked()
    }

    /// The site's certificates a direct path's `link/1` runs with (`None`: no direct
    /// paths).
    pub fn set_member(&self, secure: Option<SecureConfig>) {
        *self.0.member.lock_ok() = secure;
    }

    /// A direct path to the source at `to` (its own address at its site): the loopback
    /// port to receive it on and the certificates to receive it with; `None` without
    /// the site's certificates here, or no port.
    pub fn direct(&self, to: SocketAddr) -> Option<(SocketAddr, SecureConfig)> {
        let secure = self.0.member.lock_ok().clone()?;
        let link = self.0.link.clone();
        let d = self
            .0
            .direct
            .get_or_init(|| Direct::with(Some(asker(move || Ok(link.clone())))));
        match d.open(to) {
            Ok(port) => Some((port, secure)),
            Err(e) => {
                idn_open_protocol::log::log(&format!("off-site: a direct path to {to}: {e}"));
                None
            }
        }
    }

    /// Receives `source` (`HOST (name)`) from the site, in place of the feed watched
    /// before (which gets nothing more); asked for as `ask` from its first picture
    /// ([`Watch::ask`]).
    pub fn watch(&self, source: &str, ask: Ask) -> Watch {
        let id = self.0.ids.fetch_add(1, Ordering::Relaxed);
        let feed = Arc::new(Feed {
            ask: Mutex::new(ask),
            ..Default::default()
        });
        feed.push(InputEvent::State(ConnectionState::Connecting));
        let mut st = self.0.state.lock_ok();
        st.want = Some(Wanted {
            id,
            source: source.to_owned(),
            feed: feed.clone(),
        });
        if !st.running && !self.0.stop.load(Ordering::Relaxed) {
            let me = self.0.clone();
            match std::thread::Builder::new()
                .name("idn-offsite".into())
                .spawn(move || me.run())
            {
                Ok(_) => st.running = true,
                Err(e) => feed.lost(format!("off-site viewing: {e}")),
            }
        }
        Watch {
            id,
            feed,
            inner: self.0.clone(),
        }
    }
}

impl Drop for Offsite {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Relaxed);
    }
}

impl Watch {
    /// The next event, if one is waiting.
    pub fn try_recv(&self) -> Option<InputEvent> {
        self.feed.events.lock_ok().pop_front()
    }

    /// The site asked for the feed no larger than `size` and with one picture in
    /// `every`; `None`: as it is (idn-link.md §L.4.7, `want`).
    pub fn ask(&self, size: Option<(u32, u32)>, every: Option<u32>) {
        *self.feed.ask.lock_ok() = (size, every);
    }

    /// A keyframe asked for: the decoder starts again.
    pub fn ask_keyframe(&self) {
        self.feed.broken.store(true, Ordering::Relaxed);
    }

    /// The site answers [`ask`](Self::ask) for this feed (known once its session is up;
    /// not for a source that crosses as it came).
    pub fn asks(&self) -> bool {
        self.feed.asks.load(Ordering::Relaxed)
    }

    /// The source's own address at its site, once the far catalogue gave it.
    pub fn addr(&self) -> Option<SocketAddr> {
        *self.feed.addr.lock_ok()
    }

    /// Figures as an input's: attempts, reconnects, the path (`link`).
    pub fn stats(&self) -> InputStats {
        let mut s = InputStats {
            retries: self.feed.retries.load(Ordering::Relaxed),
            reconnects: self.feed.reconnects.load(Ordering::Relaxed),
            // (The machine link: mutual TLS with the site's certificates.)
            encrypted: true,
            site_trust: true,
            ..Default::default()
        };
        s.via
            .insert("link".into(), self.feed.pictures.load(Ordering::Relaxed));
        s
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut st = self.inner.state.lock_ok();
        if st.want.as_ref().is_some_and(|w| w.id == self.id) {
            st.want = None;
        }
    }
}

impl Inner {
    fn wanted(&self) -> Option<Wanted> {
        self.state.lock_ok().want.clone()
    }

    /// The session's thread: connected while a feed is wanted, then ends.
    fn run(self: Arc<Self>) {
        let mut reconnect = Reconnect::new(Duration::from_secs(1));
        loop {
            let Some(w) = self.wanted() else {
                // (Under the lock: a watch meanwhile finds it running, or starts another.)
                let mut st = self.state.lock_ok();
                if st.want.is_none() || self.stop.load(Ordering::Relaxed) {
                    st.running = false;
                    return;
                }
                continue;
            };
            if self.stop.load(Ordering::Relaxed) {
                self.state.lock_ok().running = false;
                return;
            }
            let started = Instant::now();
            let r = self.session();
            let held = started.elapsed();
            let why = match r {
                // Let go: nobody wants a feed.
                Ok(None) => continue,
                Ok(Some(why)) => {
                    if let Some(w) = self.wanted() {
                        w.feed.reconnects.fetch_add(1, Ordering::Relaxed);
                    }
                    why
                }
                Err(e) => e,
            };
            idn_open_protocol::log::log(&format!("off-site: {why}"));
            let wait = reconnect.after(held);
            if let Some(now) = self.wanted() {
                now.feed.retries.fetch_add(1, Ordering::Relaxed);
                now.feed.lost(why);
            }
            // The wait, cut short by a stop, or by another feed (tried at once).
            let until = Instant::now() + wait;
            while Instant::now() < until && !self.stop.load(Ordering::Relaxed) {
                if self.wanted().is_none_or(|n| n.id != w.id) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if let Some(n) = self.wanted() {
                n.feed.push(InputEvent::State(ConnectionState::Connecting));
            }
        }
    }

    /// One session: `Ok(None)` let go (no feed wanted), `Ok(Some(why))` it ran and ended,
    /// `Err(why)` it couldn't start.
    fn session(&self) -> Result<Option<String>, String> {
        if !self.link.status().connected {
            return Err("the link to the site is down".into());
        }
        let stream = idn_link::machine::client::runtime()
            .block_on(self.link.open_stream(SITE_MEDIA, Class::Normal))
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    "the site's media isn't on at the Site Manager".to_owned()
                }
                _ => format!("site media: {e}"),
            })?;
        // (The link vouches for the far end: the Site Manager, which hands it to its gateway.)
        let conn = SiteConn::over(
            stream,
            true,
            "the site".into(),
            String::new(),
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        );
        let v = Viewer::start(conn, LIMIT_MBPS).map_err(|e| format!("site media: {e}"))?;
        Ok(self.serve(&v))
    }

    /// Hands the wanted feed what the viewer gives, following the feed wanted, until the
    /// link ends (`Some(why)`) or no feed wants it for a while (`None`).
    fn serve(&self, v: &Viewer) -> Option<String> {
        // The watch and the source last asked for.
        let mut asked: Option<(u64, String)> = None;
        let mut idle: Option<Instant> = None;
        // When a keyframe was last asked for after a dropped picture.
        let mut keyframe_asked: Option<Instant> = None;
        // Sources the site said cross as they came: not to be asked for less.
        let mut fixed: std::collections::HashSet<String> = Default::default();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                v.close("the display stopped");
                return None;
            }
            let w = self.wanted();
            // What the feed wanted now is asked as: said with its subscription, and
            // again when it changes.
            if let Some(w) = &w {
                let (size, every) = *w.feed.ask.lock_ok();
                v.ask(size, every);
                if !fixed.contains(&w.source) {
                    w.feed.asks.store(v.asks(), Ordering::Relaxed);
                }
                let now = Instant::now();
                if w.feed.wants_keyframe(keyframe_asked, now) {
                    keyframe_asked = Some(now);
                    v.keyframe(&w.source);
                }
            }
            match &w {
                None => {
                    if asked.take().is_some() {
                        v.want(None);
                    }
                    if idle.get_or_insert_with(Instant::now).elapsed() >= LINGER {
                        v.close("no feed wants it");
                        return None;
                    }
                }
                Some(w) if asked.as_ref().is_none_or(|a| a.0 != w.id) => {
                    idle = None;
                    let same = asked.as_ref().is_some_and(|a| a.1 == w.source);
                    asked = Some((w.id, w.source.clone()));
                    v.want(Some(&w.source));
                    // The same source again (the feed set again): its decoder starts
                    // afresh, at a keyframe asked for now.
                    if same {
                        v.keyframe(&w.source);
                    }
                    let cat = v.catalogue();
                    if !cat.is_empty() && !cat.iter().any(|e| e.name == w.source) {
                        w.feed.lost(not_offered(&w.source));
                    }
                    note_addr(w, &cat);
                }
                Some(_) => idle = None,
            }
            let Some(ev) = v.next(Duration::from_millis(200)) else {
                continue;
            };
            let ev = match ev {
                ViewerEvent::Closed(why) => return Some(why),
                ev => ev,
            };
            let Some(w) = w else { continue };
            match ev {
                ViewerEvent::Catalogue(list) => {
                    if !list.iter().any(|e| e.name == w.source) {
                        w.feed.lost(not_offered(&w.source));
                    }
                    note_addr(&w, &list);
                }
                ViewerEvent::Refused { source, why } if source == w.source => {
                    w.feed.lost(format!("the site won't send it: {why}"));
                }
                ViewerEvent::Serving {
                    source,
                    fixed: as_it_came,
                    ..
                } => {
                    if as_it_came {
                        if source == w.source {
                            w.feed.asks.store(false, Ordering::Relaxed);
                        }
                        fixed.insert(source);
                    } else {
                        fixed.remove(&source);
                    }
                }
                ViewerEvent::Video(p) if p.source == w.source => {
                    w.feed.retries.store(0, Ordering::Relaxed);
                    w.feed.pictures.fetch_add(1, Ordering::Relaxed);
                    w.feed.push(compressed(p));
                }
                ViewerEvent::Audio { source, block } if source == w.source => {
                    w.feed.push(audio(block));
                }
                ViewerEvent::Meta { source, xml } if source == w.source => {
                    w.feed.push(InputEvent::Metadata { kind: 3, xml });
                }
                _ => {}
            }
        }
    }
}

/// The wanted source's address at its site, from the far catalogue.
fn note_addr(w: &Wanted, cat: &[CatalogueEntry]) {
    *w.feed.addr.lock_ok() = cat
        .iter()
        .find(|e| e.name == w.source)
        .and_then(|e| e.addr.as_deref()?.parse().ok());
}

fn not_offered(source: &str) -> String {
    format!("{source} isn't offered over the link (site media's groups)")
}

/// A picture as an input's compressed video: no `sync/1` across the link, so no moment
/// to show it at (as it comes).
fn compressed(p: ViewerVideo) -> InputEvent {
    InputEvent::Compressed(CompressedVideo {
        header: VideoHeader {
            fourcc: p.codec.fourcc(),
            width: p.width,
            height: p.height,
            frame_rate_n: p.fps.0,
            frame_rate_d: p.fps.1,
            aspect_ratio: if p.height > 0 {
                p.width as f32 / p.height as f32
            } else {
                0.0
            },
            field_id: 0,
            stream: 1,
            timecode: p.pts,
            timestamp: 0,
            metadata: None,
        },
        codec: p.codec,
        keyframe: p.keyframe,
        data: p.data,
        extra: p.extra,
        pts: p.pts,
        dts: p.pts,
        received: p.received,
        present_at: None,
        present_site_us: None,
    })
}

/// Sound as an input's: every channel of the source, in order (no channel metadata, so
/// the player picks as for a whole source).
fn audio(block: idn_open_protocol::api::AudioBlock) -> InputEvent {
    let samples = block.channels.first().map_or(0, |c| c.len()) as u32;
    InputEvent::Audio(AudioIn::new(
        AudioHeader {
            fourcc: AudioHeader::FOWT,
            samples,
            channels: block.channels.len() as u32,
            sample_rate: block.sample_rate,
            timecode: 0,
            timestamp: 0,
            metadata: None,
            account: None,
        },
        // (Each taken without a copy: nothing else holds a decoded block.)
        idn_open_protocol::api::Samples::into_vecs(block.channels),
        "link",
        Instant::now(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_open_protocol::api::AudioBlock;
    use idn_open_protocol::codec::Codec;

    #[test]
    fn a_picture_reads_as_compressed_video() {
        let e = compressed(ViewerVideo {
            source: "STUDIO (Cam)".into(),
            codec: Codec::Hevc,
            keyframe: true,
            width: 1920,
            height: 1080,
            fps: (30000, 1001),
            pts: 123,
            extra: vec![1],
            data: vec![2, 3],
            received: Instant::now(),
        });
        let InputEvent::Compressed(v) = e else {
            panic!("not compressed video")
        };
        assert_eq!(
            (v.codec, v.keyframe, v.header.width, v.header.height, v.pts),
            (Codec::Hevc, true, 1920, 1080, 123)
        );
        assert_eq!(v.header.fourcc, Codec::Hevc.fourcc());
        assert_eq!(
            (v.header.frame_rate_n, v.header.frame_rate_d),
            (30000, 1001)
        );
        assert!(v.present_at.is_none());
        assert_eq!(v.data, [2, 3]);
    }

    /// A picture dropped from a full queue asks for a keyframe, at most once a second; sound
    /// dropped doesn't.
    #[test]
    fn a_dropped_picture_asks_for_a_keyframe() {
        let picture = || {
            compressed(ViewerVideo {
                source: "STUDIO (Cam)".into(),
                codec: Codec::H264,
                keyframe: false,
                width: 1920,
                height: 1080,
                fps: (30, 1),
                pts: 0,
                extra: vec![],
                data: vec![],
                received: Instant::now(),
            })
        };
        let sound = || audio(AudioBlock::new(48_000, vec![vec![0.0; 480]; 2]));
        let feed = Feed::default();
        let t0 = Instant::now();
        feed.push(sound());
        for _ in 0..QUEUE - 1 {
            feed.push(picture());
        }
        assert!(!feed.wants_keyframe(None, t0), "none dropped");
        feed.push(picture());
        assert!(!feed.wants_keyframe(None, t0), "sound dropped");
        feed.push(sound());
        assert!(feed.wants_keyframe(None, t0));
        assert!(!feed.wants_keyframe(None, t0), "asked for already");
        // Another soon after: kept until it may be asked for again.
        feed.push(sound());
        assert!(!feed.wants_keyframe(Some(t0), t0));
        assert!(feed.wants_keyframe(Some(t0), t0 + KEYFRAME_EVERY));
    }

    /// Every channel comes, with no channel list: the player picks as for a whole source.
    #[test]
    fn sound_reads_as_a_whole_source() {
        let InputEvent::Audio(a) = audio(AudioBlock::new(48_000, vec![vec![0.0; 480]; 6])) else {
            panic!("not sound")
        };
        assert_eq!(
            (a.header.channels, a.header.samples, a.header.sample_rate),
            (6, 480, 48_000)
        );
        assert!(a.source_channels().is_none());
    }

    /// A watch with no site held: the link is down, said as the feed's loss; the newest
    /// watch is the one served, and dropping it lets go.
    #[test]
    fn a_watch_without_a_link_says_so() {
        let d = std::env::temp_dir().join(format!("idn-offsite-{}", std::process::id()));
        let link = LinkClient::start(idn_link::machine::client::LinkConfig {
            state_dir: d.clone(),
            name: "Lobby".into(),
            version: "0".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap();
        let o = Offsite::new(link.clone());
        assert!(!o.linked());
        let old = o.watch("STUDIO (Slides)", (None, None));
        let w = o.watch("STUDIO (Cam)", (None, None));
        let until = Instant::now() + Duration::from_secs(5);
        let mut lost = None;
        while lost.is_none() && Instant::now() < until {
            match w.try_recv() {
                Some(InputEvent::State(ConnectionState::Lost(why))) => lost = Some(why),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        }
        assert_eq!(lost.as_deref(), Some("the link to the site is down"));
        assert!(w.stats().retries >= 1);
        assert!(matches!(
            old.try_recv(),
            Some(InputEvent::State(ConnectionState::Connecting))
        ));
        // The newest watch let go: none is served (the older one isn't again).
        drop(w);
        assert!(o.0.wanted().is_none());
        drop(old);
        link.stop();
        let _ = std::fs::remove_dir_all(&d);
    }
}
