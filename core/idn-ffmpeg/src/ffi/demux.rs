//! Reading files and devices (libavformat): streams, packets, seeking.

use super::*;

/// One packet read from a file.
pub struct ReadPacket {
    pub stream: usize,
    pub data: Vec<u8>,
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub keyframe: bool,
    /// The demuxer's samples to skip (`AV_PKT_DATA_SKIP_SAMPLES`: an AAC file's priming
    /// at its start, its padding at its end), handed to the decoder with the packet.
    pub skip: Option<Vec<u8>>,
}

/// A stream of a file, as the demuxer describes it.
pub struct StreamInfo {
    pub index: usize,
    pub video: bool,
    pub codec_id: ff::AVCodecID,
    pub time_base: (i32, i32),
    pub frame_rate: (i32, i32),
    pub width: usize,
    pub height: usize,
    /// Pictures the decoder must hold back (B-frames); 0 for none.
    pub video_delay: i32,
    pub extradata: Vec<u8>,
    pub params: Params,
    /// Audio: channels and sample rate.
    pub channels: u32,
    pub sample_rate: u32,
    /// Video: how far the picture is to be turned counter-clockwise to show it upright,
    /// 0, 90, 180 or 270 (a phone's portrait video is stored landscape with this).
    pub rotation: u16,
    /// Its first timestamp and its length (stream ticks), where the file says.
    pub start: Option<i64>,
    pub duration: Option<i64>,
    /// Video: its pixel format and colour description as the file states them.
    pub pix_fmt: c_int,
    pub color_space: ff::AVColorSpace,
    pub color_trc: ff::AVColorTransferCharacteristic,
    pub color_primaries: ff::AVColorPrimaries,
    pub color_range: ff::AVColorRange,
    /// Video: the lowest rate all its timestamps fit (FFmpeg's `r_frame_rate`), beside
    /// the average (`frame_rate`); far apart: a variable frame rate.
    pub base_frame_rate: (i32, i32),
    /// Video: how its fields are stored, as the file states.
    pub field_order: ff::AVFieldOrder,
    /// Bits a second, as the file states (0: it doesn't).
    pub bit_rate: i64,
    /// Video: a picture attached to the file (a sound file's cover), not a video.
    pub attached_picture: bool,
    /// Video: how much wider than high a sample is shown (0 over anything: not stated).
    pub sample_aspect: (i32, i32),
}

/// `AV_DISPOSITION_ATTACHED_PIC` (FFmpeg's stream dispositions).
const ATTACHED_PICTURE: c_int = 1 << 10;

/// The display rotation of a stream's parameters (its display matrix), counter-clockwise
/// degrees rounded to a quarter turn: what FFmpeg's own players apply.
pub(super) fn rotation_of(cp: &ff::AVCodecParameters) -> u16 {
    // SAFETY: the side data of live codec parameters; a display matrix is read only when
    // FFmpeg gives one of at least its 9 × 4 bytes.
    unsafe {
        let sd = ff::av_packet_side_data_get(
            cp.coded_side_data,
            cp.nb_coded_side_data,
            ff::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
        );
        if sd.is_null() || (*sd).size < 36 || (*sd).data.is_null() {
            return 0;
        }
        quarter_turns((*sd).data)
    }
}

/// The turn a display matrix (`matrix`: its 9 × 4 bytes) asks for, counter-clockwise
/// degrees rounded to a quarter turn.
///
/// # Safety
/// `matrix` points at a live display matrix of FFmpeg's.
pub(super) unsafe fn quarter_turns(matrix: *const u8) -> u16 {
    // SAFETY: this function's contract.
    let deg = unsafe { ff::av_display_rotation_get(matrix as *const i32) };
    if !deg.is_finite() {
        return 0;
    }
    (((deg / 90.0).round() as i64).rem_euclid(4) * 90) as u16
}

/// An open file (or URL) to read.
pub struct Demuxer {
    ic: *mut ff::AVFormatContext,
    pkt: Packet,
    pub streams: Vec<StreamInfo>,
    /// The duration, if the file says.
    pub duration_us: Option<i64>,
    /// The file's first timestamp (microseconds; 0 when it doesn't say): where its
    /// timeline starts. An MP3 from LAME starts at 25 ms (the encoder's delay, skipped).
    pub start_us: i64,
    /// The whole file's bits a second, as FFmpeg reads it (0: not known).
    pub bit_rate: i64,
    /// A file's path, to read it again from the start ([`Demuxer::rewind`]).
    path: Option<String>,
    /// Opened by [`Demuxer::open_local`], and again so.
    local: bool,
    /// Nothing read or sought since it was opened: it is at its start.
    fresh: bool,
    /// Its stop flag and read deadline: they interrupt whatever FFmpeg waits on (kept
    /// alive with the context, which points at it).
    interrupt: Option<std::sync::Arc<Interrupt>>,
    /// How long one read may wait for data ([`Demuxer::set_read_timeout`]).
    read_timeout: Option<std::time::Duration>,
}

/// Whether this side listens at the address `path` (`?listen=1`): it waits for its caller.
pub(crate) fn listens(path: &str) -> bool {
    path.split_once('?')
        .is_some_and(|(_, q)| q.split('&').any(|o| o.starts_with("listen")))
}

/// Whether what comes from the address `path` comes once only: from a caller, over the one
/// connection it makes (opening the address again waits for another).
fn read_once(path: &str) -> bool {
    let srt_listener = || {
        path.to_ascii_lowercase().starts_with("srt://")
            && path
                .split_once('?')
                .is_some_and(|(_, q)| q.split('&').any(|o| o == "mode=listener"))
    };
    path.contains("://") && (listens(path) || srt_listener())
}

/// How long opening a file at a network address may take, and then reading what it holds
/// ([`set_address_wait`], else `IDN_MEDIA_OPEN_WAIT_S`): a server that takes the connection
/// and never answers was waited for without end.
pub fn address_wait() -> std::time::Duration {
    let given = ADDRESS_WAIT_MS.load(std::sync::atomic::Ordering::Relaxed);
    if given > 0 {
        return std::time::Duration::from_millis(given);
    }
    static SAID: std::sync::Once = std::sync::Once::new();
    let set = idn_common::switches::value("IDN_MEDIA_OPEN_WAIT_S");
    let (secs, why) = open_wait(set.as_deref());
    if let Some(why) = why {
        SAID.call_once(|| idn_common::log::log_or_stderr(&why));
    }
    std::time::Duration::from_secs(secs)
}

/// What [`set_address_wait`] set, ms (0: nothing).
static ADDRESS_WAIT_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Sets how long opening a file at a network address may take, and then reading what it
/// holds, for the whole program: 1 to 600 s (one outside is brought to the nearest). `None`:
/// `IDN_MEDIA_OPEN_WAIT_S`'s again, else 10 s. In force for what is opened from now on.
pub fn set_address_wait(wait: Option<std::time::Duration>) {
    let (least, most) = (1_000, 600_000);
    let ms = wait.map_or(0, |w| w.as_millis().clamp(least, most) as u64);
    ADDRESS_WAIT_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

/// The seconds `IDN_MEDIA_OPEN_WAIT_S` set to `set` gives, and what to say of a value that
/// isn't taken as it is. (One out of range was cut, one unreadable passed over, unsaid.)
fn open_wait(set: Option<&str>) -> (u64, Option<String>) {
    const DEFAULT: u64 = 10;
    let Some(v) = set.map(str::trim).filter(|v| !v.is_empty()) else {
        return (DEFAULT, None);
    };
    let used = v.parse::<u64>().map_or(DEFAULT, |s| s.clamp(1, 600));
    let why = (v.parse::<u64>().ok() != Some(used)).then(|| {
        format!("media: IDN_MEDIA_OPEN_WAIT_S {v:?}: whole seconds, 1 to 600; {used} s used")
    });
    (used, why)
}

/// How often a local playlist without an end is looked at again with nothing new in it before it
/// is taken for ended (`IDN_MEDIA_PLAYLIST_LOOKS`): FFmpeg looks about each half part's length,
/// a thousand times.
fn playlist_looks() -> u32 {
    static SAID: std::sync::Once = std::sync::Once::new();
    let set = idn_common::switches::value("IDN_MEDIA_PLAYLIST_LOOKS");
    let (looks, why) = looks(set.as_deref());
    if let Some(why) = why {
        SAID.call_once(|| idn_common::log::log_or_stderr(&why));
    }
    looks
}

/// The looks `IDN_MEDIA_PLAYLIST_LOOKS` set to `set` gives, and what to say of a value that isn't
/// taken as it is.
fn looks(set: Option<&str>) -> (u32, Option<String>) {
    const DEFAULT: u32 = 20;
    let Some(v) = set.map(str::trim).filter(|v| !v.is_empty()) else {
        return (DEFAULT, None);
    };
    let given = v.parse::<u32>().ok();
    let used = given.map_or(DEFAULT, |n| n.clamp(2, 1000));
    let why = (given != Some(used))
        .then(|| format!("media: IDN_MEDIA_PLAYLIST_LOOKS {v:?}: 2 to 1000; {used} used"));
    (used, why)
}

/// Whether files of the format FFmpeg calls `name` are lists of others, which it reads by itself.
fn names_files(name: &CStr) -> bool {
    let mut names = name.to_bytes().split(|c| *c == b',');
    names.any(|n| matches!(n, b"hls" | b"concat" | b"dash"))
}

/// What ends FFmpeg's waits once it is set.
enum Ends {
    /// All of them.
    All(std::sync::Arc<std::sync::atomic::AtomicBool>),
    /// Those of a playlist here, which may wait for parts that never come. Any other file here
    /// is read to where its reader wants it.
    List(std::sync::Arc<std::sync::atomic::AtomicBool>),
}

thread_local! {
    /// The context this thread reads a packet of now, if how much it reads is limited. (FFmpeg
    /// may ask from a thread of its own too, which must not look at it.)
    static LIMITED: std::cell::Cell<*mut ff::AVFormatContext> =
        const { std::cell::Cell::new(ptr::null_mut()) };
}

/// What interrupts FFmpeg's waits on a network stream: `stop`, or a read that waited past
/// its deadline. FFmpeg asks before each piece it reads, of a file here too, so it also sees
/// how far a read is.
struct Interrupt {
    /// `None`: nothing ends its waits.
    stop: Option<Ends>,
    /// It was seen to be a playlist of files here.
    list: std::sync::atomic::AtomicBool,
    /// The bytes read of it at most (0: as many as there are), and whether there were more.
    most: std::sync::atomic::AtomicU64,
    more: std::sync::atomic::AtomicBool,
    /// The context of a file here, to see where it reads (null: not a file, or it is closed).
    file: std::sync::atomic::AtomicPtr<ff::AVFormatContext>,
    epoch: std::time::Instant,
    /// When the read under way gives up: ms after `epoch` (0: no deadline).
    deadline_ms: std::sync::atomic::AtomicU64,
}

impl Interrupt {
    /// The flag that ends its waits, if one does.
    fn flag(&self) -> Option<&std::sync::Arc<std::sync::atomic::AtomicBool>> {
        match self.stop.as_ref()? {
            Ends::All(s) => Some(s),
            Ends::List(s) => {
                let list = self.list.load(std::sync::atomic::Ordering::Relaxed);
                list.then_some(s)
            }
        }
    }

    fn stopped(&self) -> bool {
        self.flag()
            .is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Whether more was read of it than [`Demuxer::set_read_most`] lets.
    fn too_large(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let most = self.most.load(Relaxed);
        if most == 0 || self.more.load(Relaxed) {
            return self.more.load(Relaxed);
        }
        let ic = LIMITED
            .try_with(std::cell::Cell::get)
            .unwrap_or(ptr::null_mut());
        // SAFETY: set only while this very thread reads a packet of an open context, which
        // closes nothing of its own meanwhile; its `pb` is null or live.
        let at = unsafe {
            match ic.is_null() || (*ic).pb.is_null() {
                true => 0,
                false => (*(*ic).pb).pos,
            }
        };
        let more = u64::try_from(at).is_ok_and(|at| at > most);
        if more {
            self.more.store(true, Relaxed);
        }
        more
    }

    /// Says where a file here is being read ([`crate::steps::reaches`]). A playlist's own place
    /// stands still while the files it names are read: each piece of those is a place more.
    ///
    /// # Safety
    /// Called by FFmpeg, on the thread that uses the context.
    unsafe fn says_place(&self) {
        let ic = self.file.load(std::sync::atomic::Ordering::Relaxed);
        // SAFETY: a context that is set here is open, and used by this very thread now; its
        // `pb` is null or live.
        unsafe {
            if ic.is_null() {
                return;
            }
            let format = (*ic).iformat;
            if !format.is_null()
                && !(*format).name.is_null()
                && names_files(CStr::from_ptr((*format).name))
            {
                self.list.store(true, std::sync::atomic::Ordering::Relaxed);
                crate::steps::reaches_more();
            } else if !(*ic).pb.is_null() {
                crate::steps::reaches((*(*ic).pb).pos);
            }
        }
    }

    fn late(&self) -> bool {
        match self.deadline_ms.load(std::sync::atomic::Ordering::Relaxed) {
            0 => false,
            d => self.epoch.elapsed().as_millis() as u64 >= d,
        }
    }
}

/// Opening gave up: nothing answered in time.
#[derive(Debug)]
struct NoCaller;

impl std::fmt::Display for NoCaller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no answer")
    }
}

impl std::error::Error for NoCaller {}

unsafe extern "C" fn demux_interrupt(opaque: *mut std::ffi::c_void) -> c_int {
    // SAFETY: `opaque` is the Interrupt in the Demuxer's `interrupt`, alive as long as the
    // context that calls this.
    let i = unsafe { &*(opaque as *const Interrupt) };
    // SAFETY: FFmpeg calls this as it reads, on the thread that reads.
    unsafe { i.says_place() };
    c_int::from(i.stopped() || i.late() || i.too_large())
}

// SAFETY: the format context and packet are its own, used through &mut self; the stop
// flag is an atomic.
unsafe impl Send for Demuxer {}

/// Every entry of a dictionary of FFmpeg's.
///
/// # Safety
/// `d` is null or a live dictionary.
unsafe fn tags_of(d: *const ff::AVDictionary) -> Vec<(String, String)> {
    /// `AV_DICT_IGNORE_SUFFIX`: with an empty key, every entry one after the other.
    const EVERY: c_int = 2;
    let mut all = Vec::new();
    let mut at: *const ff::AVDictionaryEntry = ptr::null();
    loop {
        // SAFETY: the caller's dictionary (null has no entries), a NUL-terminated key, and
        // the entry it gave last; an entry's key and value are NUL-terminated strings.
        unsafe {
            at = ff::av_dict_get(d, c"".as_ptr(), at, EVERY);
            if at.is_null() {
                return all;
            }
            let text =
                |p: *const std::ffi::c_char| CStr::from_ptr(p).to_string_lossy().into_owned();
            all.push((text((*at).key), text((*at).value)));
        }
    }
}

impl Drop for Demuxer {
    fn drop(&mut self) {
        let _reads = crate::steps::reads();
        if let Some(i) = &self.interrupt {
            i.file
                .store(ptr::null_mut(), std::sync::atomic::Ordering::Relaxed);
        }
        // SAFETY: the context opened in `open_with`, closed once.
        unsafe { ff::avformat_close_input(&mut self.ic) };
    }
}

impl Demuxer {
    /// A file, or one at a network address: that is given up when opening it, or then
    /// reading what it holds, takes longer than [`address_wait`]. Its later reads wait as
    /// long as it takes ([`Demuxer::set_read_timeout`]), until its
    /// [stop flag](Demuxer::stop_flag) is set.
    pub fn open(path: &str) -> io::Result<Self> {
        Demuxer::open_until(path, Default::default())
    }

    /// As [`Demuxer::open`], a network address waited for no longer once `stop` is set (its
    /// [stop flag](Demuxer::stop_flag) from here on): for a thread that is stopped while it
    /// still opens.
    pub fn open_until(
        path: &str,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> io::Result<Self> {
        Demuxer::open_within(path, address_wait(), stop)
    }

    /// As [`Demuxer::open`], an address waited for no longer than `wait`, and until `stop`.
    fn open_within(
        path: &str,
        wait: std::time::Duration,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> io::Result<Self> {
        // (An address this side listens at waits for its caller as long as it takes.)
        // (Its `stop` ends that wait too: a player waiting for one couldn't be stopped.)
        let address = path.contains("://");
        // (A listener whose key nothing checks: not opened, here as in `ingest`.)
        if let Some(why) = address.then(|| crate::ingest::srt_refused(path)).flatten() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
        }
        let limit = (address && !listens(path)).then_some(wait);
        let stop = Some(match address {
            true => Ends::All(stop),
            false => Ends::List(stop),
        });
        let mut d =
            Demuxer::open_with(path, ptr::null(), &[], stop, limit, limit).map_err(|e| {
                if e.get_ref().is_some_and(|e| e.is::<NoCaller>()) {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "opening {}: no answer in {} s",
                            crate::mux::redact(path),
                            wait.as_secs()
                        ),
                    )
                } else {
                    e
                }
            })?;
        d.path = Some(path.to_owned());
        Ok(d)
    }

    /// A file on this machine that anyone may have made: nothing but files is opened for
    /// it, whatever it names inside (a playlist its addresses), and opening and reading it
    /// end once `stop` is set (its [stop flag](Demuxer::stop_flag)).
    pub fn open_local(
        path: &str,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> io::Result<Self> {
        let only_files = [("protocol_whitelist", "file")];
        let mut d = Demuxer::open_with(
            path,
            ptr::null(),
            &only_files,
            Some(Ends::All(stop)),
            None,
            None,
        )?;
        d.path = Some(path.to_owned());
        d.local = true;
        Ok(d)
    }

    /// What ends its waits on the network once set, for the thread that stops the one
    /// reading; those of a playlist here for its parts too (any other file on this machine has
    /// no such waits: a flag nothing looks at).
    pub fn stop_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.interrupt
            .as_ref()
            .and_then(|i| i.flag().cloned())
            .unwrap_or_default()
    }

    /// Whether it is a caller's stream, which comes once only: read further, there is no way
    /// back but another caller's ([`Demuxer::rewind`] waits for one).
    pub fn read_once(&self) -> bool {
        self.path.as_deref().is_some_and(read_once)
    }

    /// Back to the start, as when opened: a file is opened again, unless nothing was read
    /// of it yet (an address this side listens at was opened twice before it played: the
    /// first caller's stream was dropped, and the second's was shown). A seek to 0 misses
    /// what comes before it: an AAC file's priming packet and the samples to skip with
    /// it, so the decoder started cold and the first 10 ms of sound came out wrong (a
    /// looped file's sound 10 ms late at every seam).
    pub fn rewind(&mut self) -> io::Result<()> {
        if self.fresh {
            return Ok(());
        }
        match self.path.clone() {
            Some(p) => {
                let read_timeout = self.read_timeout;
                *self = if self.local {
                    Demuxer::open_local(&p, self.stop_flag())?
                } else {
                    Demuxer::open_within(&p, address_wait(), self.stop_flag())?
                };
                self.read_timeout = read_timeout;
                Ok(())
            }
            None => self.seek(0),
        }
    }

    /// A network stream (`srt://`, `rist://`, `rtsp://`, …) with FFmpeg's options for it,
    /// which `stop` interrupts: opening, and every read after (a listener nobody calls, a pull that stalled: they waited for ever, and the
    /// thread was left behind holding its source and port). Once it is open, reading what
    /// it holds (its streams) gives up after `probe_timeout` (`None`: as long as it takes).
    pub fn open_url_until(
        url: &str,
        options: &[(&str, &str)],
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        probe_timeout: Option<std::time::Duration>,
    ) -> io::Result<Self> {
        Demuxer::open_with(
            url,
            ptr::null(),
            options,
            Some(Ends::All(stop)),
            None,
            probe_timeout,
        )
    }

    /// A capture device (roadmap R.19): FFmpeg's input `format` (`x11grab`, `v4l2`,
    /// `dshow`, `lavfi`, …) at `url`, with its options (`framerate`, `video_size`, …).
    #[cfg(feature = "capture")]
    pub fn open_device(format: &str, url: &str, options: &[(&str, &str)]) -> io::Result<Self> {
        devices_registered()?;
        let f = CString::new(format).map_err(io::Error::other)?;
        // SAFETY: a NUL-terminated name; the result is checked for null.
        let fmt = unsafe { ff::av_find_input_format(f.as_ptr()) };
        if fmt.is_null() {
            return Err(io::Error::other(format!(
                "this FFmpeg has no {format:?} capture"
            )));
        }
        Demuxer::open_with(url, fmt, options, None, None, None)
    }

    fn open_with(
        path: &str,
        fmt: *const ff::AVInputFormat,
        options: &[(&str, &str)],
        stop: Option<Ends>,
        open_timeout: Option<std::time::Duration>,
        probe_timeout: Option<std::time::Duration>,
    ) -> io::Result<Self> {
        let _reads = crate::steps::reads();
        let p = CString::new(path).map_err(io::Error::other)?;
        // The options first: a NUL in one returns before anything is allocated.
        // (Not a capture device, which is no file.)
        let file = fmt.is_null() && !path.contains("://");
        // (A format that doesn't know it leaves it.)
        let looks = file.then(|| playlist_looks().to_string());
        let looks = looks.as_deref().map(|n| ("m3u8_hold_counters", n));
        let opts = options
            .iter()
            .copied()
            .chain(looks)
            .map(|(k, v)| -> Result<(CString, CString), std::ffi::NulError> {
                Ok((CString::new(k)?, CString::new(v)?))
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::other)?;
        let mut ic = ptr::null_mut();
        let interrupt = (stop.is_some() || file).then(|| {
            std::sync::Arc::new(Interrupt {
                stop,
                list: Default::default(),
                most: Default::default(),
                more: Default::default(),
                file: Default::default(),
                epoch: std::time::Instant::now(),
                deadline_ms: Default::default(),
            })
        });
        if let Some(s) = &interrupt {
            // Made first, so the interruption is there while opening (on a failed open
            // avformat_open_input frees it).
            // SAFETY: a plain allocation, checked for null.
            ic = unsafe { ff::avformat_alloc_context() };
            if ic.is_null() {
                return Err(io::Error::other("out of memory"));
            }
            if file {
                s.file.store(ic, std::sync::atomic::Ordering::Relaxed);
            }
            // SAFETY: `ic` just allocated; `opaque` points into the Arc the Demuxer keeps for as
            // long as the context.
            unsafe {
                (*ic).interrupt_callback = ff::AVIOInterruptCB {
                    callback: Some(demux_interrupt),
                    opaque: std::sync::Arc::as_ptr(s) as *mut std::ffi::c_void,
                };
            }
        }
        let mut dict: *mut ff::AVDictionary = ptr::null_mut();
        for (k, v) in &opts {
            // SAFETY: NUL-terminated strings, copied into the dictionary.
            unsafe { ff::av_dict_set(&mut dict, k.as_ptr(), v.as_ptr(), 0) };
        }
        // Opening gives up when it isn't done in time.
        let opening = match (&interrupt, open_timeout) {
            (Some(i), Some(t)) => {
                let at = (i.epoch.elapsed() + t).as_millis().max(1) as u64;
                i.deadline_ms
                    .store(at, std::sync::atomic::Ordering::Relaxed);
                Some(i.clone())
            }
            _ => None,
        };
        // SAFETY: `ic` is null or ours (FFmpeg frees it on failure); `fmt` is null or FFmpeg's;
        // the dictionary is ours.
        let r = unsafe { ff::avformat_open_input(&mut ic, p.as_ptr(), fmt, &mut dict) };
        // SAFETY: the dictionary of the call above, freed once.
        unsafe { ff::av_dict_free(&mut dict) };
        if let Some(i) = opening {
            let late = i.late();
            i.deadline_ms.store(0, std::sync::atomic::Ordering::Relaxed);
            // (A stop is an error as before; an open that finished is kept, late or not.)
            if r < 0 && late && !i.stopped() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, NoCaller));
            }
        }
        // A stream's address may hold a login or a passphrase: hidden in the message.
        check(r, &format!("opening {}", crate::mux::redact(path)))?;
        let mut d = Demuxer {
            ic,
            pkt: Packet::checked()?,
            streams: Vec::new(),
            duration_us: None,
            start_us: 0,
            bit_rate: 0,
            path: None,
            local: false,
            fresh: true,
            interrupt,
            read_timeout: None,
        };
        // Reading what it holds waits on whoever sends it: limited, as reads are (a pusher
        // gone quiet after connecting held an RTMP listener for good).
        let probing = match (&d.interrupt, probe_timeout) {
            (Some(i), Some(t)) => {
                let at = (i.epoch.elapsed() + t).as_millis().max(1) as u64;
                i.deadline_ms
                    .store(at, std::sync::atomic::Ordering::Relaxed);
                Some((i.clone(), t))
            }
            _ => None,
        };
        // SAFETY: `ic` opened above.
        let found = unsafe { ff::avformat_find_stream_info(ic, ptr::null_mut()) };
        if let Some((i, t)) = probing {
            let late = i.late();
            i.deadline_ms.store(0, std::sync::atomic::Ordering::Relaxed);
            // (Cut short: what it found may be part of it; not taken.)
            if late {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "nothing came for {} s while reading its streams",
                        t.as_secs()
                    ),
                ));
            }
        }
        // SAFETY: `ic` opened above; its `nb_streams` streams and their parameters are FFmpeg's,
        // read (and copied) while it is open.
        unsafe {
            check(found, "reading the file")?;
            d.bit_rate = (*ic).bit_rate.max(0);
            let dur = (*ic).duration;
            d.duration_us = (dur > 0).then_some(dur);
            let start = (*ic).start_time;
            d.start_us = if start == ff::AV_NOPTS_VALUE {
                0
            } else {
                start
            };
            for i in 0..(*ic).nb_streams as usize {
                let st = &**(*ic).streams.add(i);
                let cp = &*st.codecpar;
                let video = cp.codec_type == ff::AVMediaType::AVMEDIA_TYPE_VIDEO;
                if !video && cp.codec_type != ff::AVMediaType::AVMEDIA_TYPE_AUDIO {
                    continue;
                }
                let extradata = if cp.extradata.is_null() {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(cp.extradata, cp.extradata_size as usize).to_vec()
                };
                let params = Params(oom(ff::avcodec_parameters_alloc())?);
                check(ff::avcodec_parameters_copy(params.0, st.codecpar), "stream")?;
                d.streams.push(StreamInfo {
                    index: i,
                    video,
                    codec_id: cp.codec_id,
                    time_base: (st.time_base.num, st.time_base.den),
                    frame_rate: (st.avg_frame_rate.num, st.avg_frame_rate.den),
                    width: cp.width.max(0) as usize,
                    height: cp.height.max(0) as usize,
                    video_delay: cp.video_delay,
                    extradata,
                    params,
                    channels: cp.ch_layout.nb_channels.max(0) as u32,
                    sample_rate: cp.sample_rate.max(0) as u32,
                    rotation: if video { rotation_of(cp) } else { 0 },
                    start: (st.start_time != ff::AV_NOPTS_VALUE).then_some(st.start_time),
                    duration: (st.duration != ff::AV_NOPTS_VALUE && st.duration > 0)
                        .then_some(st.duration),
                    pix_fmt: cp.format,
                    color_space: cp.color_space,
                    color_trc: cp.color_trc,
                    color_primaries: cp.color_primaries,
                    color_range: cp.color_range,
                    base_frame_rate: (st.r_frame_rate.num, st.r_frame_rate.den),
                    field_order: cp.field_order,
                    bit_rate: cp.bit_rate.max(0),
                    attached_picture: st.disposition & ATTACHED_PICTURE != 0,
                    sample_aspect: (cp.sample_aspect_ratio.num, cp.sample_aspect_ratio.den),
                });
            }
        }
        Ok(d)
    }

    /// Only stream `index` is read from here on, the others' packets left in the file where
    /// its format allows it. (Until it is opened again: [`Demuxer::rewind`] once read.)
    pub fn read_only(&mut self, index: usize) {
        // SAFETY: our open context's own streams, a plain field of each set.
        unsafe {
            for i in 0..(*self.ic).nb_streams as usize {
                if i != index {
                    (**(*self.ic).streams.add(i)).discard = ff::AVDiscard::AVDISCARD_ALL;
                }
            }
        }
    }

    /// The file's own tags (`title`, `artist`, …), as it names them.
    pub fn tags(&self) -> Vec<(String, String)> {
        // SAFETY: our open context; its dictionary (or null) lives as long.
        unsafe { tags_of((*self.ic).metadata) }
    }

    /// Stream `index`'s own tags (`language`, `title`, …), as the file names them.
    pub fn stream_tags(&self, index: usize) -> Vec<(String, String)> {
        // SAFETY: our open context's own streams, looked at below their number; a stream's
        // dictionary (or null) lives as long as the context.
        unsafe {
            if index >= (*self.ic).nb_streams as usize {
                return Vec::new();
            }
            tags_of((**(*self.ic).streams.add(index)).metadata)
        }
    }

    /// The file's chapters; one that doesn't say where it starts is left out.
    pub fn chapters(&self) -> Vec<crate::mux::Chapter> {
        // SAFETY: our open context: `chapters` is a list of `nb_chapters` live chapters (null
        // when there are none).
        unsafe {
            let n = if (*self.ic).chapters.is_null() {
                0
            } else {
                (*self.ic).nb_chapters as usize
            };
            (0..n)
                .filter_map(|i| {
                    let c = &**(*self.ic).chapters.add(i);
                    let ms = |t: i64| {
                        let (num, den) = (c.time_base.num, c.time_base.den.max(1));
                        i64::try_from(i128::from(t) * 1000 * i128::from(num) / i128::from(den)).ok()
                    };
                    let start_ms = ms(c.start).filter(|_| c.start != ff::AV_NOPTS_VALUE)?;
                    let end_ms = ms(c.end).filter(|_| c.end != ff::AV_NOPTS_VALUE);
                    let title = tags_of(c.metadata).into_iter().find(|(k, _)| k == "title");
                    Some(crate::mux::Chapter {
                        start_ms,
                        end_ms: end_ms.unwrap_or(start_ms).max(start_ms),
                        name: title.map(|(_, v)| v).unwrap_or_default(),
                    })
                })
                .collect()
        }
    }

    /// A network stream's reads give up when nothing came for `t` (`None`: they wait as
    /// long as it takes). Only for a network address (a file's reads don't wait so);
    /// opening (a listener waiting for its caller) is not limited by it.
    pub fn set_read_timeout(&mut self, t: Option<std::time::Duration>) {
        self.read_timeout = t;
    }

    /// No more than `bytes` are read of what a network address sends: past them
    /// [`read`](Self::read) is an error, also in the middle of a packet. (What opening it read
    /// counts.)
    pub fn set_read_most(&mut self, bytes: u64) {
        if let Some(i) = &self.interrupt {
            i.most.store(bytes, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The next packet; `None` at the end.
    pub fn read(&mut self) -> io::Result<Option<ReadPacket>> {
        self.fresh = false;
        // The read's deadline, for the interrupt callback; cleared after.
        let armed = match (&self.interrupt, self.read_timeout) {
            (Some(i), Some(t)) if matches!(i.stop, Some(Ends::All(_))) => {
                let at = (i.epoch.elapsed() + t).as_millis().max(1) as u64;
                i.deadline_ms
                    .store(at, std::sync::atomic::Ordering::Relaxed);
                Some(i)
            }
            _ => None,
        };
        let r = {
            let _reads = crate::steps::reads();
            LIMITED.set(self.ic);
            // SAFETY: our open context and packet.
            let r = unsafe { ff::av_read_frame(self.ic, self.pkt.0) };
            LIMITED.set(ptr::null_mut());
            r
        };
        if let Some(i) = &self.interrupt
            && i.more.load(std::sync::atomic::Ordering::Relaxed)
        {
            let most = i.most.load(std::sync::atomic::Ordering::Relaxed) >> 20;
            i.deadline_ms.store(0, std::sync::atomic::Ordering::Relaxed);
            // SAFETY: our packet, blank or read just now.
            unsafe { ff::av_packet_unref(self.pkt.0) };
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("more than {most} MB came"),
            ));
        }
        if let Some(i) = armed {
            let late = i.late();
            i.deadline_ms.store(0, std::sync::atomic::Ordering::Relaxed);
            if r < 0 && r != ff::AVERROR_EOF && late {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "nothing came for {} s",
                        self.read_timeout.unwrap_or_default().as_secs()
                    ),
                ));
            }
        }
        // SAFETY: our open context and packet; the packet's data and side data are copied out
        // before it is unreferenced.
        unsafe {
            if r == ff::AVERROR_EOF {
                return Ok(None);
            }
            check(r, "reading")?;
            let p = &*self.pkt.0;
            let none = |v: i64| (v != ff::AV_NOPTS_VALUE).then_some(v);
            let mut n = 0usize;
            let sd = ff::av_packet_get_side_data(
                self.pkt.0,
                ff::AVPacketSideDataType::AV_PKT_DATA_SKIP_SAMPLES,
                &mut n,
            );
            let out = ReadPacket {
                stream: p.stream_index as usize,
                data: packet_bytes(self.pkt.0),
                pts: none(p.pts),
                dts: none(p.dts),
                keyframe: p.flags & ff::AV_PKT_FLAG_KEY as c_int != 0,
                skip: (!sd.is_null() && n > 0).then(|| std::slice::from_raw_parts(sd, n).to_vec()),
            };
            ff::av_packet_unref(self.pkt.0);
            Ok(Some(out))
        }
    }

    /// The container's name as FFmpeg says it (`mov,mp4,m4a,3gp,3g2,mj2`, …).
    pub fn format_name(&self) -> String {
        // SAFETY: our open context; its input format and name are FFmpeg's static data.
        unsafe {
            let f = (*self.ic).iformat;
            if f.is_null() || (*f).name.is_null() {
                return String::new();
            }
            std::ffi::CStr::from_ptr((*f).name)
                .to_string_lossy()
                .into_owned()
        }
    }

    /// Seeks to the keyframe at or before `us` (microseconds from the start).
    pub fn seek(&mut self, us: i64) -> io::Result<()> {
        self.fresh = false;
        let _reads = crate::steps::reads();
        check(
            // SAFETY: our open context.
            unsafe { ff::av_seek_frame(self.ic, -1, us, ff::AVSEEK_FLAG_BACKWARD as c_int) },
            "seeking",
        )
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Playlists are told from files that hold their pictures themselves.
    #[test]
    fn a_playlist_names_other_files() {
        for name in [c"hls", c"concat", c"dash"] {
            assert!(names_files(name), "{name:?}");
        }
        for name in [c"mov,mp4,m4a,3gp,3g2,mj2", c"mpegts", c""] {
            assert!(!names_files(name), "{name:?}");
        }
    }

    /// The looks at a playlist: a value out of range or unreadable says what is used instead.
    #[test]
    fn playlist_looks_not_taken_as_they_are_are_said() {
        assert_eq!(looks(None), (20, None));
        assert_eq!(looks(Some(" 50 ")), (50, None));
        for (set, used) in [("0", 2), ("5000", 1000), ("often", 20)] {
            let (n, said) = looks(Some(set));
            assert_eq!(n, used, "{set}");
            assert!(said.is_some_and(|s| s.contains(&format!("{used} used"))));
        }
    }

    /// `seconds` of silence as a WAV file, mono at 8 kHz.
    fn silence(seconds: u32) -> Vec<u8> {
        let size = seconds * 16_000;
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + size).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        // (16 bytes of format: PCM, mono, 8 kHz, 16 000 bytes a second, 2 a sample, 16 bits.)
        for v in [16u32, 1 | 1 << 16, 8_000, 16_000, 2 | 16 << 16] {
            wav.extend(v.to_le_bytes());
        }
        wav.extend(b"data");
        wav.extend(size.to_le_bytes());
        wav.resize(wav.len() + size as usize, 0);
        wav
    }

    /// Reads a playlist here that has one part and never says that it ends, on a thread of its
    /// own; its stop flag and what tells that the reading is over: the packets read up to the
    /// end, or why it failed. `None`: the part can't be made here (said as skipped).
    #[allow(clippy::type_complexity)]
    fn read_endless(
        dir: &std::path::Path,
    ) -> Option<(
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::mpsc::Receiver<Result<usize, String>>,
    )> {
        // (Not a WAV file: newer FFmpegs refuse one as a playlist's part, whatever its name.)
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .args(["anullsrc=r=48000:cl=mono", "-t", "1", "-c:a", "aac"])
            .args(["-f", "mpegts"])
            .arg(dir.join("a.ts"))
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            idn_common::testing::skip("ffmpeg", "no ffmpeg with AAC here");
            return None;
        }
        let list = dir.join("in.m3u8");
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\na.ts\n";
        std::fs::write(&list, text).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (s, path) = (stop.clone(), list.to_string_lossy().into_owned());
        std::thread::spawn(move || {
            let read = || -> io::Result<usize> {
                let mut d = Demuxer::open_until(&path, s)?;
                let mut packets = 0;
                while d.read()?.is_some() {
                    packets += 1;
                }
                Ok(packets)
            };
            let _ = tx.send(read().map_err(|e| e.to_string()));
        });
        Some((stop, rx))
    }

    /// A playlist here that waits for a part that never comes has ended after so many looks.
    #[test]
    fn a_playlist_nobody_goes_on_with_ends() {
        let dir = idn_common::testing::TempDir::new("demux-playlist-ends");
        let Some((stop, over)) = read_endless(&dir) else {
            return;
        };
        // (20 looks, half a second apart; FFmpeg's own 1000 take over 8 minutes.)
        let ended = over.recv_timeout(std::time::Duration::from_secs(60));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let read = ended.expect("it still waits");
        assert!(read.as_ref().is_ok_and(|n| *n > 0), "{read:?}");
    }

    /// Whoever reads such a playlist can be stopped while it waits.
    #[test]
    fn a_waiting_playlist_can_be_stopped() {
        use std::time::{Duration, Instant};
        let dir = idn_common::testing::TempDir::new("demux-playlist-stop");
        let Some((stop, over)) = read_endless(&dir) else {
            return;
        };
        // (Waiting for its next part.)
        let early = over.recv_timeout(Duration::from_secs(2));
        assert!(early.is_err(), "over: {early:?}");
        let at = Instant::now();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(over.recv_timeout(Duration::from_secs(30)).is_ok());
        assert!(at.elapsed() < Duration::from_secs(4), "{:?}", at.elapsed());
    }

    /// What an address sends is read up to the limit, and no further.
    #[test]
    fn an_address_sends_no_more_than_the_limit() {
        use std::io::Write as _;
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("tcp://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut c, _) = server.accept().unwrap();
            // (Cut off by the reader.)
            let _ = c.write_all(&silence(600));
        });
        let mut d = Demuxer::open(&url).unwrap();
        d.set_read_most(2 << 20);
        let mut got = 0;
        let e = loop {
            match d.read() {
                Ok(Some(p)) => got += p.data.len(),
                Ok(None) => panic!("all of it came: {got}"),
                Err(e) => break e,
            }
        };
        assert_eq!(e.to_string(), "more than 2 MB came");
        // (Opening it read some of it ahead.)
        assert!(got < 8 << 20, "{got}");
    }

    /// The program's own wait goes before the variable's, within its limits. (Set to longer
    /// than any test here waits: they share it.)
    #[test]
    fn a_programs_own_address_wait_is_used() {
        use std::time::Duration;
        let before = address_wait();
        set_address_wait(Some(Duration::from_secs(9999)));
        assert_eq!(address_wait(), Duration::from_secs(600));
        set_address_wait(Some(Duration::from_secs(45)));
        assert_eq!(address_wait(), Duration::from_secs(45));
        set_address_wait(None);
        assert_eq!(address_wait(), before);
    }

    /// `IDN_MEDIA_OPEN_WAIT_S`: a value taken as it is says nothing; one out of range or
    /// unreadable says what is used instead.
    #[test]
    fn an_open_wait_not_taken_as_it_is_is_said() {
        assert_eq!(open_wait(None), (10, None));
        assert_eq!(open_wait(Some(" ")), (10, None));
        assert_eq!(open_wait(Some(" 30 ")), (30, None));
        for (set, used) in [("0", 1), ("9999", 600), ("soon", 10), ("-5", 10)] {
            let (s, said) = open_wait(Some(set));
            assert_eq!(s, used, "{set}");
            let said = said.expect("said");
            assert!(said.contains("IDN_MEDIA_OPEN_WAIT_S"), "{said}");
            assert!(said.contains(&format!("{used} s used")), "{said}");
        }
    }

    /// A stream that can't be opened: its login is not in the message (it goes into an
    /// ingest's status and log). An option with a NUL in it is refused (before anything
    /// is allocated).
    #[test]
    fn a_failed_open_hides_the_login() {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let url = "rtsp://user:secret@127.0.0.1:9/cam?passphrase=hidden";
        let Err(e) = Demuxer::open_url_until(url, &[], stop.clone(), None) else {
            panic!("nothing listens at port 9")
        };
        let msg = e.to_string();
        assert!(!msg.contains("secret") && !msg.contains("hidden"), "{msg}");
        assert!(msg.contains("127.0.0.1:9"), "{msg}");
        assert!(Demuxer::open_url_until(url, &[("a\0b", "1")], stop, None).is_err());
    }

    /// A sender that connects, starts and goes quiet while its streams are being read: the
    /// open gives up after its probe timeout (it waited for ever, holding a listener; bug
    /// run 2026-12).
    #[test]
    fn a_sender_quiet_while_probed_times_out() {
        use std::io::Write as _;
        use std::time::{Duration, Instant};
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let url = format!("tcp://127.0.0.1:{port}?listen=1");
                let r = Demuxer::open_url_until(&url, &[], stop, Some(Duration::from_millis(500)));
                let _ = tx.send(r.err().map(|e| e.kind()));
            });
        }
        let start = Instant::now();
        let mut s = loop {
            match std::net::TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => break s,
                Err(_) if start.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("connecting: {e}"),
            }
        };
        // An FLV start (enough to be known as FLV), one tag of a kind skipped, then quiet.
        let size = 4096usize;
        let mut b = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        b.push(0x0f);
        b.extend_from_slice(&(size as u32).to_be_bytes()[1..]);
        b.extend_from_slice(&[0; 7]);
        b.resize(b.len() + size, 0);
        b.extend_from_slice(&(size as u32 + 11).to_be_bytes());
        s.write_all(&b).unwrap();
        let got = rx.recv_timeout(Duration::from_secs(5));
        // (Let go either way: a hanging open doesn't outlive the test.)
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(got, Ok(Some(io::ErrorKind::TimedOut)));
        drop(s);
    }

    /// A server that takes the connection and never answers: the open is given up after its
    /// wait, or at once when stopped (it was waited for without end).
    #[test]
    fn a_silent_server_is_given_up() {
        use std::sync::atomic::Ordering;
        use std::time::{Duration, Instant};
        // (Connections wait in its queue, taken by the system: none is ever answered.)
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://cam:secret@{}/a.mp4?key=hidden",
            server.local_addr().unwrap()
        );
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t = Instant::now();
        let Err(e) = Demuxer::open_within(&url, Duration::from_secs(1), stop.clone()) else {
            panic!("nothing answers there")
        };
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        let msg = e.to_string();
        assert!(msg.contains("no answer in 1 s"), "{msg}");
        assert!(!msg.contains("secret") && !msg.contains("hidden"), "{msg}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        let t = Instant::now();
        let stopping = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stopping.store(true, Ordering::Relaxed);
        });
        assert!(Demuxer::open_within(&url, Duration::from_secs(60), stop).is_err());
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }

    /// A caller's stream comes once only; a file, and an address asked for it, again.
    #[test]
    fn a_callers_stream_is_read_once() {
        for once in [
            "tcp://0.0.0.0:9000?listen=1",
            "tcp://0.0.0.0:9000?timeout=5&listen",
            "srt://:9000?mode=listener&latency=20000",
        ] {
            assert!(read_once(once), "{once}");
        }
        for again in [
            "/media/a.mp4",
            "/media/what?listen=1.mp4",
            "http://10.0.0.5/a.mp4",
            "tcp://10.0.0.5:9000",
            "srt://10.0.0.5:9000?mode=caller",
        ] {
            assert!(!read_once(again), "{again}");
        }
    }

    /// A listening address waits for its caller as long as it takes, until it is stopped.
    #[test]
    fn a_wait_for_a_caller_can_be_stopped() {
        use std::time::Duration;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("tcp://127.0.0.1:{port}?listen=1");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let flag = stop.clone();
        std::thread::spawn(move || {
            let r = Demuxer::open_within(&url, Duration::from_millis(100), flag);
            let _ = tx.send(r.is_err());
        });
        // (Longer than the wait of an address that is called.)
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(rx.recv_timeout(Duration::from_secs(5)).expect("stopped"));
    }
}
