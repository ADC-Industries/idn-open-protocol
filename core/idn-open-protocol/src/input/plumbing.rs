//! The worker's plumbing: its inbox, the watcher of a source's rings on this machine, the
//! decoding lanes, finding a source by name, and small helpers (text out, colour
//! conversion, hiding the media token).

use super::*;

impl Drop for MachineIn {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
thread_local! {
    /// The next watcher asked for on this thread gets no thread to run on.
    pub(super) static NO_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Starts [`watch_machine`] on a thread of its own, for as long as the flag given back isn't
/// set. `sound_slots`: what the source's sound ring has. `sound_only`: real-time, as the
/// thread of an input for sound alone.
pub(super) fn start_watching(
    control: crate::machine::Control,
    inbox: Inbox,
    epoch: u64,
    seen: (u64, u64),
    sound_slots: usize,
    sound_only: bool,
) -> io::Result<Arc<AtomicBool>> {
    #[cfg(test)]
    if NO_THREAD.take() {
        return Err(io::Error::other("no thread"));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    std::thread::Builder::new()
        .name("idn-machine-watch".into())
        .spawn(move || {
            if sound_only {
                idn_common::rt::audio_this_thread_quick();
            }
            watch_machine(control, inbox, stopped, epoch, seen, sound_slots)
        })?;
    Ok(stop)
}

/// Watches a source's control page: each new picture's and block's number to the worker,
/// as the doorbell rings. Those a long way behind are skipped (only the slots' worth can
/// still be read): the worker finds their numbers missing and counts them
/// ([`Worker::machine_item`]).
fn watch_machine(
    control: crate::machine::Control,
    inbox: Inbox,
    stop: Arc<AtomicBool>,
    epoch: u64,
    // The heads the worker took when it opened the rings: items written since (before
    // this thread ran) are passed on too.
    mut seen: (u64, u64),
    sound_slots: usize,
) {
    while !stop.load(Ordering::Relaxed) {
        let now = control.wait(seen, Duration::from_millis(100));
        let first_pic =
            (seen.0 + 1).max(now.0.saturating_sub(crate::machine::PIC_SLOTS as u64 - 1));
        for seq in first_pic..=now.0 {
            if inbox.send(Incoming::Machine(epoch, false, seq)).is_err() {
                return;
            }
        }
        let first_snd = (seen.1 + 1).max((now.1 + 1).saturating_sub(sound_slots as u64));
        for seq in first_snd..=now.1 {
            if inbox.send(Incoming::Machine(epoch, true, seq)).is_err() {
                return;
            }
        }
        seen = now;
    }
}

/// The encrypted-multicast stream that carries sound (§E.17: video, low video, audio).
pub(super) const MC_AUDIO_STREAM: u8 = 2;

impl Incoming {
    pub(super) fn is_video(&self) -> bool {
        matches!(self, Incoming::Machine(_, false, _))
            || matches!(self,
            Incoming::Tcp(_, Ok(Some(f))) | Incoming::Quic(QEvent::Message(_, f)) | Incoming::Media(_, _, Ok(f), _)
                if f.kind == kind::VIDEO)
            || self.mc_stream().is_some_and(|s| s < MC_AUDIO_STREAM)
    }

    /// A sound message from a media transport (counted against [`MAX_AUDIO_WAITING`]).
    pub(super) fn is_audio(&self) -> bool {
        matches!(self, Incoming::Media(_, _, Ok(f), _) if f.kind == kind::AUDIO)
            || self.mc_stream() == Some(MC_AUDIO_STREAM)
    }

    /// The stream of a still-sealed multicast message (encrypted multicast or its link
    /// repairs): its media must share the waiting caps and the late-picture count like
    /// plain media, or a slow decoder lets the unbounded inbox grow without limit.
    pub(super) fn mc_stream(&self) -> Option<u8> {
        match self {
            Incoming::Media(_, _, Ok(f), _) if f.kind == crate::mcast::MESSAGE_KIND => {
                f.payload.first().copied()
            }
            _ => None,
        }
    }
}

impl Inbox {
    pub(super) fn send(&self, m: Incoming) -> Result<(), mpsc::SendError<Incoming>> {
        let video = m.is_video();
        let audio = m.is_audio();
        if audio && self.audio_waiting.fetch_add(1, Ordering::Relaxed) >= MAX_AUDIO_WAITING {
            self.audio_waiting.fetch_sub(1, Ordering::Relaxed);
            self.queue.stats.lock_ok().late += 1;
            return Ok(());
        }
        if video && self.video_waiting.fetch_add(1, Ordering::Relaxed) >= MAX_VIDEO_WAITING {
            self.video_waiting.fetch_sub(1, Ordering::Relaxed);
            self.video_lost.store(true, Ordering::Relaxed);
            // (One of a ring on this machine is counted as gone by the next one, which finds its
            // number missing: [`Worker::machine_item`].)
            if !matches!(m, Incoming::Machine(..)) {
                self.queue.stats.lock_ok().late += 1;
            }
            return Ok(());
        }
        let r = (self.tx.send((Instant::now(), m)))
            .map_err(|mpsc::SendError((_, m))| mpsc::SendError(m));
        if r.is_err() && video {
            self.video_waiting.fetch_sub(1, Ordering::Relaxed);
        }
        if r.is_err() && audio {
            self.audio_waiting.fetch_sub(1, Ordering::Relaxed);
        }
        r
    }
}

pub(super) fn hostname() -> String {
    crate::discovery::hostname()
}

/// Whether `target` is an address (`ip`, `ip:port` or `host:port`), not a source's name.
pub(super) fn by_address(target: &str) -> bool {
    target.parse::<std::net::IpAddr>().is_ok()
        || target
            .rsplit_once(':')
            .is_some_and(|(host, port)| !host.contains(' ') && port.parse::<u16>().is_ok())
}

/// Resolves `ip[:port]`, `host:port`, or an NDI name via the Discovery Server or mDNS.
#[doc(hidden)]
pub fn resolve(
    target: &str,
    iface: Option<Ipv4Addr>,
    server: Option<&str>,
) -> io::Result<(SocketAddr, String)> {
    resolve_within(target, iface, server, Duration::from_secs(5))
}

/// As [`resolve`], waiting at most `timeout` for mDNS or the Discovery Server.
#[doc(hidden)]
pub fn resolve_within(
    target: &str,
    iface: Option<Ipv4Addr>,
    server: Option<&str>,
    timeout: Duration,
) -> io::Result<(SocketAddr, String)> {
    let found = resolve_hinted(target, iface, server, timeout)?;
    Ok((found.addr, found.how))
}

/// Where a source is.
#[derive(Debug)]
pub(super) struct Found {
    pub(super) addr: SocketAddr,
    /// How it was found, for the log (empty for an address given directly).
    pub(super) how: String,
    /// Whether its discovery hint offers the IDN link (`None` for an address given directly:
    /// unknown, §E.11.3).
    pub(super) link: Option<bool>,
    /// The Discovery Server that named it, now or, with `expect`, before.
    pub(super) list: Option<String>,
    /// Its last known address, as the Discovery Server doesn't answer: the name the source
    /// there must announce.
    pub(super) expect: Option<String>,
    /// Who named it (`None` for an address given directly).
    pub(super) by: Option<FoundBy>,
    /// Found on the local network because the site's list doesn't have its name
    /// ([`InputConfig::mdns_fallback`]): it is offered nothing of the site's.
    pub(super) stranger: bool,
}

/// Why a source wasn't found.
#[derive(Debug)]
pub(super) enum NotFound {
    /// The Discovery Server didn't answer: whether there is such a source isn't known.
    NoAnswer(io::Error),
    /// There is none, or it can't be looked for.
    Missing(io::Error),
}

impl From<NotFound> for io::Error {
    fn from(e: NotFound) -> io::Error {
        match e {
            NotFound::NoAnswer(e) | NotFound::Missing(e) => e,
        }
    }
}

/// As [`resolve_within`], with all that is known of where the source is.
pub(super) fn resolve_hinted(
    target: &str,
    iface: Option<Ipv4Addr>,
    server: Option<&str>,
    timeout: Duration,
) -> Result<Found, NotFound> {
    use std::net::ToSocketAddrs;
    let given = |addr| Found {
        addr,
        how: String::new(),
        link: None,
        list: None,
        expect: None,
        by: None,
        stranger: false,
    };
    if let Ok(ip) = target.parse::<std::net::IpAddr>() {
        return Ok(given(SocketAddr::new(ip, 5961)));
    }
    if let Some(a) = target.to_socket_addrs().ok().and_then(|mut i| i.next()) {
        return Ok(given(a));
    }
    let missing = |why: String| NotFound::Missing(io::Error::new(io::ErrorKind::NotFound, why));
    if let Some(sv) = server {
        let list = crate::discovery::ds::server_addr(sv)
            .and_then(|a| crate::discovery::ds::query_sources(a, timeout))
            .map_err(NotFound::NoAnswer)?;
        return list
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(target))
            .and_then(|s| {
                known::note_the_sites(sv, target);
                let addr = s.socket_addr()?;
                Some(Found {
                    addr,
                    how: format!("found \"{target}\" at {addr} via discovery server"),
                    link: Some(s.offers("link")),
                    list: Some(sv.to_owned()),
                    expect: None,
                    by: Some(FoundBy::Site),
                    stranger: false,
                })
            })
            .ok_or_else(|| {
                missing(format!(
                    "no source named \"{target}\" on discovery server {sv}"
                ))
            });
    }
    let opts = crate::discovery::BrowseOptions { interface: iface };
    let found = crate::discovery::find(target, timeout, &opts).map_err(NotFound::Missing)?;
    found
        .and_then(|s| {
            let addr = s.socket_addr()?;
            Some(Found {
                addr,
                how: format!("found \"{}\" at {addr} via mDNS", s.name),
                link: Some(s.offers("link")),
                list: None,
                expect: None,
                by: Some(FoundBy::LocalNetwork),
                stranger: false,
            })
        })
        .ok_or_else(|| missing(format!("no source named \"{target}\" found via mDNS")))
}

/// As [`resolve_hinted`]; while the Discovery Server doesn't answer, where this process last
/// reached the source it named so ([`Found::expect`]). Its answer always counts for more: a
/// source it doesn't have is forgotten.
pub(super) fn resolve_or_last(
    target: &str,
    iface: Option<Ipv4Addr>,
    server: Option<&str>,
    timeout: Duration,
) -> Result<Found, NotFound> {
    let r = resolve_hinted(target, iface, server, timeout);
    let Some(sv) = server else {
        return r;
    };
    match r {
        Err(NotFound::NoAnswer(e)) => match known::last(sv, target) {
            Some(at) => Ok(Found {
                addr: at.addr,
                how: format!(
                    "discovery server {sv} doesn't answer ({e}): \"{target}\" tried at its last address {}",
                    at.addr
                ),
                link: at.link,
                list: Some(sv.to_owned()),
                expect: Some(at.announced),
                by: Some(FoundBy::Site),
                stranger: false,
            }),
            None => Err(NotFound::NoAnswer(e)),
        },
        Err(NotFound::Missing(e)) => {
            known::forget(sv, target);
            Err(NotFound::Missing(e))
        }
        Ok(found) => Ok(found),
    }
}

pub(super) fn send_text(sock: &mut TcpStream, k: u16, xml: &str) -> io::Result<()> {
    let tc = if k == kind::METADATA {
        crate::frame::TIMECODE_SYNTHESIZE
    } else {
        0
    };
    let r = sock.write_all(&Frame::text(k, tc, xml).encode());
    if r.is_err() {
        // Part of a frame may have gone (the write timeout): the next would be read from
        // its middle. Ended here instead: the reader sees the loss and reconnects (as the
        // sender does).
        let _ = sock.shutdown(std::net::Shutdown::Both);
    }
    r
}

impl Ahead {
    pub(super) fn new() -> Self {
        Ahead {
            lanes: None,
            results: mpsc::channel(),
            in_flight: VecDeque::new(),
            done: Default::default(),
            seq: 0,
        }
    }

    /// Runs `job` on one of the two decoding threads.
    pub(super) fn run(&mut self, job: Box<dyn FnOnce() + Send>) {
        let lanes = self.lanes.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
            let rx = Arc::new(Mutex::new(rx));
            for i in 0..AHEAD {
                let rx = rx.clone();
                // Without the thread, the other one does the work.
                let _ = std::thread::Builder::new()
                    .name(format!("input-decode-{i}"))
                    .spawn(move || {
                        loop {
                            let job = rx.lock_ok().recv();
                            match job {
                                Ok(job) => job(),
                                Err(_) => return, // the input is gone
                            }
                        }
                    });
            }
            tx
        });
        // No decoding thread could be started (the receiving end is gone with them): done
        // here, or the input would wait for its result for ever.
        if let Err(mpsc::SendError(job)) = lanes.send(job) {
            job();
        }
    }
}

/// How to convert a received picture to RGBA: what the sender announced (§E.7
/// `x_idn_color` for range and wire alpha, §3.10 `ndi_color_info` for the matrix), and
/// the input's own [`InputConfig::color`] for whatever it didn't say.
/// The RGBA conversion for a frame: the local configuration, with the matrix when the
/// source named one, range and alpha when `announced` (an IDN sender's `x_idn_color`
/// or a compressed stream's own tags), and the transfer function and primaries whenever
/// the frame's colour metadata says something other than the SDR default (§3.10.4,
/// §7.1.2): PQ/HLG frames are then tone-mapped.
pub(crate) fn conversion_config(
    local: &ColorConfig,
    color: &crate::ext::ColorInfo,
    announced: bool,
    matrix: Option<&str>,
) -> ColorConfig {
    use crate::color::{Primaries, Transfer};
    let mut c = *local;
    if let Some(m) = matrix.and_then(crate::color::Matrix::from_name) {
        c.matrix = m;
    }
    if announced {
        match color.range.as_str() {
            "full" => c.limited = false,
            "limited" => c.limited = true,
            _ => {}
        }
        match color.alpha.as_str() {
            "premultiplied" => c.wire_alpha = AlphaMode::Premultiplied,
            "straight" => c.wire_alpha = AlphaMode::Straight,
            _ => {}
        }
    }
    let d = crate::ext::ColorInfo::default();
    if color.transfer != d.transfer {
        c.transfer = Transfer::from_name(&color.transfer);
    }
    if color.primaries != d.primaries {
        c.primaries = Primaries::from_name(&color.primaries);
    }
    c
}

/// Hides the secure/1 media token (a per-session secret, §E.8.4) in log lines.
pub(super) fn redact_token(xml: &str) -> String {
    match xml.find("x_idn_media_token=\"") {
        Some(i) => {
            let start = i + "x_idn_media_token=\"".len();
            let end = xml[start..].find('"').map_or(xml.len(), |e| start + e);
            format!("{}…{}", &xml[..start], &xml[end..])
        }
        None => xml.to_owned(),
    }
}
