//! The application's side of an input: opening it, reading events, commands to the worker,
//! and weaving interlaced fields.

use super::*;

impl Input {
    /// Starts receiving in the background. Returns once the local ports are open;
    /// connecting happens afterwards and is reported as [`InputEvent::State`] events.
    /// Fails only if local ports can't be opened (e.g. a fixed `quic_port` in use).
    pub fn open(mut cfg: InputConfig) -> io::Result<Self> {
        // The site's options for this input are those of its receiver name (§E.20).
        if let Some(sc) = cfg.secure.as_mut() {
            sc.input_scope
                .get_or_insert_with(|| cfg.receiver_name.clone());
        }
        // With the IDN Node's encryption, its interface unless set here (spec/extensions/
        // idn-node.md §N.1). (Its Discovery Server too, asked for at each look: it may
        // change, [`InputConfig::list_now`].)
        if let Some(m) = cfg
            .secure
            .as_ref()
            .and_then(|s| s.site.as_ref())
            .and_then(|e| e.node_machine())
            && cfg.interface.is_none()
        {
            cfg.interface = m.interface;
        }
        // The program's own choice, else the machine's (§N.13), else on.
        cfg.parallel_decode = Some(
            cfg.parallel_decode
                .or(crate::node::video::machine().parallel_decode)
                .unwrap_or(true),
        );
        let queue = Arc::new(Queue {
            q: Mutex::default(),
            ready: Condvar::new(),
            cap: cfg.queue.max(1),
            wait: cfg.queue_wait,
            sound_cap: cfg.sound_queue,
            keep: cfg.keep_media,
            stats: Default::default(),
            via: Default::default(),
            hx_broken: AtomicBool::new(false),
            mc_rejected: Arc::default(),
            media_lost: Arc::default(),
            spare_rgba: Mutex::default(),
            identify: Mutex::default(),
            list: Mutex::default(),
            roads: Mutex::default(),
        });
        let (cmd, cmd_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let node = cfg
            .secure
            .as_ref()
            .and_then(|s| s.site.as_ref())
            .and_then(|e| e.node_register("input", &cfg.source, None));
        if cfg.local
            && cfg.rgba.is_none()
            && let Some((port, sender)) = crate::local::find(&cfg.source)
        {
            let (q, st) = (queue.clone(), stop.clone());
            let worker = std::thread::Builder::new()
                .name("input-local".into())
                .spawn(move || run_local(cfg, (port, sender), q, st, cmd_rx))?;
            return Ok(Input {
                queue,
                cmd,
                stop,
                worker: Some(worker),
                _node: node,
            });
        }
        // An input for sound alone (a routed receiver's): its network thread hands every
        // block on, so it asks for real-time scheduling as the router's does (R.30 step 4).
        let sound_only = !cfg.receive_video;
        let w = Worker::new(cfg, queue.clone(), stop.clone())?;
        let worker = std::thread::Builder::new()
            .name("input".into())
            .spawn(move || {
                if sound_only {
                    idn_common::rt::sound_thread(idn_common::rt::Ask::FromCallback);
                }
                w.run(cmd_rx)
            })?;
        Ok(Input {
            queue,
            cmd,
            stop,
            worker: Some(worker),
            _node: node,
        })
    }

    /// The next event, waiting up to `timeout`; `None` if nothing arrived, or when it was
    /// [woken](Input::wake).
    pub fn recv(&self, timeout: Duration) -> Option<InputEvent> {
        self.recv_of(timeout, Wanted::All)
    }

    /// The next block of sound ([`InputEvent::Audio`], [`InputEvent::CompressedAudio`]),
    /// waiting up to `timeout`, whatever else came before it. For a program that takes the
    /// sound on a thread of its own, so that work on a picture doesn't hold it up; the other
    /// thread takes the rest with [`recv_but_sound`](Self::recv_but_sound).
    pub fn recv_sound(&self, timeout: Duration) -> Option<InputEvent> {
        self.recv_of(timeout, Wanted::Sound)
    }

    /// The next event that is no sound, waiting up to `timeout`: what
    /// [`recv_sound`](Self::recv_sound) leaves.
    pub fn recv_but_sound(&self, timeout: Duration) -> Option<InputEvent> {
        self.recv_of(timeout, Wanted::Rest)
    }

    /// The next event of those `wanted`, waiting up to `timeout`.
    fn recv_of(&self, timeout: Duration, wanted: Wanted) -> Option<InputEvent> {
        let mut q = self.queue.q.lock_ok();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(e) = q.take_of(Instant::now(), wanted) {
                return Some(e);
            }
            if q.take_woken(wanted) {
                return None;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            q = self
                .queue
                .ready
                .wait_timeout(q, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Whoever waits in [`recv`](Input::recv) returns at once, without an event if there is
    /// none; if nobody does, the next one to wait. From another thread that has something for
    /// it. The same for [`recv_sound`](Input::recv_sound) and
    /// [`recv_but_sound`](Input::recv_but_sound), each for itself: a thread in one and a
    /// thread in the other both return.
    pub fn wake(&self) {
        self.queue.q.lock_ok().woken = [true; 3];
        self.queue.ready.notify_all();
    }

    /// The next event if one is waiting, without waiting.
    pub fn try_recv(&self) -> Option<InputEvent> {
        self.queue.q.lock_ok().take(Instant::now())
    }

    /// Current counters and connection details.
    pub fn stats(&self) -> InputStats {
        self.queue.stats_now()
    }

    /// Where the source's name was last found ([`InputStats::found_by`]), without the rest of
    /// the statistics.
    pub fn found_by(&self) -> Option<FoundBy> {
        self.queue.stats.lock_ok().found_by
    }

    /// Whether the site's list of sources (the Discovery Server this input looks its source
    /// up in) answers, as the input's monitoring connection to it finds. While it doesn't
    /// (the Site Manager stopped, restarted or updated; tried again every 2 s) no source can
    /// be looked up; an input that is connected goes on. `None`: not known, as the input has
    /// no such list (a source given by its address, on this process's own outputs, or found
    /// with mDNS), is not monitored ([`InputConfig::monitoring`]), or hasn't reached the
    /// list yet.
    pub fn list_answers(&self) -> Option<bool> {
        self.queue.list.lock_ok().as_ref()?.get()
    }

    /// Tells the source whether it is on program (live) and/or preview, so cameras can
    /// light their tally lamps.
    pub fn set_tally(&self, on_program: bool, on_preview: bool) {
        let _ = self.cmd.send(Command::Tally(on_program, on_preview));
    }

    /// Sends an XML metadata message to the source (e.g. a PTZ command). Messages over
    /// 1 MB are not sent: senders accept no more on the control connection.
    pub fn send_metadata(&self, xml: &str) {
        if xml.len() <= 1 << 20 {
            let _ = self.cmd.send(Command::Metadata(xml.into()));
        }
    }

    /// Sends keyboard and mouse events to the source (R.25): a source that takes control
    /// says so in its capabilities (`idn_input="true"`, [`crate::remote::CAPABILITY`]),
    /// and acts on them only from devices of its site. At most
    /// [`crate::remote::MAX_EVENTS`] a call.
    pub fn send_control(&self, events: &[crate::remote::Control]) {
        if !events.is_empty() {
            self.send_metadata(&crate::remote::to_xml(events));
        }
    }

    /// Asks the source to identify itself for `seconds` (1 to 60), with three short beeps
    /// on its outputs if `tone` and it plays sound (`identify/1`,
    /// [`Identify`](crate::ext::Identify)). Errors: not connected now, or a source that
    /// doesn't take it (NDI sources, older IDN ones, IDN ones that didn't opt in), or this
    /// input without [`InputConfig::identify`].
    pub fn identify(&self, seconds: u32, tone: bool) -> Result<(), crate::ext::IdentifyError> {
        // The worker's view of the session now, not the stats (whose extension list is
        // the last session's until the next one negotiates).
        {
            let cell = self.queue.identify.lock_ok();
            if !cell.connected {
                return Err(crate::ext::IdentifyError::NotConnected);
            }
            if !cell.supported {
                return Err(crate::ext::IdentifyError::Unsupported);
            }
        }
        let _ = self
            .cmd
            .send(Command::Identify(crate::ext::Identify::new(seconds, tone)));
        Ok(())
    }

    /// The source's latest request that this input identify itself, since the last call
    /// (`identify/1`): the application shows where it is (a lamp, its screen) and beeps
    /// only if it plays sound and the request asks for the tone.
    pub fn take_identify(&self) -> Option<crate::ext::Identify> {
        self.queue.identify.lock_ok().asked.take()
    }

    /// Switches between the full-quality and the low-bandwidth stream.
    pub fn set_low_bandwidth(&self, low: bool) {
        let _ = self.cmd.send(Command::LowBandwidth(low));
    }

    /// Asks IDN sources for pictures that fit inside (width, height), or the full size
    /// with `None` (`adapt/1`). NDI sources ignore it.
    pub fn set_max_size(&self, size: Option<(u32, u32)>) {
        let _ = self.cmd.send(Command::MaxSize(size));
    }

    /// Asks IDN sources for one picture in `every` (2 to 600), or every picture with
    /// `None` ([`InputConfig::picture_every`], `adapt/1`), without reconnecting: a source
    /// sending compressed video runs an encoder at that rate. NDI sources ignore it.
    pub fn set_picture_every(&self, every: Option<u32>) {
        let every = every
            .filter(|&n| n > 1)
            .map(|n| n.min(*crate::input::PICTURE_EVERY.end()));
        let _ = self.cmd.send(Command::PictureEvery(every));
    }

    /// Changes the audio channels asked for ([`InputConfig::audio_channels`]); IDN
    /// sources switch at the next block.
    pub fn set_audio_channels(&self, channels: Option<Vec<u16>>) {
        let _ = self.cmd.send(Command::AudioChannels(channels));
    }

    /// Says how a synced input's sound is played by time on a card here
    /// ([`SyncSound`](crate::sync::SyncSound)): what it needs of the group's delay is then
    /// measured ([`SyncStats::sound_adds_ms`](crate::sync::SyncStats::sound_adds_ms)) and,
    /// where asked, counted in the need. `None`: no sound is played (any more). Call it again
    /// when anything of it changes. Nothing without [`InputConfig::sync`].
    pub fn set_sync_sound(&self, sound: Option<crate::sync::SyncSound>) {
        let _ = self.cmd.send(Command::SyncSound(sound));
    }

    /// Switches decoding two pictures at once on or off
    /// ([`InputConfig::parallel_decode`]).
    pub fn set_parallel_decode(&self, on: bool) {
        let _ = self.cmd.send(Command::ParallelDecode(on));
    }

    /// Switches delivering SpeedHQ pictures as coefficients on or off
    /// ([`InputConfig::coefficients`]), from the next picture: an application choosing
    /// between reconstructing on the GPU and the CPU's own decoder, without reconnecting.
    pub fn set_coefficients(&self, on: bool) {
        let _ = self.cmd.send(Command::Coefficients(on));
    }

    /// Says that the program sending the source has ended, which the application knows (it ran
    /// it): the source is lost at once and looked for again, as one that closed the
    /// connection. Without it a program killed and back at its port within a moment is
    /// noticed only by the link's idle timeout, 6 s later: its port answers again.
    pub fn source_ended(&self) {
        let _ = self.cmd.send(Command::SourceEnded);
    }

    /// Stops using the GPU given in [`InputConfig::gpu`]: pictures in this memory from
    /// the next session on, which starts at once. For an application whose GPU failed
    /// (a lost device): its inputs went on handing over pictures there, and after a lost
    /// device every one was black.
    #[cfg(feature = "gpu")]
    pub fn stop_using_gpu(&self) {
        let _ = self.cmd.send(Command::GpuOff);
    }

    /// Gives a picture's RGBA buffer ([`VideoIn::rgba`]) back once the application is
    /// done with it, to be filled again by a later picture. Optional, but worth it from
    /// 4K up: a new 4K buffer costs about 4 ms of page faults per picture on Linux.
    pub fn recycle_rgba(&self, buf: Vec<u8>) {
        let mut spare = self.queue.spare_rgba.lock_ok();
        if spare.len() < SPARE_RGBA {
            spare.push(buf);
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // The worker notices `stop` within 50 ms, unless it is inside a connect or a
        // secure negotiation (up to 5–10 s): then it is left to finish on its own, and
        // the application doesn't wait.
        if let Some(w) = self.worker.take() {
            idn_common::worker::join_within(w, Duration::from_millis(500));
        }
    }
}

/// What `cfg` asks of an output taken in-process: what it would ask it for over the network
/// (connect.rs).
fn local_want(cfg: &InputConfig) -> crate::local::Want {
    crate::local::Want {
        video: cfg.receive_video,
        max_size: cfg.max_size,
        // (A local sender's 16-bit planes come with an HDR or deep picture only.)
        precise: cfg.wants_precise(),
        picture_rate: cfg.picture_rate,
        every: cfg
            .picture_every
            .filter(|n| crate::input::PICTURE_EVERY.contains(n)),
        channels: cfg.audio_channels.clone(),
        takes_420: cfg.accept_420,
        sound_queue: (!cfg.keep_media).then_some(cfg.sound_queue),
        #[cfg(feature = "gpu")]
        gpu: cfg.gpu.is_some(),
    }
}

/// What the application asked meanwhile, kept for the next session of an input whose first
/// was in-process: in its settings, and its tally.
fn note_command(cfg: &mut InputConfig, tally: &mut (bool, bool), c: &Command) {
    match c {
        Command::Tally(program, preview) => *tally = (*program, *preview),
        Command::LowBandwidth(low) => cfg.low_bandwidth = *low,
        Command::MaxSize(size) => cfg.max_size = *size,
        Command::PictureEvery(every) => cfg.picture_every = *every,
        Command::AudioChannels(list) => cfg.audio_channels = list.clone(),
        Command::ParallelDecode(on) => cfg.parallel_decode = Some(*on),
        Command::Coefficients(on) => cfg.coefficients = *on,
        #[cfg(feature = "gpu")]
        Command::GpuOff => cfg.gpu = None,
        // (For the source of that moment only; the sound's need comes again with each of
        // its blocks.)
        Command::Metadata(_)
        | Command::Identify(_)
        | Command::SyncSound(_)
        | Command::SourceEnded => {}
    }
}

/// An input on an output of this process, on its own thread: takes the output's frames, and
/// once it closes ([`InputConfig::reconnect`]) the output again as soon as it is back in
/// this process, or, when something else answers at its address, that over the network.
fn run_local(
    mut cfg: InputConfig,
    output: (u16, std::sync::Weak<crate::sender::Sender>),
    queue: Arc<Queue>,
    stop: Arc<AtomicBool>,
    cmds: Receiver<Command>,
) {
    // (For sound alone: real-time, as over the network, which this thread may go over to.)
    if !cfg.receive_video {
        idn_common::rt::sound_thread(idn_common::rt::Ask::FromCallback);
    }
    let mut tally = (false, false);
    let mut output = Some(output);
    loop {
        if let Some((port, sender)) = output.take() {
            crate::local::run(
                port,
                sender,
                &stop,
                local_want(&cfg),
                &cmds,
                |c| note_command(&mut cfg, &mut tally, c),
                |e| queue.push(e),
                |what| {
                    let mut s = queue.stats.lock_ok();
                    match what {
                        crate::local::Counted::Video => s.video += 1,
                        crate::local::Counted::Audio => s.audio += 1,
                        crate::local::Counted::Thinned => s.thinned += 1,
                        crate::local::Counted::Late(n) => s.late += n,
                        crate::local::Counted::SoundLate(n) => s.dropped += n,
                    }
                },
            );
        }
        if !cfg.reconnect {
            return;
        }
        let source = cfg.source.clone();
        let back = crate::local::look_again(
            &source,
            &stop,
            &cmds,
            |c| note_command(&mut cfg, &mut tally, c),
            || queue.stats.lock_ok().retries += 1,
        );
        match back {
            None => return, // the input is dropped
            Some(crate::local::Back::Here(port, sender)) => {
                let mut s = queue.stats.lock_ok();
                s.reconnects += 1;
                s.retries = 0;
                output = Some((port, sender));
            }
            Some(crate::local::Back::Elsewhere) => {
                match Worker::new(cfg.clone(), queue.clone(), stop.clone()) {
                    Ok(mut w) => {
                        // It was connected: the next time counts as a reconnect.
                        w.finding.ever_connected = true;
                        w.tally = tally;
                        return w.run(cmds);
                    }
                    // No local ports now: said, and tried again.
                    Err(e) => queue.push(InputEvent::Error(format!(
                        "receiving {source} over the network: {e}"
                    ))),
                }
            }
        }
    }
}

/// Combines the two fields of an interlaced frame (field 1 holds the even lines, field
/// 2 the odd lines) into one picture, their [`precise`](Picture::precise) planes too. An
/// input does it by itself unless [`InputConfig::raw_fields`] is on. `None` if they don't
/// belong together: a different layout or width, or heights more than one line apart (a
/// source that changed format between the fields, or a bad one). The new planes' memory
/// comes from what pictures hand back ([`Picture::recycle`], worth calling on the fields).
pub fn weave_fields(f1: &Picture, f2: &Picture) -> Option<Picture> {
    let height = f1.height + f2.height;
    // The frame's own plane sizes: two 4:2:0 fields of odd height have a chroma row more
    // than their frame.
    let rows: Vec<usize> = f1
        .fourcc
        .plane_sizes(f1.width, height)
        .iter()
        .map(|&(_, h)| h)
        .collect();
    // Planes (width, height, samples) of a field pair that give `rows` between them.
    let fits = |a: (usize, usize, usize), b: (usize, usize, usize), rows: usize| {
        a.0 > 0
            && a.0 == b.0
            && a.1 >= rows.div_ceil(2)
            && b.1 >= rows / 2
            && a.2 == a.0 * a.1
            && b.2 == b.0 * b.1
    };
    let size = |p: &Plane| (p.width, p.height, p.data.len());
    if f1.fourcc != f2.fourcc
        || f1.width != f2.width
        || !(f1.height == f2.height || f1.height == f2.height + 1)
        || f1.planes.len() != rows.len()
        || f2.planes.len() != rows.len()
        || !f1
            .planes
            .iter()
            .zip(&f2.planes)
            .zip(&rows)
            .all(|((a, b), &r)| fits(size(a), size(b), r))
    {
        return None;
    }
    let planes = f1
        .planes
        .iter()
        .zip(&f2.planes)
        .zip(&rows)
        .map(|((a, b), &height)| {
            let mut data = Plane::buffer(a.width * height);
            weave_rows(&a.data, &b.data, a.width, &mut data);
            Plane {
                width: a.width,
                height,
                data,
            }
        })
        .collect();
    let size = |p: &Plane16| (p.width, p.height, p.data.len());
    let precise = match (&f1.precise, &f2.precise) {
        (Some(p1), Some(p2))
            if p1.len() == rows.len()
                && p2.len() == rows.len()
                && p1
                    .iter()
                    .zip(p2)
                    .zip(&rows)
                    .all(|((a, b), &r)| fits(size(a), size(b), r)) =>
        {
            Some(
                p1.iter()
                    .zip(p2)
                    .zip(&rows)
                    .map(|((a, b), &height)| {
                        let mut data = Plane16::buffer(a.width * height);
                        weave_rows(&a.data, &b.data, a.width, &mut data);
                        Plane16 {
                            width: a.width,
                            height,
                            data,
                        }
                    })
                    .collect(),
            )
        }
        _ => None,
    };
    Some(Picture {
        fourcc: f1.fourcc,
        width: f1.width,
        height,
        format: f1.format,
        quality: f1.quality,
        short_dc: f1.short_dc,
        high_precision: f1.high_precision,
        planes,
        precise,
        coefficients: None,
    })
}

/// Fills `out` with rows of `width` samples, the even ones `a`'s and the odd ones `b`'s.
fn weave_rows<T: Copy>(a: &[T], b: &[T], width: usize, out: &mut [T]) {
    for (y, row) in out.chunks_exact_mut(width).enumerate() {
        let from = if y % 2 == 0 { a } else { b };
        row.copy_from_slice(&from[y / 2 * width..][..width]);
    }
}
