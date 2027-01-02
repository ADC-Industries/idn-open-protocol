//! A source as a webcam (spec/extensions/idn-display.md §D.5): Zoom, Teams, a browser take
//! it like any camera. On Linux through v4l2loopback (the kernel module OBS's virtual camera
//! uses too): this writes pictures to its device as YUYV, at one size the whole time
//! (apps don't follow a camera that changes size), each picture fitted with its aspect
//! kept, black around; while nothing arrives, black. A pipe or file given as the device
//! gets the same pictures as raw YUYV, for another program.

use crate::receive;
#[cfg(any(test, target_os = "linux", windows))]
use idn_open_protocol::color::{self, ColorConfig};
#[cfg(any(test, target_os = "linux", windows))]
use idn_open_protocol::shq::{Picture, Plane};

/// Black in limited-range Y'CbCr.
#[cfg(any(test, target_os = "linux"))]
const BLACK: (u8, u8) = (16, 128);

/// A picture's planes in the camera's colours: BT.709 SDR, limited range, as the camera
/// tells the apps its pictures are. One in others (`rgb`: BT.601, full range, HDR) is
/// converted; one already in them, or with no picture in it, is left as it is.
#[cfg(any(test, target_os = "linux", windows))]
fn camera_planes(p: Picture, rgb: &ColorConfig) -> Vec<Plane> {
    if color::is_bt709(rgb) || p.planes.len() < 3 || p.width == 0 || p.height == 0 {
        return p.planes;
    }
    color::to_bt709(&p.planes, p.width, p.height, p.fourcc, rgb)
}

/// Packs Y'CbCr planes (any chroma subsampling: 4:2:2, 4:2:0, 4:4:4) as YUYV of
/// `w × h` (`w` even): the picture fitted with its aspect kept, centred, black around.
/// Nearest samples: a webcam's picture, not a scaler's. Into `out`, a buffer kept from
/// picture to picture: nothing of what it held stays.
#[cfg(any(test, target_os = "linux"))]
pub fn pack_yuyv(planes: &[Plane], w: usize, h: usize, out: &mut Vec<u8>) {
    out.clear();
    out.reserve(w * h * 2);
    for _ in 0..w * h / 2 {
        out.extend_from_slice(&[BLACK.0, BLACK.1, BLACK.0, BLACK.1]);
    }
    let [y, cb, cr] = match planes {
        [y, cb, cr, ..] if y.width > 0 && y.height > 0 && cb.width > 0 && cb.height > 0 => {
            [y, cb, cr]
        }
        _ => return,
    };
    // Where it goes: as large as fits.
    let lb = idn_open_protocol::scale::Letterbox::fit(y.width, y.height, w, h, 2);
    for row in 0..lb.h {
        let sy = lb.src_y(row);
        let cy = sy * cb.height / y.height;
        let line = &mut out[((lb.y + row) * w + lb.x) * 2..];
        for col in 0..lb.w {
            let sx = lb.src_x(col);
            line[col * 2] = y.data[sy * y.width + sx];
            // Chroma once a pair, from the pair's first pixel.
            if col % 2 == 0 {
                let cx = sx * cb.width / y.width;
                line[col * 2 + 1] = cb.data[cy * cb.width + cx];
                if col * 2 + 3 < line.len() {
                    line[col * 2 + 3] = cr.data[cy * cr.width + cx];
                }
            }
        }
    }
}

/// What the webcam is: its device (Linux, `/dev/videoN`; `None`: the first v4l2loopback
/// one), size and pictures a second (on Windows the camera's own: 1920×1080 at 30).
// (All but its name read on Linux only: Windows takes the camera's own.)
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Camera {
    pub device: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The camera's name for this run (Windows; `None`: the build's).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub name: Option<String>,
}

/// `--camera-name`'s value, or why it can't be the camera's name.
#[cfg(windows)]
pub fn camera_name(name: String) -> Result<String, String> {
    idn_vcam::settings::check_name(&name).map(|()| name)
}

/// The same where the camera's name isn't this program's to give.
#[cfg(not(windows))]
pub fn camera_name(_name: String) -> Result<String, String> {
    Err("it is for Windows 11 (on Linux the camera's name is given as v4l2loopback is loaded: card_label=\"NAME\")".into())
}

/// Shows the source as the webcam until the process is stopped.
#[cfg(windows)]
pub fn run(cfg: receive::Config, cam: Camera) -> Result<(), String> {
    mf::run(cfg, cam)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn run(_cfg: receive::Config, _cam: Camera) -> Result<(), String> {
    Err("the virtual camera is built for Linux and Windows 11 so far".into())
}

/// Shows the source as the webcam until the process is stopped.
#[cfg(target_os = "linux")]
pub fn run(cfg: receive::Config, cam: Camera) -> Result<(), String> {
    use idn_open_protocol::input::{Input, InputConfig, InputEvent, Reopen};
    use std::time::{Duration, Instant};
    /// Let go this long after the last app closed the camera (one looking at the
    /// machine's cameras opens and closes each).
    const LET_GO: Duration = Duration::from_secs(5);
    let (w, h) = ((cam.width.max(2) & !1) as usize, cam.height.max(2) as usize);
    let mut dev = v4l2::Loopback::open(cam.device.as_deref(), w as u32, h as u32)?;
    {
        idn_common::err_line!(
            "idn-display: virtual camera {} ({}) at {w}x{h}",
            dev.path,
            dev.card
        );
        let make = || InputConfig {
            receiver_name: cfg.receiver_name.clone(),
            secure: cfg.secure.clone(),
            discovery_server: cfg.discovery_server.clone(),
            mdns_fallback: cfg.mdns_fallback.clone(),
            skip_late: true,
            audio_channels: Some(Vec::new()),
            // The source's requests are shown on the machine's screens (below).
            identify: true,
            ..InputConfig::new(&cfg.source)
        };
        // The source is received and decoded only while an app reads the camera, where
        // the device tells of its readers ([`v4l2::Loopback::is_read`]); black is written
        // all the time, so the apps find a camera.
        let mut input: Option<Input> = None;
        let mut read_at: Option<Instant> = None;
        // A source that can't be opened is tried again, as a screen's.
        let mut again = Reopen::default();
        let mut black = Vec::new();
        pack_yuyv(&[], w, h, &mut black);
        let mut frame = black.clone();
        let mut newest = None;
        let mut last_picture: Option<Instant> = None;
        let period = Duration::from_secs_f64(1.0 / cam.fps.clamp(1, 60) as f64);
        let mut next = Instant::now();
        loop {
            if dev.is_read() {
                read_at = Some(Instant::now());
            }
            if read_at.is_none_or(|t| t.elapsed() > LET_GO) {
                if input.take().is_some() {
                    idn_common::err_line!(
                        "idn-display: no app reads the virtual camera: the source let go"
                    );
                    (newest, last_picture) = (None, None);
                }
            } else if input.is_none() && again.due() {
                match Input::open(make()) {
                    Ok(i) => {
                        if again.opened() {
                            idn_common::err_line!("idn-display: {}: opened", cfg.source);
                        }
                        input = Some(i);
                    }
                    Err(e) => {
                        if again.failed(&e) {
                            idn_common::err_line!("idn-display: {}: {e}; trying again", cfg.source);
                        }
                    }
                }
            }
            // Pictures as they come; the camera at its own steady rate.
            let wait = next.saturating_duration_since(Instant::now());
            if let Some(i) = input.as_ref().and_then(Input::take_identify) {
                receive::identify(&cfg.source, i);
            }
            // The newest kept; converted and packed only when it is written (a 60 fps source for a
            // 30 fps camera packed every picture before).
            let event = match &input {
                Some(i) => i.recv(wait),
                None => {
                    std::thread::sleep(wait);
                    None
                }
            };
            if let Some(InputEvent::Video(v)) = event {
                newest = Some((v.picture, v.rgb));
                last_picture = Some(Instant::now());
            }
            if Instant::now() < next {
                continue;
            }
            next += period;
            if next < Instant::now() {
                next = Instant::now() + period;
            }
            if let Some((p, rgb)) = newest.take() {
                let planes = camera_planes(p, &rgb);
                pack_yuyv(&planes, w, h, &mut frame);
                planes.into_iter().for_each(Plane::recycle);
            }
            // Gone for a second: black, not the last picture frozen.
            let shown = if last_picture.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                &black
            } else {
                &frame
            };
            dev.write(shown)?;
        }
    }
}

/// Windows 11: IDN Camera, a Media Foundation virtual camera whose media source (idn-vcam's
/// DLL, run by Windows' Frame Server) shows what this writes to its shared memory.
#[cfg(windows)]
mod mf {
    use super::{Camera, camera_planes, receive};
    use idn_open_protocol::input::{Input, InputConfig, InputEvent, Reopen};
    use idn_vcam::shm;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    use windows::Win32::System::Memory::*;
    use windows::Win32::System::SystemInformation::GetTickCount64;
    use windows::core::HSTRING;

    /// The shared memory, once the media source has made it (an app opened the camera).
    struct Shared {
        map: HANDLE,
        view: *mut u8,
        /// The view's real size: a picture is never copied past it, whatever the header
        /// (writable by any interactive user) says.
        len: usize,
        width: u32,
        height: u32,
    }

    impl Shared {
        fn open() -> Option<Shared> {
            // This session's (the media source makes one for the session at the screen).
            let mut session = 0u32;
            // SAFETY: plain Win32 calls with a valid out-pointer.
            unsafe {
                windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
                    windows::Win32::System::Threading::GetCurrentProcessId(),
                    &mut session,
                )
                .ok()?;
            }
            let name = HSTRING::from(shm::name(session));
            // SAFETY: Win32 calls; the view is checked before use.
            unsafe {
                let map =
                    OpenFileMappingW((FILE_MAP_READ | FILE_MAP_WRITE).0, false, &name).ok()?;
                let view = MapViewOfFile(map, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0);
                if view.Value.is_null() {
                    let _ = CloseHandle(map);
                    return None;
                }
                let p = view.Value as *mut u8;
                let head = std::slice::from_raw_parts(p, shm::HEADER);
                let u =
                    |o: usize| u32::from_le_bytes(head[o..o + 4].try_into().unwrap_or_default());
                if head[0..4] != shm::MAGIC {
                    let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view.Value });
                    let _ = CloseHandle(map);
                    return None;
                }
                let mut info = MEMORY_BASIC_INFORMATION::default();
                let len = if VirtualQuery(
                    Some(p as *const _),
                    &mut info,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                ) == 0
                {
                    0
                } else {
                    info.RegionSize
                };
                if len < shm::HEADER {
                    let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view.Value });
                    let _ = CloseHandle(map);
                    return None;
                }
                // The size the media source offers, never the header's (writable by any
                // interactive user: 65535² was allocated every picture and aborted the
                // process). Another size: not ours to fill.
                if (u(shm::OFF_WIDTH), u(shm::OFF_HEIGHT)) != (shm::WIDTH, shm::HEIGHT) {
                    let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view.Value });
                    let _ = CloseHandle(map);
                    return None;
                }
                Some(Shared {
                    map,
                    view: p,
                    len,
                    width: shm::WIDTH,
                    height: shm::HEIGHT,
                })
            }
        }

        /// One NV12 picture of the camera's size.
        fn write(&self, nv12: &[u8]) {
            let n = nv12.len().min(shm::nv12_len(self.width, self.height));
            // SAFETY: the view is `len` bytes, the header at least (checked in `open`), and
            // starts on a page; this program is the one writer. A plain Win32 call.
            unsafe { shm::write(self.view, self.len, &nv12[..n], || GetTickCount64()) }
        }
    }

    impl Drop for Shared {
        fn drop(&mut self) {
            // SAFETY: ours.
            unsafe {
                let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view as *mut _,
                });
                let _ = CloseHandle(self.map);
            }
        }
    }

    pub fn run(cfg: receive::Config, cam: Camera) -> Result<(), String> {
        let name = cam.name.as_deref().unwrap_or(idn_vcam::CAMERA_NAME);
        let class = idn_vcam::CLSID_TEXT;
        // SAFETY: COM and Media Foundation start for this process.
        let camera = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("Media Foundation: {e}"))?;
            let c = MFCreateVirtualCamera(
                MFVirtualCameraType_SoftwareCameraSource,
                MFVirtualCameraLifetime_Session,
                MFVirtualCameraAccess_CurrentUser,
                &HSTRING::from(name),
                &HSTRING::from(class),
                None,
            )
            .map_err(|e| format!("{name}: {e} (it needs Windows 11 and the installer's camera part, idn_camera.dll, registered as {class})"))?;
            c.Start(None).map_err(|e| format!("{name}: {e}"))?;
            c
        };
        idn_common::err_line!(
            "idn-display: {name} is on ({}x{} at {}): choose it in the app",
            shm::WIDTH,
            shm::HEIGHT,
            shm::FPS
        );
        // The source is received and decoded only while an app has the camera open: the
        // shared memory is there then (the media source makes it and holds it). Looked for
        // every 500 ms while it isn't; while it is, let go and opened again every 5 s
        // (this program's handle alone keeps it, so an app that closed the camera shows as
        // it being gone), and the source let go with it.
        let open_input = || {
            Input::open(InputConfig {
                receiver_name: cfg.receiver_name.clone(),
                secure: cfg.secure.clone(),
                discovery_server: cfg.discovery_server.clone(),
                mdns_fallback: cfg.mdns_fallback.clone(),
                skip_late: true,
                audio_channels: Some(Vec::new()),
                // The source's requests are shown on the machine's screens (below).
                identify: true,
                ..InputConfig::new(&cfg.source)
            })
        };
        let mut input: Option<Input> = None;
        let mut shared: Option<Shared> = None;
        let mut looked: Option<Instant> = None;
        // The picture as the camera takes it, its buffer kept.
        let mut nv12 = Vec::new();
        // A source that can't be opened is tried again, as a screen's.
        let mut again = Reopen::default();
        loop {
            let every = if shared.is_some() {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(500)
            };
            if looked.is_none_or(|t| t.elapsed() >= every) {
                looked = Some(Instant::now());
                // (Ours let go first: else ours alone would keep it there.)
                drop(shared.take());
                shared = Shared::open();
            }
            if shared.is_none() {
                if input.take().is_some() {
                    idn_common::err_line!(
                        "idn-display: {name} closed by the app: the source let go"
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            if input.is_none() {
                let opened = if again.due() {
                    match open_input() {
                        Ok(i) => {
                            if again.opened() {
                                idn_common::err_line!(
                                    "idn-display: {name}: {}: opened",
                                    cfg.source
                                );
                            }
                            input = Some(i);
                            true
                        }
                        Err(e) => {
                            if again.failed(&e) {
                                idn_common::err_line!(
                                    "idn-display: {name}: {}: {e}; trying again",
                                    cfg.source
                                );
                            }
                            false
                        }
                    }
                } else {
                    false
                };
                // Not the camera's end: the shared memory let go too until it opens.
                if !opened {
                    drop(shared.take());
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
            let Some(s) = &shared else {
                continue;
            };
            if let Some(i) = &input
                && let Some(asked) = i.take_identify()
            {
                receive::identify(&cfg.source, asked);
            }
            if let Some(i) = &input
                && let Some(InputEvent::Video(v)) = i.recv(Duration::from_millis(100))
            {
                let planes = camera_planes(v.picture, &v.rgb);
                shm::pack_nv12(&planes, s.width, s.height, &mut nv12);
                planes.into_iter().for_each(super::Plane::recycle);
                s.write(&nv12);
            }
            // Kept for the program's life: the camera goes with it.
            let _ = &camera;
        }
    }
}

/// v4l2loopback's device: a video output a program writes pictures to.
#[cfg(target_os = "linux")]
mod v4l2 {
    use std::io::Write;
    use std::os::fd::AsRawFd;

    // struct v4l2_capability: 104 bytes.
    #[repr(C)]
    struct Capability {
        driver: [u8; 16],
        card: [u8; 32],
        bus_info: [u8; 32],
        version: u32,
        capabilities: u32,
        device_caps: u32,
        reserved: [u32; 3],
    }

    // struct v4l2_pix_format, inside struct v4l2_format (its union is 200 bytes, 8-aligned).
    #[repr(C)]
    #[derive(Default)]
    struct PixFormat {
        width: u32,
        height: u32,
        pixelformat: u32,
        field: u32,
        bytesperline: u32,
        sizeimage: u32,
        colorspace: u32,
        private: u32,
        flags: u32,
        ycbcr_enc: u32,
        quantization: u32,
        xfer_func: u32,
    }

    #[repr(C)]
    struct Format {
        kind: u32,
        _pad: u32,
        pix: PixFormat,
        _rest: [u8; 200 - std::mem::size_of::<PixFormat>()],
    }

    const VIDIOC_QUERYCAP: libc::c_ulong = 0x8068_5600;
    const VIDIOC_S_FMT: libc::c_ulong = 0xC0D0_5605;
    const BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
    const CAP_VIDEO_OUTPUT: u32 = 0x2;
    const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
    const YUYV: u32 = u32::from_le_bytes(*b"YUYV");
    const FIELD_NONE: u32 = 1;
    const COLORSPACE_REC709: u32 = 3;
    const YCBCR_ENC_709: u32 = 2;
    const QUANTIZATION_LIM_RANGE: u32 = 2;
    const XFER_FUNC_709: u32 = 1;

    // struct v4l2_event_subscription: 32 bytes.
    #[repr(C)]
    struct Subscription {
        kind: u32,
        id: u32,
        flags: u32,
        reserved: [u32; 5],
    }

    // struct v4l2_event: its union is 64 bytes, 8-aligned.
    #[repr(C)]
    struct Event {
        kind: u32,
        data: [u64; 8],
        pending: u32,
        sequence: u32,
        timestamp: libc::timespec,
        id: u32,
        reserved: [u32; 8],
    }

    const VIDIOC_SUBSCRIBE_EVENT: libc::c_ulong = 0x4020_565A;
    /// `_IOR('V', 89, struct v4l2_event)`.
    const VIDIOC_DQEVENT: libc::c_ulong =
        0x8000_5659 | ((std::mem::size_of::<Event>() as libc::c_ulong) << 16);
    /// v4l2loopback's own event (0.13 and newer): its data starts with a u32, how many
    /// read the camera (0 none).
    const EVENT_CLIENT_USAGE: u32 = 0x10E0_0001;
    const EVENT_SEND_INITIAL: u32 = 1;

    const _: () = assert!(std::mem::size_of::<Subscription>() == 32);
    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<Event>() == 136);
    const _: () = assert!(std::mem::size_of::<Capability>() == 104);
    const _: () = assert!(std::mem::size_of::<Format>() == 208);

    fn text(b: &[u8]) -> String {
        String::from_utf8_lossy(b.split(|&c| c == 0).next().unwrap_or(&[])).into_owned()
    }

    pub struct Loopback {
        file: std::fs::File,
        pub path: String,
        pub card: String,
        size: usize,
        /// Whether an app reads the camera, as the device last said; `None`: it doesn't
        /// say (an older v4l2loopback, a pipe, a file).
        read: Option<bool>,
    }

    /// Asks the device to tell when an app begins and stops reading it, beginning with how
    /// it is now. Whether it does.
    fn tells_of_readers(f: &std::fs::File) -> bool {
        let sub = Subscription {
            kind: EVENT_CLIENT_USAGE,
            id: 0,
            flags: EVENT_SEND_INITIAL,
            reserved: [0; 5],
        };
        // SAFETY: VIDIOC_SUBSCRIBE_EVENT reads a v4l2_event_subscription of the size
        // asserted.
        unsafe { libc::ioctl(f.as_raw_fd(), VIDIOC_SUBSCRIBE_EVENT as _, &sub) == 0 }
    }

    /// Whether an event says an app reads the camera; `None`: another event.
    fn read_in(e: &Event) -> Option<bool> {
        let first = e.data[0].to_ne_bytes();
        let count = u32::from_ne_bytes([first[0], first[1], first[2], first[3]]);
        (e.kind == EVENT_CLIENT_USAGE).then_some(count > 0)
    }

    #[test]
    fn an_event_says_whether_the_camera_is_read() {
        // SAFETY: Event is integers; all zeros is valid.
        let mut e: Event = unsafe { std::mem::zeroed() };
        assert_eq!(read_in(&e), None);
        e.kind = EVENT_CLIENT_USAGE;
        assert_eq!(read_in(&e), Some(false));
        let mut data = [0u8; 8];
        data[..4].copy_from_slice(&2u32.to_ne_bytes());
        e.data[0] = u64::from_ne_bytes(data);
        assert_eq!(read_in(&e), Some(true));
    }

    /// The device's driver, card and whether it takes pictures (a video output).
    fn query(f: &std::fs::File) -> Option<(String, String, bool)> {
        let mut cap: Capability = unsafe { std::mem::zeroed() };
        // SAFETY: VIDIOC_QUERYCAP fills a v4l2_capability of the size asserted above.
        let r = unsafe { libc::ioctl(f.as_raw_fd(), VIDIOC_QUERYCAP as _, &mut cap) };
        if r < 0 {
            return None;
        }
        let caps = if cap.capabilities & CAP_DEVICE_CAPS != 0 {
            cap.device_caps
        } else {
            cap.capabilities
        };
        Some((
            text(&cap.driver),
            text(&cap.card),
            caps & CAP_VIDEO_OUTPUT != 0,
        ))
    }

    impl Loopback {
        /// `path`, or the first v4l2loopback device; set to YUYV `w × h`. A pipe or a
        /// file as `path` takes the pictures as they are (raw YUYV, for another program).
        pub fn open(path: Option<&str>, w: u32, h: u32) -> Result<Loopback, String> {
            use std::os::unix::fs::FileTypeExt;
            if let Some(p) = path
                && std::fs::metadata(p).is_ok_and(|m| m.file_type().is_fifo() || m.is_file())
            {
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(p)
                    .map_err(|e| format!("{p}: {e}"))?;
                return Ok(Loopback {
                    file,
                    path: p.to_owned(),
                    card: "raw YUYV".into(),
                    size: (w * h * 2) as usize,
                    read: None,
                });
            }
            let candidates: Vec<String> = match path {
                Some(p) => vec![p.to_owned()],
                None => {
                    let mut v: Vec<String> = std::fs::read_dir("/dev")
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter_map(|e| {
                            e.file_name()
                                .to_str()
                                .filter(|n| n.starts_with("video"))
                                .map(|n| format!("/dev/{n}"))
                        })
                        .collect();
                    v.sort_by_key(|p| {
                        p.trim_start_matches("/dev/video")
                            .parse::<u32>()
                            .unwrap_or(u32::MAX)
                    });
                    v
                }
            };
            let mut seen = Vec::new();
            for p in &candidates {
                let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(p) else {
                    continue;
                };
                let Some((driver, card, output)) = query(&file) else {
                    continue;
                };
                seen.push(format!("{p} ({driver})"));
                if path.is_none() && !driver.contains("loopback") {
                    continue;
                }
                if !output && path.is_some() && !driver.contains("loopback") {
                    return Err(format!("{p} ({driver}) doesn't take pictures"));
                }
                // SAFETY: Format is integers and byte arrays; all zeros is valid.
                let mut fmt: Format = unsafe { std::mem::zeroed() };
                fmt.kind = BUF_TYPE_VIDEO_OUTPUT;
                fmt.pix = PixFormat {
                    width: w,
                    height: h,
                    pixelformat: YUYV,
                    field: FIELD_NONE,
                    bytesperline: w * 2,
                    sizeimage: w * h * 2,
                    colorspace: COLORSPACE_REC709,
                    ycbcr_enc: YCBCR_ENC_709,
                    quantization: QUANTIZATION_LIM_RANGE,
                    xfer_func: XFER_FUNC_709,
                    ..Default::default()
                };
                // SAFETY: VIDIOC_S_FMT reads and fills a v4l2_format of the size asserted.
                if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_S_FMT as _, &mut fmt) } < 0 {
                    return Err(format!(
                        "{p}: the format YUYV {w}x{h}: {} (another program writing to it?)",
                        std::io::Error::last_os_error()
                    ));
                }
                if (fmt.pix.width, fmt.pix.height, fmt.pix.pixelformat) != (w, h, YUYV) {
                    return Err(format!(
                        "{p} took {}x{} instead of YUYV {w}x{h}",
                        fmt.pix.width, fmt.pix.height
                    ));
                }
                let read = tells_of_readers(&file).then_some(false);
                return Ok(Loopback {
                    file,
                    path: p.clone(),
                    card,
                    size: (w * h * 2) as usize,
                    read,
                });
            }
            Err(format!(
                "no v4l2loopback device{}: install it (Debian/Ubuntu: sudo apt install v4l2loopback-dkms) and load it with sudo modprobe v4l2loopback exclusive_caps=1 card_label=\"IDN Camera\"",
                if seen.is_empty() {
                    String::new()
                } else {
                    format!(" among {}", seen.join(", "))
                }
            ))
        }

        /// Whether an app reads the camera now; `true` where the device doesn't say.
        pub fn is_read(&mut self) -> bool {
            while self.read.is_some() {
                let mut p = libc::pollfd {
                    fd: self.file.as_raw_fd(),
                    events: libc::POLLPRI,
                    revents: 0,
                };
                // (Asked first: taking an event waits for one.)
                // SAFETY: one pollfd of ours; no wait.
                if unsafe { libc::poll(&mut p, 1, 0) } <= 0 || p.revents & libc::POLLPRI == 0 {
                    break;
                }
                // SAFETY: Event is integers; all zeros is valid.
                let mut e: Event = unsafe { std::mem::zeroed() };
                // SAFETY: VIDIOC_DQEVENT fills a v4l2_event, whose size is in its number.
                if unsafe { libc::ioctl(self.file.as_raw_fd(), VIDIOC_DQEVENT as _, &mut e) } < 0 {
                    // Not to be known after all: received all the time, as without it.
                    self.read = None;
                } else if let Some(read) = read_in(&e) {
                    self.read = Some(read);
                }
            }
            self.read.unwrap_or(true)
        }

        /// One picture (YUYV, the size set).
        pub fn write(&mut self, yuyv: &[u8]) -> Result<(), String> {
            debug_assert_eq!(yuyv.len(), self.size);
            self.file
                .write_all(yuyv)
                .map_err(|e| format!("{}: {e}", self.path))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plane(w: usize, h: usize, f: impl Fn(usize, usize) -> u8) -> Plane {
        Plane {
            width: w,
            height: h,
            data: (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .map(|(x, y)| f(x, y))
                .collect(),
        }
    }

    fn packed(planes: &[Plane], w: usize, h: usize) -> Vec<u8> {
        let mut out = Vec::new();
        pack_yuyv(planes, w, h, &mut out);
        out
    }

    #[test]
    fn a_buffer_used_again_holds_nothing_of_the_last_picture() {
        let picture = |w: usize, h: usize| {
            let c = plane(w / 2, h, |x, y| (x * 3 + y) as u8);
            [plane(w, h, |x, y| (x + y * 5) as u8), c.clone(), c]
        };
        let mut out = Vec::new();
        // Filling the camera, then letterboxed, smaller, none.
        pack_yuyv(&picture(16, 16), 16, 16, &mut out);
        for (p, w, h) in [
            (&picture(16, 4)[..], 16, 16),
            (&picture(4, 16)[..], 16, 16),
            (&picture(8, 4)[..], 8, 8),
            (&[][..], 16, 16),
        ] {
            pack_yuyv(p, w, h, &mut out);
            assert_eq!(out, packed(p, w, h));
        }
    }

    #[test]
    fn nothing_is_black() {
        let b = packed(&[], 8, 2);
        assert_eq!(b.len(), 32);
        assert!(b.chunks(4).all(|q| q == [16, 128, 16, 128]));
    }

    /// The camera says its pictures are BT.709 SDR, limited range: one in other colours is
    /// converted (BT.601 red is BT.709's red, full-range white is 235, HDR's white is
    /// white), one already in them isn't touched.
    #[test]
    fn a_picture_in_other_colours_is_converted_for_the_camera() {
        use idn_open_protocol::color::{Matrix, Primaries, Transfer};
        use idn_open_protocol::shq::Fourcc;
        // One colour, 16×8, as the camera's first pixel pair (Y, Cb, Cr).
        let seen = |fourcc: Fourcc, ycbcr: [u8; 3], rgb: &ColorConfig| {
            let planes = fourcc
                .plane_sizes(16, 8)
                .into_iter()
                .zip(ycbcr)
                .map(|((w, h), v)| plane(w, h, |_, _| v))
                .collect();
            let p = Picture {
                fourcc,
                width: 16,
                height: 8,
                format: idn_open_protocol::shq::Format::New,
                quality: 90,
                short_dc: false,
                high_precision: false,
                planes,
                precise: None,
                coefficients: None,
            };
            let out = packed(&camera_planes(p, rgb), 16, 8);
            [out[0], out[1], out[3]]
        };
        let near = |got: [u8; 3], want: [u8; 3]| {
            assert!(
                got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 2),
                "{got:?} for {want:?}"
            );
        };
        let bt709 = ColorConfig::default();
        assert_eq!(seen(Fourcc::Shq2, [81, 90, 240], &bt709), [81, 90, 240]);
        let bt601 = ColorConfig {
            matrix: Matrix::Bt601,
            ..Default::default()
        };
        for fourcc in [Fourcc::Shq2, Fourcc::Shq0] {
            near(seen(fourcc, [81, 90, 240], &bt601), [63, 102, 240]);
        }
        let full = ColorConfig {
            limited: false,
            ..Default::default()
        };
        near(seen(Fourcc::Shq2, [255, 128, 128], &full), [235, 128, 128]);
        // HDR's reference white: 58 % of PQ's range, 75 % of HLG's.
        for (transfer, y) in [(Transfer::Pq, 143), (Transfer::Hlg, 180)] {
            let hdr = ColorConfig {
                matrix: Matrix::Bt2020,
                primaries: Primaries::Bt2020,
                transfer,
                ..Default::default()
            };
            let got = seen(Fourcc::Shq2, [y, 128, 128], &hdr);
            assert!(got[0] >= 228, "{transfer:?}: {got:?}");
        }
    }

    #[test]
    fn a_422_picture_packs_as_it_is() {
        // 4×2, Y counts up, Cb/Cr per pair.
        let y = plane(4, 2, |x, y| (10 * y + x) as u8 + 50);
        let cb = plane(2, 2, |x, y| 100 + (x + 2 * y) as u8);
        let cr = plane(2, 2, |x, y| 200 + (x + 2 * y) as u8);
        let out = packed(&[y, cb, cr], 4, 2);
        assert_eq!(
            out,
            vec![
                50, 100, 51, 200, 52, 101, 53, 201, 60, 102, 61, 202, 62, 103, 63, 203
            ]
        );
    }

    #[test]
    fn a_420_picture_and_letterboxing() {
        // 4:2:0 at 4×2 onto 8×4: the same shape doubled; onto 8×8: bars above and below.
        let y = plane(4, 2, |x, _| 60 + x as u8);
        let cb = plane(2, 1, |_, _| 90);
        let cr = plane(2, 1, |_, _| 150);
        let wide = packed(&[y.clone(), cb.clone(), cr.clone()], 8, 4);
        assert_eq!(&wide[..8], &[60, 90, 60, 150, 61, 90, 61, 150]);
        let tall = packed(&[y, cb, cr], 8, 8);
        // 4:2 into 8:8 → 8×4 in the middle: rows 0–1 black, rows 2–5 picture, 6–7 black.
        assert!(tall[..8 * 2 * 2].chunks(4).all(|q| q == [16, 128, 16, 128]));
        assert_eq!(tall[2 * 16], 60);
        assert!(tall[6 * 16..].chunks(4).all(|q| q == [16, 128, 16, 128]));
    }
}
