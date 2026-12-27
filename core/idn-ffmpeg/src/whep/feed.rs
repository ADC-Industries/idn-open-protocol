//! A source watched: received once, its pictures and sound encoded once, and given to
//! everyone watching it.

use super::*;
use crate::opus_feed::OpusFeed;
use idn_open_protocol::codec::{Codec, bitrate_for};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};

/// The feed for `source` with `viewer` among its viewers, started if no one watches it
/// yet. The viewer is added under the feeds' lock: the pass that lets idle feeds go holds
/// it, so it can't stop the feed between the two (a viewer given a feed
/// just let go got its answer and then nothing). A new one over [`MAX_FEEDS`]: refused.
/// Its thread can't be started: an error, and no feed is left behind.
pub(super) fn feed_for(
    st: &Arc<State>,
    source: &str,
    viewer: SyncSender<Wake>,
    peer: IpAddr,
) -> io::Result<Arc<Feed>> {
    feed_in(&mut st.feeds.lock_ok(), source, viewer, peer, |f| {
        let (st, f, name) = (st.clone(), f.clone(), source.to_owned());
        std::thread::Builder::new()
            .name("idn-whep-feed".into())
            .spawn(move || {
                if let Err(e) = run_feed(&st, &name, &f) {
                    log(&format!("{name}: {e}"));
                }
                f.stop.store(true, Ordering::Relaxed);
            })
            .map(drop)
    })
}

/// [`feed_for`] among `feeds` (locked by the caller), a new feed's thread started by
/// `start` for the viewer at `peer`: one that didn't start isn't added. (It was added first, and the failure was a
/// panic with the feeds locked.)
pub(super) fn feed_in(
    feeds: &mut HashMap<String, Arc<Feed>>,
    source: &str,
    viewer: SyncSender<Wake>,
    peer: IpAddr,
    start: impl FnOnce(&Arc<Feed>) -> io::Result<()>,
) -> io::Result<Arc<Feed>> {
    if let Some(f) = feeds
        .get(source)
        .filter(|f| !f.stop.load(Ordering::Relaxed))
    {
        f.viewers.lock_ok().push(viewer);
        *f.last_viewer.lock_ok() = Instant::now();
        return Ok(f.clone());
    }
    // The sources watched counted under the lock the new one is added under (
    // offers for new sources that came together all passed the count before).
    let live = feeds
        .values()
        .filter(|f| !f.stop.load(Ordering::Relaxed))
        .count();
    let by = address_key(peer);
    let its = feeds
        .values()
        .filter(|f| f.by == by && !f.stop.load(Ordering::Relaxed))
        .count();
    if live >= MAX_FEEDS || (its >= MAX_FEEDS_EACH && !by.is_loopback()) {
        return Err(io::Error::other("too many sources watched at once"));
    }
    let f = Arc::new(Feed {
        viewers: Mutex::new(vec![viewer]),
        keyframe: AtomicBool::new(true),
        stop: AtomicBool::new(false),
        last_viewer: Mutex::new(Instant::now()),
        by,
    });
    start(&f)?;
    feeds.insert(source.to_owned(), f.clone());
    Ok(f)
}

/// `m` to every viewer of `f` (a viewer's full queue skips it; one gone is let go).
fn fan_out(f: &Feed, m: Media) {
    f.viewers.lock_ok().retain(|v| {
        !matches!(
            v.try_send(Wake::Media(m.clone())),
            Err(TrySendError::Disconnected(_))
        )
    });
}

/// Whether `ev` is a picture or sound of the source.
fn is_media(ev: &InputEvent) -> bool {
    matches!(
        ev,
        InputEvent::Video(_)
            | InputEvent::Compressed(_)
            | InputEvent::Audio(_)
            | InputEvent::CompressedAudio(_)
    )
}

/// How long a source that required encryption is left out before it is asked again.
pub(super) const KEPT_OUT: Duration = Duration::from_secs(600);

impl State {
    /// Whether `name` refused this viewer for want of encryption, not long ago.
    pub(super) fn keeps_out(&self, name: &str) -> bool {
        let mut k = self.kept_out.lock_ok();
        k.retain(|_, at| at.elapsed() < KEPT_OUT);
        k.contains_key(name)
    }
}

/// Receives `name` and feeds its viewers until no one watches.
pub(super) fn run_feed(st: &State, feed: &str, f: &Feed) -> io::Result<()> {
    // A listening channel may name its channels (`|ch=N`); each such choice is a feed.
    let (name, first) = source_and_channel(feed);
    let listening = !st.cfg.listen.is_empty();
    let kbps = if listening {
        st.cfg.listen_kbps.unwrap_or(64)
    } else {
        128
    };
    let open = |pass_through: bool| {
        Input::open(InputConfig {
            discovery_server: st.cfg.discovery_server.clone(),
            secure: st.cfg.identity(),
            receiver_name: if listening {
                "listening on phones".into()
            } else {
                "browser viewing".into()
            },
            // Listening: the sources send no pictures (none received, none decoded).
            receive_video: !listening,
            queue: 4,
            // (Made Opus for the browser: lossless would only double the network's load.)
            lossless_audio: false,
            // The two channels it plays, not all of a desk's 32 or 64 sent and decoded.
            audio_channels: Some(vec![first as u16, first as u16 + 1]),
            // A source that sends H.264 (codec/1, NDI|HX) passes through as it comes, not
            // decoded and encoded again here; the others come as SpeedHQ and are encoded.
            codec: (pass_through && !listening).then(|| {
                let decoder: Arc<dyn idn_open_protocol::codec::DecoderFactory> = st.ff.clone();
                idn_open_protocol::codec::CodecInput {
                    prefer: vec![Codec::H264],
                    pass_through: true,
                    ..idn_open_protocol::codec::CodecInput::new(
                        decoder,
                        idn_open_protocol::codec::CodecUse::Prefer,
                    )
                }
            }),
            ..InputConfig::new(name)
        })
    };
    let mut input = open(true)?;
    // The source's own H.264 passed on; off once its pictures turn out to be in colours a
    // browser doesn't show right.
    let mut passing = true;
    let mut receiving = false;
    let t0 = Instant::now();
    let since = |w: Instant| w.duration_since(t0);
    let mut enc = crate::live::LiveEncoder::new(Codec::H264, &format!("view: {name}"));
    // Its sound (float, or an NDI|HX source's AAC) as stereo 48 kHz Opus, the one way
    // every program does it (opus_feed).
    let mut opus = OpusFeed::new(&format!("view: {name}"), first, kbps, OPUS_FRAME_MS);
    let mbps = st.cfg.mbps_1080p.unwrap_or(4.0);
    let mut sent_audio_samples: u64 = 0;
    while !f.stop.load(Ordering::Relaxed) {
        let Some(ev) = input.recv(Duration::from_millis(200)) else {
            continue;
        };
        if !receiving && is_media(&ev) {
            receiving = true;
            log(&format!("{name}: receiving"));
        }
        match ev {
            // A source that requires encryption, and no identity to receive it with: it
            // isn't shown (it was listed, and a watcher was answered as if it came).
            InputEvent::Error(e)
                if st.cfg.identity().is_none()
                    && e.contains(idn_open_protocol::secure::REQUIRES) =>
            {
                st.kept_out
                    .lock_ok()
                    .insert(name.to_owned(), Instant::now());
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "it requires encryption: not shown (--password, or --share-secured)",
                ));
            }
            InputEvent::Video(v) => {
                let p = &v.picture;
                let wall = Instant::now();
                let pts = since(wall).as_nanos() as i64 / 100;
                let force = f.keyframe.swap(false, Ordering::Relaxed);
                let pic = crate::live::LivePicture {
                    planes: &p.planes,
                    layout: p.fourcc,
                    width: p.width,
                    height: p.height,
                    fps: (v.header.frame_rate_n, v.header.frame_rate_d),
                    color: v.rgb,
                };
                let out = enc.encode(
                    &st.ff,
                    &pic,
                    |(w, h)| bitrate_for(mbps, w, h, MIN_BITRATE),
                    pts,
                    force,
                )?;
                // Its memory back to the decoder for the next picture.
                v.picture.recycle();
                for e in out.into_iter().flatten() {
                    fan_out(
                        f,
                        Media::Video {
                            data: crate::h264::with_params(e).into(),
                            t: MediaTime::from_90khz((since(wall).as_micros() * 9 / 100) as u64),
                            wall,
                        },
                    );
                }
            }
            // The source's own H.264 in other colours (BT.601, HDR): taken as pictures
            // instead from here on, converted and encoded here. (An NDI|HX source has only
            // its H.264: it still comes so, and goes on as it is below.)
            InputEvent::Compressed(c)
                if passing
                    && c.codec == Codec::H264
                    && !plain_colour(c.header.metadata.as_deref()) =>
            {
                passing = false;
                log(&format!("{name}: not BT.709 SDR: converted for browsers"));
                input = open(false)?;
                f.keyframe.store(true, Ordering::Relaxed);
            }
            // H.264 from the source (codec/1, NDI|HX): as it came, its parameter sets in
            // band on keyframes (keyframe requests can't reach it; its own interval).
            InputEvent::Compressed(c) if c.codec == Codec::H264 => {
                let wall = Instant::now();
                let data = crate::h264::with_params(idn_open_protocol::codec::Encoded {
                    data: c.data,
                    keyframe: c.keyframe,
                    extra: c.extra,
                    pts: None,
                });
                fan_out(
                    f,
                    Media::Video {
                        data: data.into(),
                        t: MediaTime::from_90khz((since(wall).as_micros() * 9 / 100) as u64),
                        wall,
                    },
                );
            }
            ev @ (InputEvent::Audio(_) | InputEvent::CompressedAudio(_)) => {
                let ch = opus.sound(&ev)?;
                let packet_samples = u64::from(opus.frame_ms()) * 48;
                for pkt in opus.encode(&ch)? {
                    let wall = Instant::now();
                    fan_out(
                        f,
                        Media::Audio {
                            data: pkt.into(),
                            t: MediaTime::new(
                                sent_audio_samples,
                                str0m::media::Frequency::FORTY_EIGHT_KHZ,
                            ),
                            wall,
                        },
                    );
                    sent_audio_samples += packet_samples;
                }
            }
            _ => {}
        }
        if !f.viewers.lock_ok().is_empty() {
            *f.last_viewer.lock_ok() = Instant::now();
        }
    }
    Ok(())
}

/// Whether a picture's metadata says BT.709 SDR, or nothing (which means the same).
pub(super) fn plain_colour(metadata: Option<&str>) -> bool {
    let mut c = idn_open_protocol::ext::ColorInfo::default();
    c.apply_frame_metadata(metadata);
    c.ndi_color_info().is_none()
}

/// The least a viewer's picture is sent at, bits a second.
const MIN_BITRATE: u64 = 800_000;

/// Opus packets' length, ms (48 samples a millisecond at 48 kHz).
const OPUS_FRAME_MS: u32 = 20;
