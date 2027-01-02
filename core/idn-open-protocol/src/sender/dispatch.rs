//! The application's calls on a running sender: frames and metadata out to its receivers,
//! departures, and its end.

use super::*;

/// How long the metadata thread waits, in all, for writers busy with a frame.
const METADATA_WAIT: Duration = Duration::from_millis(20);

/// Writes one metadata message to a receiver and counts it.
fn write_metadata(s: &mut TcpStream, frame: &[u8], totals: &SendTotals) {
    if s.write_all(frame).is_ok() {
        totals.metadata_frames.fetch_add(1, Ordering::Relaxed);
        totals
            .metadata_bytes
            .fetch_add(frame.len() as u64, Ordering::Relaxed);
    } else {
        // (Cut mid-message: shut, as in `send_text`.)
        let _ = s.shutdown(std::net::Shutdown::Both);
    }
}

impl Sender {
    /// Whether IDN receivers can connect over the link (`link/1`, §E.11): the UDP port
    /// with this sender's port number is listened on.
    pub fn link_on(&self) -> bool {
        self.link.is_some()
    }

    /// Received metadata messages kept until taken; older ones are dropped.
    pub const METADATA_KEPT: usize = 256;
    /// Bytes of received metadata kept until taken; older messages are dropped.
    pub const METADATA_BYTES_KEPT: usize = 4 << 20;

    /// Sends a kind-3 metadata message to every receiver that wants metadata, on the
    /// control connection (§1.4). Never blocks: a thread does the writing. Returns false
    /// if 64 messages are already waiting (this one is dropped).
    pub fn send_metadata(&self, xml: &str) -> bool {
        let tx = self.metadata_out.get_or_init(|| {
            let (tx, rx) = sync_channel::<String>(64);
            let (clients, stop, totals) =
                (self.clients.clone(), self.stop.clone(), self.totals.clone());
            let _ = std::thread::Builder::new()
                .name("idn-metadata".into())
                .spawn(move || {
                    while let Ok(xml) = rx.recv() {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let frame =
                            Frame::text(kind::METADATA, crate::frame::TIMECODE_SYNTHESIZE, &xml)
                                .encode();
                        let writers: Vec<_> = clients
                            .lock_ok()
                            .iter()
                            .filter(|c| !c.shared.no_text.load(Ordering::Relaxed))
                            .filter_map(|c| c.shared.writer.lock_ok().clone())
                            .collect();
                        // A writer busy with a frame is tried again after the others,
                        // for a moment only: one receiver that stopped reading holds
                        // its writer for the write timeout, and must not hold the
                        // message (and the queue behind it) from every other receiver.
                        // It misses the message instead.
                        let mut busy = Vec::new();
                        for w in writers {
                            let written = match w.try_lock_ok() {
                                Some(mut s) => {
                                    write_metadata(&mut s, &frame, &totals);
                                    true
                                }
                                None => false,
                            };
                            if !written {
                                busy.push(w);
                            }
                        }
                        let until = Instant::now() + METADATA_WAIT;
                        for w in busy {
                            loop {
                                if let Some(mut s) = w.try_lock_ok() {
                                    write_metadata(&mut s, &frame, &totals);
                                    break;
                                }
                                if Instant::now() >= until {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(1));
                            }
                        }
                    }
                });
            tx
        });
        tx.try_send(xml.to_owned()).is_ok()
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Asks receivers to identify themselves (`identify/1`, §E.29): the one whose name is
    /// `receiver`, or every one; only receivers in a session that took the extension.
    /// Never blocks: one thread per sender does the writing (a receiver that doesn't read
    /// holds it, not the caller), with at most 16 requests waiting (more are dropped).
    /// Returns how many receivers it was queued for: those connected, active and
    /// announcing the extension; 0 when it was dropped or the thread couldn't start.
    pub fn identify_receivers(&self, receiver: Option<&str>, i: crate::ext::Identify) -> usize {
        // The writers first, no lock held while writing.
        let writers: Vec<_> = self
            .clients
            .lock_ok()
            .iter()
            .filter(|c| c.shared.active.load(Ordering::Relaxed))
            .filter(|c| c.shared.ext.lock_ok().has("identify"))
            .filter(|c| receiver.is_none_or(|r| *c.shared.name.lock_ok() == r))
            .filter_map(|c| c.shared.writer.lock_ok().clone())
            .collect();
        let n = writers.len();
        if n == 0 {
            return 0;
        }
        let tx = self.identify_out.get_or_init(|| {
            let (tx, rx) = sync_channel::<(Vec<Arc<Mutex<TcpStream>>>, String)>(16);
            let stop = self.stop.clone();
            let started = std::thread::Builder::new()
                .name("idn-identify".into())
                .spawn(move || {
                    while let Ok((writers, xml)) = rx.recv() {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        for w in writers {
                            let _ = send_text(&w, kind::CONTROL, &xml);
                        }
                    }
                });
            if let Err(e) = started {
                crate::log::log(&format!("identify: can't start the sending thread: {e}"));
            }
            tx
        });
        match tx.try_send((writers, i.to_xml())) {
            Ok(()) => n,
            Err(_) => 0,
        }
    }

    /// Receivers' requests to identify this source since the last call, oldest first, with
    /// each receiver's name (§E.29).
    pub fn take_identify(&self) -> Vec<(String, crate::ext::Identify)> {
        self.identify_in
            .lock_ok()
            .drain(..)
            .map(|(_, name, i)| (name, i))
            .collect()
    }

    /// Group key changes of the encrypted multicast stream so far (§E.17.5), and the
    /// receivers on it now; `None` when it isn't encrypted.
    pub fn mc_keys(&self) -> Option<(u64, usize)> {
        self.mc_group
            .as_ref()
            .map(|g| (g.key_changes(), g.members()))
    }

    /// Encrypted multicast messages re-sent to receivers that lost them (§E.17.6).
    pub fn mc_resent(&self) -> u64 {
        self.mc_group.as_ref().map_or(0, |g| g.resent())
    }

    /// `coded` kept as `f`'s compressed picture, for inputs that take it as it is (`f`
    /// itself sent some other way: on the GPU).
    pub(crate) fn note_coded(&self, f: &MediaFrame, coded: crate::codec::CodedPicture) {
        if let (Some(h), Some(id)) = (&self.codec_hub, f.content_id) {
            h.keep_coded(id, coded);
        }
    }

    /// As [`send`](Self::send) for sound that also came as AAC (`coded`): inputs that
    /// take AAC get it as it is (§E.19.2). Needs a `content_id`, no other block's (that of
    /// the picture it comes with will do).
    pub fn send_coded_audio(&self, f: MediaFrame, coded: crate::codec::CodedAudio) {
        if let Some(id) = f.content_id {
            self.cache.sound.keep_coded(id, coded);
        }
        self.send(f);
    }

    /// Sends `f` to every receiver. Sound and a picture in one frame part here: the sound
    /// goes out first, by itself, and waits for nothing the picture needs (encoding,
    /// shared memory, a receiver that is behind).
    pub fn send(&self, f: MediaFrame) {
        if let Some(f) = self.sound_apart(f) {
            let f = self.numbered(f);
            self.dispatch(f);
        }
    }

    /// Sends `f`'s sound, if it has any, and gives what is left: its picture, if it has one,
    /// or `f` as it is without sound. From here on no queue holds a frame with both.
    pub(super) fn sound_apart(&self, mut f: MediaFrame) -> Option<MediaFrame> {
        f.handed.get_or_insert_with(Instant::now);
        if !has_sound(&f) {
            return Some(f);
        }
        if !has_picture(&f) {
            self.send_sound(f);
            return None;
        }
        self.send_sound(MediaFrame {
            fourcc: f.fourcc,
            frame_rate: f.frame_rate,
            audio: std::mem::take(&mut f.audio),
            hx_audio: f.hx_audio.take(),
            sample_rate: f.sample_rate,
            timecode: f.timecode,
            timestamp: f.timestamp,
            account: f.account.take(),
            handed: f.handed,
            // What the frame's metadata says of its times holds for both; the rest is the
            // picture's.
            metadata: crate::ext::parse_clock_mark(f.metadata.as_deref()).map(|(gm, paced)| {
                let mark = crate::ext::clock_metadata(&gm);
                if paced {
                    crate::ext::with_paced(mark)
                } else {
                    mark
                }
            }),
            // (Only for its AAC to be found by: a block with an id isn't joined to others.)
            content_id: f
                .content_id
                .filter(|&id| self.cache.sound.coded_for(Some(id)).is_some()),
            ..Default::default()
        });
        Some(f)
    }

    /// A block of sound to the taps, on the caller's thread, and to the thread that sends
    /// the output's sound.
    fn send_sound(&self, f: MediaFrame) {
        let f = Arc::new(f);
        // (HX's AAC as it came is for receivers only.)
        if !f.audio.is_empty() {
            self.tell_taps(&f);
        }
        self.sound.push(f);
    }

    /// As [`send`](Self::send), `f`'s planes having their sizes only: `fill` writes the
    /// samples straight into this machine's picture ring (§E.26) for the receivers taking
    /// pictures there, called once with each plane's place (rows packed) before this
    /// returns. For a picture whose samples are in memory only the application reads (a
    /// GPU's mapped read-back) while only those receivers want them
    /// ([`samples_wanted_off_ring`](Self::samples_wanted_off_ring) false). Nothing else
    /// gets the picture.
    pub fn send_filled(&self, f: MediaFrame, fill: &mut crate::machine::PlaneFill) {
        let Some(f) = self.sound_apart(f) else {
            return;
        };
        let f = self.numbered(f);
        self.ring_filled(&f, fill);
        self.dispatch(f);
    }

    /// `f`'s picture written into the picture ring by `fill`, while the rings are offered.
    pub(super) fn ring_filled(&self, f: &Arc<MediaFrame>, fill: &mut crate::machine::PlaneFill) {
        if self.on_this_machine() && !f.planes.is_empty() {
            let _ = self.cache.machine.picture_by(f, Some(fill));
        }
    }

    /// The colour description (`ndi_color_info`) of the pictures from the next one on;
    /// `None`: BT.709 SDR, which needs none.
    pub fn set_color_info(&self, info: Option<String>) {
        *self.color_info.lock_ok() = info;
    }

    /// The colour description as receivers are told it (`x_idn_color`), as it is now.
    pub(crate) fn color(&self) -> Arc<Mutex<crate::ext::ColorInfo>> {
        self.color.clone()
    }

    /// The bits a sample of the pictures from now on (`x_idn_color`, §E.7): receivers with
    /// `color/1` are told when it changes. Never blocks: a thread does the writing.
    pub fn set_color_bits(&self, bits: u8) {
        if std::mem::replace(&mut self.color.lock_ok().bits, bits) == bits {
            return;
        }
        let writers: Vec<_> = self
            .clients
            .lock_ok()
            .iter()
            .filter(|c| c.shared.ext.lock_ok().has("color"))
            .filter_map(|c| c.shared.writer.lock_ok().clone())
            .collect();
        if writers.is_empty() {
            return;
        }
        let color = self.color.clone();
        let _ = std::thread::Builder::new()
            .name("idn-color".into())
            .spawn(move || {
                for w in writers {
                    let _ = send_color(&w, &color);
                }
            });
    }

    /// `f`, a picture, as sent: its colour description added, numbered for the rings.
    pub(super) fn numbered(&self, mut f: MediaFrame) -> Arc<MediaFrame> {
        if f.width > 0 {
            self.say_color(&mut f);
        }
        let f = Arc::new(f);
        self.cache.machine.number(&f);
        f
    }

    /// `f`'s colours, its own or else the sender's, put in its metadata for receivers
    /// (unless they are named there already), and in `f` as receivers then have them.
    fn say_color(&self, f: &mut MediaFrame) {
        let said = match &f.color {
            Some(c) => crate::ext::ColorInfo::from_config(c).ndi_color_info(),
            None => self.color_info.lock_ok().clone(),
        };
        if let Some(ci) = said {
            f.metadata = Some(crate::ext::with_color_info(f.metadata.as_deref(), &ci));
        }
        // (The range and alpha are said once, for the whole output.)
        let mut info = self.color.lock_ok().clone();
        info.apply_frame_metadata(f.metadata.as_deref());
        let mut color = info.to_config();
        if let Some(c) = &f.color {
            color.sdr_white_nits = c.sdr_white_nits;
        }
        f.color = Some(color);
        #[cfg(feature = "gpu")]
        if let Some(p) = &mut f.gpu {
            p.desc.color = color;
            // (Of 16 bits: how many count, where the output says more than 8.)
            if p.desc.depth == crate::picture::Depth::Sixteen && info.bits > 8 {
                p.desc.bits = info.bits.min(16);
            }
        }
    }

    /// `f`, a picture (or a message on its own), to the taps, multicast, the encoders and
    /// every receiver.
    pub(super) fn dispatch(&self, f: Arc<MediaFrame>) {
        // The GPU's encoder warmed for this size ahead of a receiver (once a size).
        #[cfg(feature = "gpu")]
        if f.width > 0 && self.cache.gpu.hand.lock_ok().hand.is_some() {
            self.cache.gpu.warm_size(&f);
        }
        // A picture on the GPU only: to the taps there and the receivers taking it there.
        let missing = f.samples_missing();
        if !f.planes.is_empty() {
            self.tell_taps(&f);
        }
        if let Some(m) = self.multicast.as_ref().filter(|_| !missing) {
            m.push(f.clone());
        }
        if let Some(h) = &self.codec_hub {
            h.push(&f);
        }
        self.clients
            .lock_ok()
            // Receivers of a shared encoder get its frames instead (§E.18.3); a session
            // that ended goes (one on an encoder stayed, so the file player
            // went on making pictures for it).
            .retain(|c| {
                if c.tx.is_closed() {
                    c.gone();
                    return false;
                }
                c.shared.coded.load(Ordering::Relaxed)
                    || match c.tx.push(f.clone()) {
                        None => {
                            c.gone();
                            false
                        }
                        Some(dropped) => {
                            c.shared.passed_over(dropped);
                            true
                        }
                    }
            });
    }

    /// `f` to the taps that take it: a picture on the GPU only, to those there.
    fn tell_taps(&self, f: &Arc<MediaFrame>) {
        // (Nor is one whose samples are still to be read from the GPU's memory for a tap that
        // reads samples: they may be taken back for a newer picture, and a recording leaves
        // none out. The application gives such taps theirs in memory. One that said it reads
        // them itself, and may pass pictures over, gets it.)
        let missing = f.samples_missing() || f.planes.is_later();
        let read_later = match f.planes.is_later() {
            true => self.taps_later.lock_ok().clone(),
            false => std::collections::HashSet::new(),
        };
        // Called outside the lock (a tap that taps or untaps deadlocked the sending
        // thread), each on its own: one that panics poisons nothing and stops no other.
        #[cfg(feature = "gpu")]
        let gpu = self.gpu_taps.lock_ok().clone();
        let taps: Vec<FrameTap> = self
            .taps
            .lock_ok()
            .iter()
            .filter(|t| {
                // (A tap on the GPU takes a picture without samples from its copy
                // there; without one, as while no recorder wants pictures, it has
                // nothing to take.)
                #[cfg(feature = "gpu")]
                if gpu.contains(&t.0) && f.gpu.is_some() {
                    return true;
                }
                !missing || read_later.contains(&t.0)
            })
            .map(|t| t.1.clone())
            .collect();
        for t in taps {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| t(f)));
        }
    }

    /// Announces a planned departure to receivers with `resume/1` active (§E.4), then
    /// stops serving.
    pub fn depart(&self, d: crate::ext::Departure) {
        depart_all(&self.clients, &self.stop, &self.departing, d);
    }
}

/// Says goodbye to the receivers (§E.4), then stops: the byes go out before any session
/// sees `stop` and closes its connection.
pub(super) fn depart_all(
    clients: &Mutex<Vec<ClientSlot>>,
    stop: &AtomicBool,
    departing: &AtomicBool,
    d: crate::ext::Departure,
) {
    if departing.swap(true, Ordering::Relaxed) {
        return; // already departed
    }
    let msg = crate::ext::bye(d);
    // Collect the writers first: writing while holding `clients` would block every
    // sender (and this departure) behind one stalled receiver.
    let writers: Vec<_> = clients
        .lock_ok()
        .iter()
        .filter(|c| c.shared.ext.lock_ok().has("resume"))
        .filter_map(|c| c.shared.writer.lock_ok().clone())
        .collect();
    for w in writers {
        // A writer busy with a frame for a receiver that is behind is skipped: the bye
        // is a courtesy, departing must not wait for it.
        if let Some(mut s) = w.try_lock_ok() {
            let _ = s.write_all(&Frame::text(kind::CONTROL, 0, &msg).encode());
        }
    }
    // Links closed too, `GOING_AWAY` after the bye (§E.11.6): a process stopped by a
    // signal exits next, and its links' receivers otherwise waited for the idle timeout
    // to notice. A moment for the close to leave.
    // New sessions refused first (a receiver told of the departure retried at once and
    // reached this sender while it was still exiting), and the bye given a moment ahead
    // of the close, which drops what the link hasn't sent.
    stop.store(true, Ordering::Relaxed);
    let links: Vec<_> = clients
        .lock_ok()
        .iter()
        .filter_map(|c| c.shared.link.lock_ok().clone())
        .collect();
    if !links.is_empty() {
        std::thread::sleep(Duration::from_millis(30));
        for l in &links {
            l.close(crate::link::code::GOING_AWAY, "going away");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.sound.stop();
        // (It looks at `stop` every 20 ms at most; never from itself.)
        idn_common::worker::join_taken(&self.accepting);
    }
}
