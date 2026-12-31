//! The C ABI of the phone mixing library (`include/idn_iem.h`, idn-iem.md §I.8.6): for
//! Kotlin (through JNI) and Swift. An opaque handle; structured data as JSON (UTF-8,
//! NUL-terminated, freed with `idn_iem_string_free`); results as `IDN_IEM_*` codes (0 OK,
//! negative an error). No call unwinds into C: a panic is `IDN_IEM_PANIC`.
//!
//! Threads: every function may be called from any thread; `idn_iem_render` is for the
//! audio thread (it decodes there, and waits for no network).
//!
//! Talkback through IDN Voice (feature `talkback`, idn-iem.md §I.8.5) has its own handle:
//! `idn_iem_talkback_connect` … `idn_iem_talkback_free`.

use crate::receiver::{Config, Error, Event, Receiver, Transport, Trust};
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

pub const IDN_IEM_OK: i32 = 0;
pub const IDN_IEM_BAD_ARGUMENT: i32 = -1;
pub const IDN_IEM_IO: i32 = -2;
pub const IDN_IEM_TLS: i32 = -3;
pub const IDN_IEM_HTTP: i32 = -4;
pub const IDN_IEM_TOKEN_NEEDED: i32 = -5;
pub const IDN_IEM_TOKEN_REFUSED: i32 = -6;
pub const IDN_IEM_FULL: i32 = -7;
pub const IDN_IEM_BUSY: i32 = -8;
pub const IDN_IEM_NOT_ALLOWED: i32 = -9;
pub const IDN_IEM_BAD: i32 = -10;
pub const IDN_IEM_NO_FLOW: i32 = -11;
pub const IDN_IEM_NO_MULTICAST: i32 = -12;
pub const IDN_IEM_NO_MIX: i32 = -13;
pub const IDN_IEM_UNKNOWN_CHANNEL: i32 = -14;
pub const IDN_IEM_TIMEOUT: i32 = -15;
pub const IDN_IEM_DESK: i32 = -16;
pub const IDN_IEM_CONFIG: i32 = -17;
pub const IDN_IEM_CLOSED: i32 = -18;
pub const IDN_IEM_PANIC: i32 = -19;
pub const IDN_IEM_UNSUPPORTED: i32 = -20;

/// An error's code.
pub fn code(e: &Error) -> i32 {
    match e {
        Error::Config(_) => IDN_IEM_CONFIG,
        Error::Io(_) => IDN_IEM_IO,
        Error::Tls(_) => IDN_IEM_TLS,
        Error::Http(..) => IDN_IEM_HTTP,
        Error::TokenNeeded(_) => IDN_IEM_TOKEN_NEEDED,
        Error::TokenRefused(_) => IDN_IEM_TOKEN_REFUSED,
        Error::Full(_) => IDN_IEM_FULL,
        Error::Busy(_) => IDN_IEM_BUSY,
        Error::NotAllowed(_) => IDN_IEM_NOT_ALLOWED,
        Error::Bad(_) => IDN_IEM_BAD,
        Error::NoFlow => IDN_IEM_NO_FLOW,
        Error::NoMulticast => IDN_IEM_NO_MULTICAST,
        Error::NoMix(_) => IDN_IEM_NO_MIX,
        Error::UnknownChannel(_) => IDN_IEM_UNKNOWN_CHANNEL,
        Error::Timeout => IDN_IEM_TIMEOUT,
        Error::Desk(_) => IDN_IEM_DESK,
        Error::Output(_) | Error::Microphone(_) => IDN_IEM_IO,
        Error::Closed => IDN_IEM_CLOSED,
    }
}

/// The handle C holds.
pub struct IdnIemReceiver {
    rx: Receiver,
    #[cfg(feature = "play")]
    player: std::sync::Mutex<Option<crate::play::Player>>,
}

/// Runs `f`, a panic as `IDN_IEM_PANIC`.
fn guard(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(IDN_IEM_PANIC)
}

fn result(r: Result<(), Error>) -> i32 {
    match r {
        Ok(()) => IDN_IEM_OK,
        Err(e) => code(&e),
    }
}

/// A C string for the caller (freed with `idn_iem_string_free`).
fn give(s: String) -> *mut c_char {
    CString::new(s.replace('\0', " "))
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

/// `h` as a reference (null: none).
///
/// # Safety
/// `h` is null or from `idn_iem_connect`, not yet freed.
unsafe fn handle<'a>(h: *const IdnIemReceiver) -> Option<&'a IdnIemReceiver> {
    // SAFETY: as the caller promises.
    unsafe { h.as_ref() }
}

/// # Safety
/// `s` is null or a NUL-terminated string.
unsafe fn text<'a>(s: *const c_char) -> Option<&'a str> {
    if s.is_null() {
        return None;
    }
    // SAFETY: as the caller promises.
    unsafe { CStr::from_ptr(s) }.to_str().ok()
}

/// Connects (blocking up to the configuration's `connect_timeout_ms`, 5 s by default).
/// `config_json`: see `Config::from_json` (`{"desk": "HOST[:PORT]", "token": "…", "mix":
/// "…", "transport": "auto"|"unicast"|"multicast", "buffer_ms": 15, …}`);
/// `ca_der`/`ca_len`: a certificate to pin (the desk's or the site CA's, DER), or null
/// for plain HTTP (the desk's own machine) or `ca_sha256` in the JSON. On failure: null,
/// and the error's code in `*err_code` and its words in `err` (when given).
///
/// # Safety
/// `config_json` NUL-terminated; `ca_der` null or `ca_len` readable bytes; `err` null or
/// `err_len` writable bytes; `err_code` null or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_connect(
    config_json: *const c_char,
    ca_der: *const u8,
    ca_len: usize,
    err_code: *mut i32,
    err: *mut c_char,
    err_len: usize,
) -> *mut IdnIemReceiver {
    let say = |code: i32, msg: &str| {
        // SAFETY: as the caller promises.
        unsafe {
            if !err_code.is_null() {
                *err_code = code;
            }
            if !err.is_null() && err_len > 0 {
                let b = msg.as_bytes();
                let n = b.len().min(err_len - 1);
                std::ptr::copy_nonoverlapping(b.as_ptr(), err.cast::<u8>(), n);
                *err.add(n) = 0;
            }
        }
    };
    let r = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let json = unsafe { text(config_json) }
            .ok_or_else(|| Error::Config("config_json: UTF-8 text".into()))?;
        let v: serde_json::Value =
            serde_json::from_str(json).map_err(|e| Error::Config(format!("config_json: {e}")))?;
        let mut cfg = Config::from_json(&v)?;
        if !ca_der.is_null() && ca_len > 0 {
            // SAFETY: as the caller promises.
            let der = unsafe { std::slice::from_raw_parts(ca_der, ca_len) };
            cfg.trust = Some(Trust::Certificate(der.to_vec()));
        }
        Receiver::connect(cfg)
    }));
    match r {
        Ok(Ok(rx)) => {
            say(IDN_IEM_OK, "");
            Box::into_raw(Box::new(IdnIemReceiver {
                rx,
                #[cfg(feature = "play")]
                player: std::sync::Mutex::new(None),
            }))
        }
        Ok(Err(e)) => {
            say(code(&e), &e.to_string());
            std::ptr::null_mut()
        }
        Err(_) => {
            say(IDN_IEM_PANIC, "panic");
            std::ptr::null_mut()
        }
    }
}

/// Ends the session and frees the handle, waiting for the library's threads (not the push
/// channel's, which may be in a connect to a desk gone away: it ends by itself, and no
/// event callback comes after this returns).
///
/// Not to be called while any other call on the same handle is under way on another
/// thread (`idn_iem_render` included: stop the audio output first), nor from inside an
/// event callback. (Called from a callback all the same, the thread it runs on is let go
/// rather than waited for, so it doesn't wait for itself; the callback must not touch
/// the handle after.)
///
/// # Safety
/// `h` is null or from `idn_iem_connect`, freed once; no other call on it under way or
/// to come.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_free(h: *mut IdnIemReceiver) {
    if h.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let b = unsafe { Box::from_raw(h) };
        b.rx.close();
        drop(b);
    }));
}

/// Fills `out` with `frames` frames of the mix: stereo interleaved f32, 48 kHz.
///
/// # Safety
/// `h` valid; `out` writable for `2 * frames` floats.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_render(
    h: *const IdnIemReceiver,
    out: *mut f32,
    frames: usize,
) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(h) = (unsafe { handle(h) }) else {
            return IDN_IEM_BAD_ARGUMENT;
        };
        if out.is_null() {
            return IDN_IEM_BAD_ARGUMENT;
        }
        // SAFETY: as the caller promises.
        let buf = unsafe { std::slice::from_raw_parts_mut(out, frames * 2) };
        h.rx.render(buf);
        IDN_IEM_OK
    })
}

macro_rules! setter {
    ($name:ident, $t:ty, $method:ident, $conv:expr) => {
        /// # Safety
        /// `h` valid.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(h: *const IdnIemReceiver, ch: u16, v: $t) -> i32 {
            guard(|| {
                // SAFETY: as the caller promises.
                match unsafe { handle(h) } {
                    Some(h) => result(h.rx.$method(ch, $conv(v))),
                    None => IDN_IEM_BAD_ARGUMENT,
                }
            })
        }
    };
}

setter!(idn_iem_set_level, f32, set_level, |v| v);
setter!(idn_iem_set_pan, f32, set_pan, |v| v);
setter!(idn_iem_set_mute, i32, set_mute, |v| v != 0);
setter!(idn_iem_set_solo, i32, set_solo, |v| v != 0);
setter!(idn_iem_set_in_mix, i32, set_in_mix, |v| v != 0);

/// The mix's master level (dB).
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_set_master(h: *const IdnIemReceiver, db: f32) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        match unsafe { handle(h) } {
            Some(h) => result(h.rx.set_master(db)),
            None => IDN_IEM_BAD_ARGUMENT,
        }
    })
}

fn json_of(
    h: *const IdnIemReceiver,
    f: impl FnOnce(&Receiver) -> serde_json::Value,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the callers' callers promise `h` valid.
        unsafe { handle(h) }.map_or(std::ptr::null_mut(), |h| give(f(&h.rx).to_string()))
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// The mix as JSON (`{"id", "name", "master_db", "channels": {"<id>": {"level_db",
/// "pan", "mute", "solo"}}}`), or `null` before the desk's state came.
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_mix_json(h: *const IdnIemReceiver) -> *mut c_char {
    json_of(h, |rx| {
        rx.mix().map_or(serde_json::Value::Null, |m| m.to_json())
    })
}

/// The flow's channels as JSON: `[{"id", "name", "color", "pair", "side"}]`.
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_channels_json(h: *const IdnIemReceiver) -> *mut c_char {
    json_of(h, |rx| {
        serde_json::Value::Array(rx.channels().iter().map(|c| c.to_json()).collect())
    })
}

/// The status as JSON (connected, transport, buffer_ms, loss_pct, latency_ms, clock, …).
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_status_json(h: *const IdnIemReceiver) -> *mut c_char {
    json_of(h, |rx| rx.status().to_json())
}

/// The desk's meters on (`on` non-zero) or off (idn-iem.md §I.7.1; `Receiver::set_meters`).
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_set_meters(h: *const IdnIemReceiver, on: i32) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        unsafe { handle(h) }.map_or(IDN_IEM_BAD_ARGUMENT, |h| {
            h.rx.set_meters(on != 0);
            IDN_IEM_OK
        })
    })
}

/// The meters as JSON (`Meters::to_json`): `{"on", "seq", "age_ms", "channels":
/// {"<id>": [peak dB, RMS dB]}, "output": [[peak dB, RMS dB] left, right]}`.
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_meters_json(h: *const IdnIemReceiver) -> *mut c_char {
    json_of(h, |rx| rx.meters().to_json())
}

/// The next event as JSON (`{"type": …}`), waiting up to `timeout_ms`; null for none.
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_next_event(
    h: *const IdnIemReceiver,
    timeout_ms: u32,
) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let Some(h) = (unsafe { handle(h) }) else {
            return std::ptr::null_mut();
        };
        h.rx.next_event(Duration::from_millis(u64::from(timeout_ms)))
            .map_or(std::ptr::null_mut(), |e| give(e.to_json().to_string()))
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// The C side's callback and its pointer.
struct Callback {
    f: extern "C" fn(*mut c_void, *const c_char),
    user: *mut c_void,
}

impl Callback {
    fn call(&self, e: &Event) {
        if let Ok(s) = CString::new(e.to_json().to_string()) {
            (self.f)(self.user, s.as_ptr());
        }
    }
}

// SAFETY: the caller of `idn_iem_set_event_callback` promises the callback may be called
// from any thread with its pointer.
unsafe impl Send for Callback {}
// SAFETY: as above.
unsafe impl Sync for Callback {}

/// Events to `cb(user, json)` as they happen, on the library's threads (the string is
/// valid during the call only); null back to `idn_iem_next_event`'s queue.
///
/// When it returns, the callback it replaced is no longer running and won't be called
/// again (calls in flight on other threads are waited for), so its `user` may be freed.
/// Called from within an event callback, it doesn't wait (it would wait for itself): the
/// old callback may then still be running on another thread.
///
/// # Safety
/// `h` valid; `cb` callable from any thread with `user` until replaced or freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_set_event_callback(
    h: *const IdnIemReceiver,
    cb: Option<extern "C" fn(*mut c_void, *const c_char)>,
    user: *mut c_void,
) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(h) = (unsafe { handle(h) }) else {
            return IDN_IEM_BAD_ARGUMENT;
        };
        let f = cb.map(|f| {
            let c = Callback { f, user };
            Box::new(move |e: &Event| c.call(e)) as crate::receiver::EventCallback
        });
        h.rx.set_event_callback(f);
        IDN_IEM_OK
    })
}

/// The sound output's latency (ms): how long after a call what `idn_iem_render` fills is
/// heard. Counted in the status's `latency_ms`.
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_set_output_latency_ms(h: *const IdnIemReceiver, ms: f32) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        unsafe { handle(h) }.map_or(IDN_IEM_BAD_ARGUMENT, |h| {
            h.rx.set_output_latency_ms(ms);
            IDN_IEM_OK
        })
    })
}

/// A new token (the old one expiring).
///
/// # Safety
/// `h` valid; `token` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_set_token(h: *const IdnIemReceiver, token: *const c_char) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        match (unsafe { handle(h) }, unsafe { text(token) }) {
            (Some(h), Some(t)) => {
                h.rx.set_token(t);
                IDN_IEM_OK
            }
            _ => IDN_IEM_BAD_ARGUMENT,
        }
    })
}

/// Plays another of the mixes it may play (`idn_iem_mixes_json`), without reconnecting.
///
/// # Safety
/// `h` valid; `id` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_set_mix(h: *const IdnIemReceiver, id: *const c_char) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        match (unsafe { handle(h) }, unsafe { text(id) }) {
            (Some(h), Some(id)) => h.rx.set_mix(id).map_or_else(|e| code(&e), |()| IDN_IEM_OK),
            _ => IDN_IEM_BAD_ARGUMENT,
        }
    })
}

/// The mixes it may play as JSON: `[{"id", "name"}]` (its token's, or a whole desk's).
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_mixes_json(h: *const IdnIemReceiver) -> *mut c_char {
    json_of(h, |rx| {
        serde_json::Value::Array(
            rx.mixes()
                .into_iter()
                .map(|(id, name)| serde_json::json!({"id": id, "name": name}))
                .collect(),
        )
    })
}

/// 0 auto, 1 unicast, 2 multicast.
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_set_transport(h: *const IdnIemReceiver, transport: i32) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(h) = (unsafe { handle(h) }) else {
            return IDN_IEM_BAD_ARGUMENT;
        };
        let t = match transport {
            0 => Transport::Auto,
            1 => Transport::Unicast,
            2 => Transport::Multicast,
            _ => return IDN_IEM_BAD_ARGUMENT,
        };
        result(h.rx.set_transport(t))
    })
}

/// Plays the mix on a sound card (`device` null: the default) with the library's own
/// audio output (built with the `play` feature; else `IDN_IEM_UNSUPPORTED`). An output
/// that doesn't start, or is lost while it plays, is said with its reason: an `error`
/// event with `"error": "output"`, and the status's `error`. Lost, start it again (not
/// from inside the event callback).
///
/// # Safety
/// `h` valid; `device` null or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_play_start(
    h: *const IdnIemReceiver,
    device: *const c_char,
) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(h) = (unsafe { handle(h) }) else {
            return IDN_IEM_BAD_ARGUMENT;
        };
        #[cfg(feature = "play")]
        {
            use crate::receiver::LockOk as _;
            // SAFETY: as the caller promises.
            let device = unsafe { text(device) };
            match crate::play::Player::start(&h.rx, device) {
                Ok(p) => {
                    *h.player.lock_ok() = Some(p);
                    IDN_IEM_OK
                }
                Err(e) => {
                    h.rx.set_output_error(Some(e));
                    IDN_IEM_IO
                }
            }
        }
        #[cfg(not(feature = "play"))]
        {
            let _ = (h, device);
            IDN_IEM_UNSUPPORTED
        }
    })
}

/// Stops `idn_iem_play_start`'s output.
///
/// # Safety
/// `h` valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_play_stop(h: *const IdnIemReceiver) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(h) = (unsafe { handle(h) }) else {
            return IDN_IEM_BAD_ARGUMENT;
        };
        #[cfg(feature = "play")]
        {
            use crate::receiver::LockOk as _;
            h.player.lock_ok().take();
        }
        #[cfg(not(feature = "play"))]
        let _ = h;
        IDN_IEM_OK
    })
}

/// The talkback handle C holds (feature `talkback`).
#[cfg(feature = "talkback")]
pub struct IdnIemTalkback {
    tb: crate::talkback::Talkback,
}

/// The talkback callback and its pointer.
#[cfg(feature = "talkback")]
struct TalkbackCallback {
    f: extern "C" fn(*mut c_void, *const c_char),
    user: *mut c_void,
}

// SAFETY: the caller of `idn_iem_talkback_connect` promises the callback may be called
// from any thread with its pointer.
#[cfg(feature = "talkback")]
unsafe impl Send for TalkbackCallback {}
// SAFETY: as above.
#[cfg(feature = "talkback")]
unsafe impl Sync for TalkbackCallback {}

/// `h` as a reference (null: none).
///
/// # Safety
/// `h` is null or from `idn_iem_talkback_connect`, not yet freed.
#[cfg(feature = "talkback")]
unsafe fn talkback<'a>(h: *const IdnIemTalkback) -> Option<&'a crate::talkback::Talkback> {
    // SAFETY: as the caller promises.
    unsafe { h.as_ref() }.map(|h| &h.tb)
}

/// Talkback through IDN Voice: signs in to the site's Voice server with a site token and
/// talks in its talkback channel. Returns at once (the session starts in the
/// background). `config_json`: `{"voice": {the Site Manager's GET /api/v1/voice answer},
/// "token": "idn1.…" (audience app:voice), "channel": "Band talkback" (or left out: the
/// site's only one), "password": "…" (a password channel's; else left out), "app": "…",
/// "version": "…"}`. Events go to `cb(user, json)`
/// (`{"type": "connected"|"ready"|"talking"|"refused"|"lost"|"closed"|"error", …}`) on
/// the library's thread, the string valid during the call only; `cb` may be null. On
/// failure: null, and the error's code in `*err_code` and its words in `err` (when given).
///
/// # Safety
/// `config_json` NUL-terminated; `cb` callable from any thread with `user` until
/// `idn_iem_talkback_free` returns; `err` null or `err_len` writable bytes; `err_code`
/// null or writable.
#[cfg(feature = "talkback")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_talkback_connect(
    config_json: *const c_char,
    cb: Option<extern "C" fn(*mut c_void, *const c_char)>,
    user: *mut c_void,
    err_code: *mut i32,
    err: *mut c_char,
    err_len: usize,
) -> *mut IdnIemTalkback {
    use crate::talkback::{Talkback, TalkbackConfig, TalkbackEvent};
    let say = |code: i32, msg: &str| {
        // SAFETY: as the caller promises.
        unsafe {
            if !err_code.is_null() {
                *err_code = code;
            }
            if !err.is_null() && err_len > 0 {
                let b = msg.as_bytes();
                let n = b.len().min(err_len - 1);
                std::ptr::copy_nonoverlapping(b.as_ptr(), err.cast::<u8>(), n);
                *err.add(n) = 0;
            }
        }
    };
    let r = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let json = unsafe { text(config_json) }
            .ok_or_else(|| Error::Config("config_json: UTF-8 text".into()))?;
        let v: serde_json::Value =
            serde_json::from_str(json).map_err(|e| Error::Config(format!("config_json: {e}")))?;
        let cfg = TalkbackConfig::from_json(&v)?;
        let c = cb.map(|f| TalkbackCallback { f, user });
        Talkback::connect(cfg, move |e: TalkbackEvent| {
            if let Some(c) = &c
                && let Ok(s) = CString::new(e.to_json().to_string())
            {
                (c.f)(c.user, s.as_ptr());
            }
        })
    }));
    match r {
        Ok(Ok(tb)) => {
            say(IDN_IEM_OK, "");
            Box::into_raw(Box::new(IdnIemTalkback { tb }))
        }
        Ok(Err(e)) => {
            say(code(&e), &e.to_string());
            std::ptr::null_mut()
        }
        Err(_) => {
            say(IDN_IEM_PANIC, "panic");
            std::ptr::null_mut()
        }
    }
}

/// Push-to-talk pressed (`IDN_IEM_NOT_ALLOWED`: this user may not talk in the channel;
/// `IDN_IEM_CLOSED`: the session ended).
///
/// # Safety
/// `h` valid.
#[cfg(feature = "talkback")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_talkback_start(h: *const IdnIemTalkback) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        unsafe { talkback(h) }.map_or(IDN_IEM_BAD_ARGUMENT, |t| result(t.talk_start()))
    })
}

/// The microphone's samples (`frames` frames of `channels` interleaved f32 at `rate`,
/// any rate): sent while talking, ignored otherwise.
///
/// # Safety
/// `h` valid; `pcm` readable for `frames * channels` floats.
#[cfg(feature = "talkback")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_talkback_feed(
    h: *const IdnIemTalkback,
    pcm: *const f32,
    frames: usize,
    rate: u32,
    channels: u16,
) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(t) = (unsafe { talkback(h) }) else {
            return IDN_IEM_BAD_ARGUMENT;
        };
        if pcm.is_null() || channels == 0 || rate == 0 {
            return IDN_IEM_BAD_ARGUMENT;
        }
        // SAFETY: as the caller promises.
        let s = unsafe { std::slice::from_raw_parts(pcm, frames * usize::from(channels)) };
        result(t.talk_feed(s, rate, channels))
    })
}

/// Push-to-talk released.
///
/// # Safety
/// `h` valid.
#[cfg(feature = "talkback")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_talkback_stop(h: *const IdnIemTalkback) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        unsafe { talkback(h) }.map_or(IDN_IEM_BAD_ARGUMENT, |t| result(t.talk_stop()))
    })
}

/// The talkback status as JSON (`{"connected", "transport", "channel", "channel_id",
/// "joined", "may_talk", "held", "talking", "latency", "frame_ms", "mic_held",
/// "mic_dropped", "closed", "error"}`); null for a null handle.
///
/// # Safety
/// `h` valid.
#[cfg(feature = "talkback")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_talkback_status_json(h: *const IdnIemTalkback) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        unsafe { talkback(h) }.map_or(std::ptr::null_mut(), |t| {
            give(t.status().to_json().to_string())
        })
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Signs off and frees the handle; no event comes after it returns.
///
/// # Safety
/// `h` is null or from `idn_iem_talkback_connect`, freed once; no other call on it under
/// way or to come.
#[cfg(feature = "talkback")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_talkback_free(h: *mut IdnIemTalkback) {
    if h.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let b = unsafe { Box::from_raw(h) };
        b.tb.close();
        drop(b);
    }));
}

/// Frees a string the library gave.
///
/// # Safety
/// `s` null or from this library, freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_iem_string_free(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: as the caller promises.
        drop(unsafe { CString::from_raw(s) });
    }
}

/// The library's version (static; not freed).
#[unsafe(no_mangle)]
pub extern "C" fn idn_iem_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    /// The C header kept by hand beside this file (`HEADER`): the error codes it defines
    /// (`#define NAME VALUE`) and the functions it declares (`PREFIX…(` outside comments).
    fn header_items(header: &str, prefix: &str) -> (Vec<(String, String)>, Vec<String>) {
        let mut defines = Vec::new();
        let mut functions = Vec::new();
        for line in header.lines() {
            let code = line.split("/*").next().unwrap_or("").trim();
            if code.starts_with('*') || code.is_empty() {
                continue;
            }
            if let Some(d) = code.strip_prefix("#define ") {
                let mut w = d.split_whitespace();
                if let (Some(n), Some(v)) = (w.next(), w.next()) {
                    defines.push((n.to_owned(), v.to_owned()));
                }
                continue;
            }
            functions.extend(names_before_paren(code, prefix));
        }
        defines.sort();
        functions.sort();
        functions.dedup();
        (defines, functions)
    }

    /// The names starting `prefix` that a `(` follows in `text`.
    fn names_before_paren(text: &str, prefix: &str) -> Vec<String> {
        text.match_indices(prefix)
            .filter_map(|(at, _)| {
                let name: String = text[at..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                text[at + name.len()..].starts_with('(').then_some(name)
            })
            .collect()
    }

    /// This file's error codes (`pub const NAME: i32 = VALUE;`) and exported functions
    /// (`extern "C" fn NAME(`, and the names given to `setter!(`).
    fn rust_items(rust: &str, prefix: &str) -> (Vec<(String, String)>, Vec<String>) {
        let mut consts: Vec<(String, String)> = rust
            .lines()
            .filter_map(|l| {
                let (name, v) = l.strip_prefix("pub const ")?.split_once(": i32 = ")?;
                Some((name.to_owned(), v.trim_end_matches(';').to_owned()))
            })
            .collect();
        let mut functions: Vec<String> = ["extern \"C\" fn ", "setter!("]
            .iter()
            .flat_map(|marker| {
                rust.match_indices(marker).filter_map(move |(at, m)| {
                    let rest = &rust[at + m.len()..];
                    let name: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    name.starts_with(prefix).then_some(name)
                })
            })
            .collect();
        consts.sort();
        functions.sort();
        functions.dedup();
        (consts, functions)
    }

    /// The C header is kept by hand: it defines every error code with this file's value,
    /// and declares every exported function and no other.
    #[test]
    fn the_c_header_matches_the_exports() {
        let (defines, declared) = header_items(include_str!("../include/idn_iem.h"), "idn_iem_");
        let (consts, exported) = rust_items(include_str!("ffi.rs"), "idn_iem_");
        assert!(!consts.is_empty() && !exported.is_empty());
        assert_eq!(defines, consts, "the error codes: idn_iem.h vs ffi.rs");
        assert_eq!(declared, exported, "the functions: idn_iem.h vs ffi.rs");
    }

    /// A function's parameters as (name, Rust type), and its result's type.
    type Signature = (Vec<(String, String)>, String);

    /// A C type as this file writes it.
    fn rust_type(c: &str) -> String {
        let c = c.trim();
        let (pointer, c) = match (c.strip_suffix('*'), c.strip_prefix("const ")) {
            (Some(_), Some(c)) => ("*const ", c.trim_end_matches('*')),
            (Some(c), None) => ("*mut ", c),
            (None, _) => ("", c),
        };
        let t = match (pointer, c.trim()) {
            ("", "void") => "",
            (_, "void") => "c_void",
            (_, "char") => "c_char",
            (_, "float") => "f32",
            (_, "size_t") => "usize",
            (_, "uint8_t") => "u8",
            (_, "uint16_t") => "u16",
            (_, "int32_t") => "i32",
            (_, "uint32_t") => "u32",
            (_, "IdnIemEventCallback") => "Option<extern \"C\" fn(*mut c_void, *const c_char)>",
            (_, t) => t,
        };
        format!("{pointer}{t}")
    }

    /// The header's functions, by name.
    fn header_signatures(header: &str) -> BTreeMap<String, Signature> {
        // Without the comments and the preprocessor's lines.
        let mut code = String::new();
        let mut rest = header;
        while let Some((before, after)) = rest.split_once("/*") {
            code.push_str(before);
            rest = after.split_once("*/").unwrap().1;
        }
        code.push_str(rest);
        let code: Vec<&str> = code
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect();
        code.join(" ")
            .split(';')
            .filter_map(|d| {
                let (head, params) = d.split_once('(')?;
                let at = head.find("idn_iem_")?;
                let (result, name) = head.split_at(at);
                let params = params
                    .trim_end()
                    .strip_suffix(')')
                    .unwrap()
                    .split(',')
                    .filter(|p| p.trim() != "void")
                    .map(|p| {
                        let p = p.trim();
                        let name = p.rfind([' ', '*']).unwrap() + 1;
                        (p[name..].to_owned(), rust_type(&p[..name]))
                    })
                    .collect();
                Some((name.trim().to_owned(), (params, rust_type(result))))
            })
            .collect()
    }

    /// `s` up to the bracket that closes the one before it, and what follows.
    fn to_closing(s: &str) -> (&str, &str) {
        let mut depth = 1;
        for (at, c) in s.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return (&s[..at], &s[at + 1..]);
            }
        }
        panic!("no closing bracket: {s:.60}");
    }

    /// This file's exported functions, by name.
    fn rust_signatures(rust: &str) -> BTreeMap<String, Signature> {
        let one_line = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut all = BTreeMap::new();
        for d in rust.split("extern \"C\" fn ").skip(1) {
            let Some((name, rest)) = d.split_once('(') else {
                continue;
            };
            if !name.starts_with("idn_iem_") {
                continue;
            }
            let (params, after) = to_closing(rest);
            // (A callback's type has commas of its own: a parameter starts at a name and
            // a colon.)
            let mut list: Vec<(String, String)> = Vec::new();
            for p in params.split(',').map(one_line).filter(|p| !p.is_empty()) {
                match p.split_once(": ") {
                    Some((n, t)) => list.push((n.to_owned(), t.to_owned())),
                    None => {
                        let last = &mut list.last_mut().unwrap().1;
                        last.push_str(", ");
                        last.push_str(&p);
                    }
                }
            }
            let result = one_line(after.split('{').next().unwrap());
            let result = result.trim_start_matches("->").trim().to_owned();
            all.insert(name.to_owned(), (list, result));
        }
        // The channel setters: (the handle, the channel, the value of the type named).
        for d in rust.split("setter!(").skip(1) {
            let mut words = d.split(',').map(str::trim);
            let (Some(name), Some(value)) = (words.next(), words.next()) else {
                continue;
            };
            if !name.starts_with("idn_iem_") {
                continue;
            }
            let params = [("h", "*const IdnIemReceiver"), ("ch", "u16"), ("v", value)]
                .map(|(n, t)| (n.to_owned(), t.to_owned()));
            all.insert(name.to_owned(), (params.to_vec(), "i32".to_owned()));
        }
        all
    }

    /// The header declares each function with this file's parameters, in their order, and
    /// its result. (An app built with two of them the other way round builds without a
    /// word, and passes the wrong values.)
    #[test]
    fn the_c_header_has_the_exports_parameters() {
        let mut header = header_signatures(include_str!("../include/idn_iem.h"));
        let rust = rust_signatures(include_str!("ffi.rs"));
        assert!(rust.len() > 20, "{}", rust.len());
        // The channel setters' value has a name of its own in the header.
        for (params, _) in header.values_mut() {
            if params.len() == 3 && params[1].0 == "ch" {
                params[2].0 = "v".to_owned();
            }
        }
        assert_eq!(
            header.keys().collect::<Vec<_>>(),
            rust.keys().collect::<Vec<_>>()
        );
        for (name, of_header) in &header {
            assert_eq!(of_header, &rust[name], "{name}: idn_iem.h vs ffi.rs");
        }
    }

    /// No handle (null) is an answer, never a crash: every exported function is called
    /// with one, and one added without a line here fails.
    #[test]
    fn every_export_takes_a_null_handle() {
        use super::*;
        use std::ptr::{null, null_mut};
        let mut called: Vec<&str> = Vec::new();
        // Those that answer with a code: a bad argument.
        macro_rules! refused {
            ($($f:ident($($a:expr),*);)*) => {$(
                called.push(stringify!($f));
                // SAFETY: null for each pointer, which the function takes as none given.
                assert_eq!(unsafe { $f($($a),*) }, IDN_IEM_BAD_ARGUMENT, "{}", stringify!($f));
            )*};
        }
        // Those that answer with text or a handle: none.
        macro_rules! nothing {
            ($($f:ident($($a:expr),*);)*) => {$(
                called.push(stringify!($f));
                // SAFETY: as above.
                assert!(unsafe { $f($($a),*) }.is_null(), "{}", stringify!($f));
            )*};
        }
        refused! {
            idn_iem_render(null(), null_mut(), 0);
            idn_iem_set_level(null(), 1, 0.0);
            idn_iem_set_pan(null(), 1, 0.0);
            idn_iem_set_mute(null(), 1, 1);
            idn_iem_set_solo(null(), 1, 1);
            idn_iem_set_in_mix(null(), 1, 1);
            idn_iem_set_master(null(), 0.0);
            idn_iem_set_meters(null(), 1);
            idn_iem_set_event_callback(null(), None, null_mut());
            idn_iem_set_output_latency_ms(null(), 1.0);
            idn_iem_set_token(null(), null());
            idn_iem_set_mix(null(), null());
            idn_iem_set_transport(null(), 0);
            idn_iem_play_start(null(), null());
            idn_iem_play_stop(null());
        }
        nothing! {
            idn_iem_connect(null(), null(), 0, null_mut(), null_mut(), 0);
            idn_iem_mix_json(null());
            idn_iem_channels_json(null());
            idn_iem_status_json(null());
            idn_iem_meters_json(null());
            idn_iem_mixes_json(null());
            idn_iem_next_event(null(), 0);
        }
        #[cfg(feature = "talkback")]
        {
            refused! {
                idn_iem_talkback_start(null());
                idn_iem_talkback_feed(null(), null(), 0, 48_000, 1);
                idn_iem_talkback_stop(null());
            }
            nothing! {
                idn_iem_talkback_connect(null(), None, null_mut(), null_mut(), null_mut(), 0);
                idn_iem_talkback_status_json(null());
            }
            // SAFETY: as above.
            unsafe { idn_iem_talkback_free(null_mut()) };
            called.push("idn_iem_talkback_free");
        }
        // SAFETY: as above.
        unsafe {
            idn_iem_free(null_mut());
            idn_iem_string_free(null_mut());
        }
        assert!(!idn_iem_version().is_null());
        called.extend(["idn_iem_free", "idn_iem_string_free", "idn_iem_version"]);
        called.sort_unstable();
        let (_, mut exported) = rust_items(include_str!("ffi.rs"), "idn_iem_");
        if !cfg!(feature = "talkback") {
            exported.retain(|n| !n.contains("talkback"));
        }
        assert_eq!(called, exported, "called with null vs exported");
    }
}
