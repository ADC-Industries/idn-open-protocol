//! Direct sources at a remote end (idn-link.md §L.4.6): a far source taken straight from
//! the machine that has it, through a hole punched between the two machines by their IDN
//! Nodes, at full quality, and offered here as usual; the link's compressed copy when no
//! path can be made, or the link's limit is under [`LinkSettings::direct_mbps`].
//!
//! The source's own `link/1` crosses the path end to end (the site's certificates); this
//! end receives it like any IDN receiver and feeds the source's output here, so every
//! receiver here (NDI programs too) gets it as before.

use super::choice::{is_deep, own_colours};
use super::media::dated;
use super::times::{At, Placed, SoundCount, Times};
use super::*;
use idn_open_protocol::shq::Fourcc;

/// A remote end's default: sources go direct when the link's limit is at least this many
/// Mbit/s (a 1080p60 source at full quality is about 100–150).
pub const DIRECT_MBPS: f64 = 100.0;
/// A direct feed with no picture or sound in this long failed: the link's copy instead.
const FIRST_MEDIA: Duration = Duration::from_secs(8);
/// A direct feed silent this long while running failed (the path lost).
const SILENT: Duration = Duration::from_secs(5);
/// After a failed direct feed, the link's copy is used this long before trying again.
const DIRECT_RETRY: Duration = Duration::from_secs(300);

/// A direct feed under way.
#[derive(Clone, Default)]
pub(super) struct Direct {
    /// Stops it; set by the feed itself when it ends.
    pub stop: Arc<AtomicBool>,
    /// Pictures or sound came.
    pub ready: Arc<AtomicBool>,
    /// The link's copy isn't asked for (any more): what comes goes into the output once the
    /// copy's last stream has ended. Until then it is held back: two feeds would mix.
    pub alone: Arc<AtomicBool>,
}

/// How a source's last direct feed failed.
#[derive(Debug, Default)]
pub(super) struct Failed {
    pub at: Option<Instant>,
    /// It is an H.264/HEVC source, which crosses the link as it is.
    pub coded: bool,
}

impl Failed {
    /// Whether a direct feed may be tried (again); `subscribed`: the link's copy is coming
    /// in, and a source it carries as it is gains nothing by a try beside it. (While
    /// anyone watched, it was never tried again.)
    pub fn over(&self, subscribed: bool, now: Instant) -> bool {
        !(subscribed && self.coded)
            && self
                .at
                .is_none_or(|t| now.saturating_duration_since(t) > DIRECT_RETRY)
    }
}

impl Session {
    /// Whether this end takes far sources directly now.
    pub(super) fn direct_wanted(&self) -> bool {
        self.settings
            .direct_mbps
            .is_some_and(|m| self.settings.limit_mbps >= m)
    }

    /// Starts feeding `o`'s output with the far source `name` at `to`, straight from its
    /// machine. One that ends failed marks `o.direct_failed` (the link's copy is asked for
    /// at the next turn, or goes on).
    pub(super) fn start_direct(&self, name: &str, to: SocketAddr, o: &Offer) -> Direct {
        let done = Direct::default();
        done.alone.store(!o.subscribed, Ordering::Relaxed);
        let (output, failed, flag) = (o.output.clone(), o.direct_failed.clone(), done.clone());
        let receiving = o.receiving.clone();
        let (settings, here) = (self.settings.clone(), name.to_owned());
        let spawned = std::thread::Builder::new()
            .name("idn-link-direct".into())
            .spawn(move || {
                match feed(&settings, &here, to, &output, &flag, &receiving) {
                    Ok(()) => log(&format!("{here}: direct feed ended")),
                    Err(e) => {
                        log(&format!("{here}: direct: {e}; the link's copy instead"));
                        *failed.lock_ok() = Failed {
                            at: Some(Instant::now()),
                            coded: e.kind() == io::ErrorKind::Unsupported,
                        };
                    }
                }
                // (The output let go of first: the source may be waiting to be offered anew.)
                drop(output);
                flag.stop.store(true, Ordering::Relaxed);
            });
        if let Err(e) = spawned {
            log(&format!("{name}: direct: {e}"));
            o.direct_failed.lock_ok().at = Some(Instant::now());
            done.stop.store(true, Ordering::Relaxed);
        } else {
            log(&format!("{name}: direct from its machine"));
        }
        done
    }
}

/// The source's name in its message `xml`, when it is another than `name`.
pub(super) fn is_another(xml: &str, name: &str) -> Option<String> {
    idn_open_protocol::xml::parse(xml)
        .filter(|e| e.name == "ndi_identify")?
        .attr("name")
        .filter(|n| !n.eq_ignore_ascii_case(name))
        .map(str::to_owned)
}

/// The far source `name` at `to`, through this machine's IDN Node's direct path, into
/// `output` until `with` stops it; an error when it can't be had (no path, nothing came, the
/// path lost, another source at that address). `receiving`: the link's streams of it.
fn feed(
    settings: &LinkSettings,
    name: &str,
    to: SocketAddr,
    output: &Output,
    with: &Direct,
    receiving: &AtomicUsize,
) -> io::Result<()> {
    let at = node_path(to)?;
    // (`precise`: with more than 8 bits, asked for once the source turns out to have them.)
    let from = |precise: bool| {
        Input::open(InputConfig {
            secure: Some(settings.secure.clone()),
            receiver_name: "site link".into(),
            queue: 4,
            precise,
            ..InputConfig::new(&at.to_string())
        })
    };
    let mut input = from(false)?;
    let mut precise = false;
    // The bits a sample the output says its pictures have.
    let mut bits = output.color_info().bits;
    let started = Instant::now();
    let mut last: Option<Instant> = None;
    let mut alone = false;
    // The source's own times, for its pictures and its sound alike. (Its own: this way is
    // quicker than the link's copy.)
    let mut times = Times::default();
    let mut count = SoundCount::default();
    let mut placed = |timestamp: i64, metadata: Option<&str>, came: Instant| -> Option<Placed> {
        let t = SourceTime::of(timestamp, metadata)?;
        let ours = idn_open_protocol::node::clock::is_our_clock(t.clock);
        Some(times.place(&settings.times, t, ours, At::ago(came.elapsed())))
    };
    while !with.stop.load(Ordering::Relaxed) {
        let silent = match last {
            None => started.elapsed() > FIRST_MEDIA,
            Some(t) => t.elapsed() > SILENT,
        };
        if silent {
            let why = node_error(to).unwrap_or_else(|| "nothing came".into());
            return Err(io::Error::new(io::ErrorKind::TimedOut, why));
        }
        let Some(ev) = input.recv(Duration::from_millis(200)) else {
            continue;
        };
        alone =
            alone || (with.alone.load(Ordering::Relaxed) && receiving.load(Ordering::Relaxed) == 0);
        match ev {
            InputEvent::Metadata { kind: 1, xml } => {
                if let Some(n) = is_another(&xml, name) {
                    return Err(io::Error::other(format!("another source ({n}) is at {to}")));
                }
            }
            InputEvent::Video(_) | InputEvent::Audio(_) if !alone => {
                last = Some(Instant::now());
                with.ready.store(true, Ordering::Relaxed);
            }
            InputEvent::Video(v) => {
                last = Some(Instant::now());
                let (n, d) = (v.header.frame_rate_n, v.header.frame_rate_d);
                if n > 0 && d > 0 {
                    output.set_frame_rate((n, d));
                }
                let deep = settings.bits != Bits::Eight && is_deep(&v);
                if deep && !precise {
                    (input, precise) = (from(true)?, true);
                    continue;
                }
                let h = &v.header;
                let placed = placed(h.timestamp, h.metadata.as_deref(), v.received);
                let color = own_colours(v.rgb).filter(|_| deep);
                let p = v.picture;
                // (An output takes 16 bits of these layouts, so none with alpha.)
                let sixteen = p
                    .precise
                    .filter(|_| deep && matches!(p.fourcc, Fourcc::Shq0 | Fourcc::Shq2));
                let now = if sixteen.is_some() { 10 } else { 8 };
                if std::mem::replace(&mut bits, now) != now {
                    output.set_bits(now);
                }
                let mut frame = PlanarFrame {
                    layout: p.fourcc,
                    width: p.width,
                    height: p.height,
                    planes: Arc::new(p.planes),
                    timestamp: None,
                    timecode: None,
                    own_clock: false,
                    audio: None,
                    coded: None,
                    color,
                };
                dated(&mut frame, placed);
                let _ = match sixteen {
                    Some(planes) => output.send_planes_precise(frame, Arc::new(planes)),
                    None => output.send_planes(frame),
                };
            }
            InputEvent::Audio(mut a) => {
                last = Some(Instant::now());
                let h = &a.header;
                let (rate, n) = (h.sample_rate, a.channels.first().map_or(0, Vec::len));
                let placed = placed(h.timestamp, h.metadata.as_deref(), a.received);
                let opts = count.options(placed, n, rate);
                // (Sent on in the input's own buffers, which go back to it afterwards.)
                let _ = output.send_audio(AudioBlock::shared(rate, a.share_channels()), opts);
            }
            InputEvent::Metadata { kind: 3, xml } if alone => {
                let _ = output.send_metadata(&xml);
            }
            // An NDI|HX source crosses the link as it is: no better direct.
            InputEvent::Compressed(_) | InputEvent::CompressedAudio(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "an H.264/HEVC source: the link carries it as it is",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// This machine's IDN Node's port for the source at `to` (its `direct_path` request).
fn node_path(to: SocketAddr) -> io::Result<SocketAddr> {
    use idn_open_protocol::xml::Element;
    let node = idn_open_protocol::node::Node::connect("idn link")?;
    let e = node.request(Element::new("direct_path").with_attr("to", &to.to_string()))?;
    if e.name != "direct_path" {
        return Err(io::Error::other(
            e.attr("text")
                .or_else(|| e.attr("error"))
                .unwrap_or("the IDN Node has no direct path")
                .to_owned(),
        ));
    }
    e.attr("addr")
        .and_then(|a| a.parse().ok())
        .ok_or_else(|| io::Error::other("the IDN Node's answer has no address"))
}

/// The Node's last failure for the path to `to`, if it has one.
fn node_error(to: SocketAddr) -> Option<String> {
    use idn_open_protocol::xml::Element;
    let node = idn_open_protocol::node::Node::connect("idn link").ok()?;
    let e = node
        .request(Element::new("direct_path").with_attr("to", &to.to_string()))
        .ok()?;
    e.attr("error").map(str::to_owned)
}
