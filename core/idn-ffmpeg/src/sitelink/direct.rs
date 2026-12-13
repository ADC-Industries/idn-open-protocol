//! Direct sources at a remote end (idn-link.md §L.4.6): a far source taken straight from
//! the machine that has it, through a hole punched between the two machines by their IDN
//! Nodes, at full quality, and offered here as usual; the link's compressed copy when no
//! path can be made, or the link's limit is under [`LinkSettings::direct_mbps`].
//!
//! The source's own `link/1` crosses the path end to end (the site's certificates); this
//! end receives it like any IDN receiver and feeds the source's output here, so every
//! receiver here (NDI programs too) gets it as before.

use super::*;
use idn_open_protocol::api::AudioOptions;

/// A remote end's default: sources go direct when the link's limit is at least this many
/// Mbit/s (a 1080p60 source at full quality is about 100–150).
pub const DIRECT_MBPS: f64 = 100.0;
/// A direct feed with no picture or sound in this long failed: the link's copy instead.
const FIRST_MEDIA: Duration = Duration::from_secs(8);
/// A direct feed silent this long while running failed (the path lost).
const SILENT: Duration = Duration::from_secs(5);
/// After a failed direct feed, the link's copy is used this long before trying again.
pub(super) const DIRECT_RETRY: Duration = Duration::from_secs(300);

impl Session {
    /// Whether this end takes far sources directly now.
    pub(super) fn direct_wanted(&self) -> bool {
        self.settings
            .direct_mbps
            .is_some_and(|m| self.settings.limit_mbps >= m)
    }

    /// Starts feeding `o`'s output with the far source `name` at `to`, straight from its
    /// machine. The flag returned stops it, and is set by the feed when it ends; one that
    /// ends failed marks `o.direct_failed` (the link's copy is asked for at the next turn).
    pub(super) fn start_direct(&self, name: &str, to: SocketAddr, o: &Offer) -> Arc<AtomicBool> {
        let done = Arc::new(AtomicBool::new(false));
        let (output, failed, flag) = (o.output.clone(), o.direct_failed.clone(), done.clone());
        let (settings, here) = (self.settings.clone(), name.to_owned());
        let spawned = std::thread::Builder::new()
            .name("idn-link-direct".into())
            .spawn(move || {
                match feed(&settings, to, &output, &flag) {
                    Ok(()) => log(&format!("{here}: direct feed ended")),
                    Err(e) => {
                        log(&format!("{here}: direct: {e}; the link's copy instead"));
                        *failed.lock_ok() = Some(Instant::now());
                    }
                }
                flag.store(true, Ordering::Relaxed);
            });
        if let Err(e) = spawned {
            log(&format!("{name}: direct: {e}"));
            *o.direct_failed.lock_ok() = Some(Instant::now());
            done.store(true, Ordering::Relaxed);
        } else {
            log(&format!("{name}: direct from its machine"));
        }
        done
    }
}

/// The far source at `to`, through this machine's IDN Node's direct path, into `output`
/// until `stop`; an error when it can't be had (no path, nothing came, the path lost).
fn feed(
    settings: &LinkSettings,
    to: SocketAddr,
    output: &Output,
    stop: &AtomicBool,
) -> io::Result<()> {
    let at = node_path(to)?;
    let input = Input::open(InputConfig {
        secure: Some(settings.secure.clone()),
        receiver_name: "site link".into(),
        queue: 4,
        ..InputConfig::new(&at.to_string())
    })?;
    let started = Instant::now();
    let mut last: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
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
        match ev {
            InputEvent::Video(v) => {
                last = Some(Instant::now());
                let (n, d) = (v.header.frame_rate_n, v.header.frame_rate_d);
                if n > 0 && d > 0 {
                    output.set_frame_rate((n, d));
                }
                let p = v.picture;
                let _ = output.send_planes(PlanarFrame {
                    layout: p.fourcc,
                    width: p.width,
                    height: p.height,
                    planes: Arc::new(p.planes),
                    timestamp: None,
                    timecode: None,
                    audio: None,
                    coded: None,
                });
            }
            InputEvent::Audio(mut a) => {
                last = Some(Instant::now());
                // (Sent on in the input's own buffers, which go back to it afterwards.)
                let _ = output.send_audio(
                    AudioBlock::shared(a.header.sample_rate, a.share_channels()),
                    AudioOptions::default(),
                );
            }
            InputEvent::Metadata { kind: 3, xml } => {
                let _ = output.send_metadata(&xml);
            }
            // An NDI|HX source crosses the link as it is: no better direct.
            InputEvent::Compressed(_) | InputEvent::CompressedAudio(_) => {
                return Err(io::Error::other(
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
