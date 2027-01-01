//! The C ABI (`include/idn_voice_client.h`): for an app's JNI wrapper. An opaque handle;
//! the configuration and commands as JSON; events to a callback as JSON; sound as 16-bit
//! samples. Results: `IDN_VOICE_OK` (0) or a negative `IDN_VOICE_*` code. No call
//! unwinds into C: a panic is `IDN_VOICE_PANIC` (or a null handle).
//!
//! Threads: every function may be called from any thread, at the same time as any other,
//! except `idn_voice_close`, which must be the handle's last call (no other on it under
//! way or after). `idn_voice_pull_speaker_i16` (or `_at`) is for the audio output thread. The
//! callback runs on the library's threads, one event at a time; it must not block, and
//! its string is valid only during the call.

use crate::client::Client;
use crate::config::Config;
use serde_json::json;
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};

pub const IDN_VOICE_OK: i32 = 0;
pub const IDN_VOICE_BAD_ARGUMENT: i32 = -1;
pub const IDN_VOICE_BAD_JSON: i32 = -2;
pub const IDN_VOICE_BAD_RATE: i32 = -3;
pub const IDN_VOICE_PANIC: i32 = -4;
/// The Opus encoder failed (not the caller's input).
pub const IDN_VOICE_CODEC: i32 = -5;

/// The callback: `user_data` as given, and one event's JSON (UTF-8, NUL-terminated; valid
/// during the call only).
pub type IdnVoiceEventCallback =
    Option<unsafe extern "C" fn(user_data: *mut c_void, event_json: *const c_char)>;

/// The handle C holds.
pub struct IdnVoiceClient {
    client: Client,
    /// For the answers to its requests of app data (they come as events do).
    callback: Option<std::sync::Arc<Callback>>,
}

/// The app's callback and its pointer, called from the library's threads (the app says
/// they may be, by giving them).
struct Callback {
    f: unsafe extern "C" fn(*mut c_void, *const c_char),
    user: *mut c_void,
}

// SAFETY: the C side promises the callback and its data may be used from any thread
// (the header says so); the library calls it one event at a time.
unsafe impl Send for Callback {}
// SAFETY: as above.
unsafe impl Sync for Callback {}

impl Callback {
    fn call(&self, json: &str) {
        let Ok(s) = CString::new(json.replace('\0', " ")) else {
            return;
        };
        // SAFETY: the function and pointer the app gave; the string lives through the call.
        unsafe { (self.f)(self.user, s.as_ptr()) }
    }
}

fn guard(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(IDN_VOICE_PANIC)
}

/// # Safety
/// `h` is null or from `idn_voice_connect`, not yet closed.
unsafe fn handle<'a>(h: *const IdnVoiceClient) -> Option<&'a Client> {
    // SAFETY: as the caller promises.
    unsafe { h.as_ref() }.map(|h| &h.client)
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

/// Starts a client (returns at once; it connects in the background). `config_json`: see
/// `Config::from_json`. Events go to `callback` (may be null: none). On a configuration
/// that can't work: null, and the callback is called once, before this returns, with
/// `{"event": "error", "what": "config", "error": "…"}`; when the client can't start
/// (its threads): the same with `"what": "start"`.
///
/// # Safety
/// `config_json` NUL-terminated; `callback` null or a function that may be called from
/// any thread with `user_data` until `idn_voice_close` returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_connect(
    config_json: *const c_char,
    callback: IdnVoiceEventCallback,
    user_data: *mut c_void,
) -> *mut IdnVoiceClient {
    let cb = callback.map(|f| Callback { f, user: user_data });
    let r = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let cfg = match unsafe { text(config_json) } {
            Some(t) => Config::from_json(t),
            None => Err("config: null or not UTF-8".to_owned()),
        };
        let cfg = match cfg {
            Ok(c) => c,
            Err(e) => {
                if let Some(cb) = &cb {
                    let ev = json!({"event": "error", "what": "config", "error": e});
                    cb.call(&ev.to_string());
                }
                return std::ptr::null_mut();
            }
        };
        // (Shared: the events get it, and a start that fails still says why.)
        let cb = cb.map(std::sync::Arc::new);
        let ev_cb = cb.clone();
        let events = move |e: crate::Event| {
            if let Some(cb) = &ev_cb {
                cb.call(&e.to_json().to_string());
            }
        };
        match Client::connect(cfg, events) {
            Ok(client) => Box::into_raw(Box::new(IdnVoiceClient {
                client,
                callback: cb,
            })),
            Err(e) => {
                if let Some(cb) = &cb {
                    let what = if e.kind() == std::io::ErrorKind::InvalidInput {
                        "config"
                    } else {
                        "start"
                    };
                    let ev = json!({"event": "error", "what": what, "error": e.to_string()});
                    cb.call(&ev.to_string());
                }
                std::ptr::null_mut()
            }
        }
    }));
    r.unwrap_or(std::ptr::null_mut())
}

/// Any command as JSON (`{"t": "join", "channel": 3}`; docs/VOICE-CLIENT.md §4.3).
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed; `json` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_send_json(h: *const IdnVoiceClient, json: *const c_char) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let (Some(c), Some(j)) = (unsafe { handle(h) }, unsafe { text(json) }) else {
            return IDN_VOICE_BAD_ARGUMENT;
        };
        match c.send_json(j) {
            Ok(()) => IDN_VOICE_OK,
            Err(_) => IDN_VOICE_BAD_JSON,
        }
    })
}

/// Push-to-talk on a channel: `on` non-zero starts talking there, zero stops (the channel
/// is then not used).
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_talk(h: *const IdnVoiceClient, channel: u32, on: i32) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(c) = (unsafe { handle(h) }) else {
            return IDN_VOICE_BAD_ARGUMENT;
        };
        if on != 0 {
            c.talk_start(channel);
        } else {
            c.talk_stop();
        }
        IDN_VOICE_OK
    })
}

/// Asks the site's program (app data; `Client::request_data`). The answer comes to the
/// callback, once: `{"event": "data_answer", "id", "status", "payload"}` (`payload` null
/// where the program gave none), or, where there is none, `{"event": "data_answer", "id",
/// "error", "code"}` (`machine_offline`, `timeout`, `turned_off`, `too_large`, `too_many`,
/// `bad_request`, `not_running`). `id`: 1 to 64 bytes, the app's own; none other waiting has
/// it. At most once: never sent again by the library.
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed; `id`, `topic` and `payload` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_request_data(
    h: *const IdnVoiceClient,
    id: *const c_char,
    topic: *const c_char,
    payload: *const c_char,
    timeout_ms: u32,
) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let (h, id, topic, payload) = unsafe { (h.as_ref(), text(id), text(topic), text(payload)) };
        let (Some(h), Some(id), Some(topic), Some(payload)) = (h, id, topic, payload) else {
            return IDN_VOICE_BAD_ARGUMENT;
        };
        let (cb, key) = (h.callback.clone(), id.to_owned());
        let within = std::time::Duration::from_millis(timeout_ms.into());
        let done = move |r: Result<crate::DataAnswer, crate::Refusal>| {
            let Some(cb) = cb else { return };
            let ev = match r {
                Ok(a) => json!({
                    "event": "data_answer", "id": key, "status": a.status,
                    "payload": a.payload.as_ref().map(|p| p.as_str()),
                }),
                Err(e) => json!({
                    "event": "data_answer", "id": key, "error": e.text,
                    "code": e.code.as_str(),
                }),
            };
            cb.call(&ev.to_string());
        };
        h.client
            .request_data(topic, payload, Some(id), within, done);
        IDN_VOICE_OK
    })
}

/// The microphone: `samples` mono 16-bit samples at `rate` (any above 0; one Opus doesn't
/// code, such as 44100, converted to 48 kHz first), in frames of the talk's length (20 or 10 ms). Sent while talking (held
/// while the link is down, `hold_mic_s`, and sent after the resume; on a `datagram` site
/// as QUIC datagrams, dropped while the link is down), dropped otherwise.
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed; `pcm` null (with 0 samples) or `samples`
/// readable samples.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_push_mic_i16(
    h: *const IdnVoiceClient,
    pcm: *const i16,
    samples: usize,
    rate: u32,
) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(c) = (unsafe { handle(h) }) else {
            return IDN_VOICE_BAD_ARGUMENT;
        };
        let pcm = if samples == 0 {
            &[][..]
        } else if pcm.is_null() {
            return IDN_VOICE_BAD_ARGUMENT;
        } else {
            // SAFETY: as the caller promises.
            unsafe { std::slice::from_raw_parts(pcm, samples) }
        };
        match c.push_mic_i16(pcm, rate) {
            Ok(()) => IDN_VOICE_OK,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => IDN_VOICE_BAD_RATE,
            Err(_) => IDN_VOICE_CODEC,
        }
    })
}

/// The speaker: fills `out` with `samples` mono 16-bit samples at 48 kHz (silence when
/// nobody talks). For the audio output thread.
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed; `out` `samples` writable samples.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_pull_speaker_i16(
    h: *const IdnVoiceClient,
    out: *mut i16,
    samples: usize,
) -> i32 {
    // SAFETY: as the caller promises.
    unsafe { idn_voice_pull_speaker_i16_at(h, out, samples, 0.0) }
}

/// As `idn_voice_pull_speaker_i16`, with how long the app's output holds the sound:
/// `output_ms` from this call until the first sample is heard (0 or less, or not a number:
/// not known). `IDN_VOICE_BAD_ARGUMENT` past 10 s.
///
/// # Safety
/// As `idn_voice_pull_speaker_i16`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_pull_speaker_i16_at(
    h: *const IdnVoiceClient,
    out: *mut i16,
    samples: usize,
    output_ms: f32,
) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(c) = (unsafe { handle(h) }) else {
            return IDN_VOICE_BAD_ARGUMENT;
        };
        if output_ms > 10_000.0 {
            return IDN_VOICE_BAD_ARGUMENT;
        }
        if samples == 0 {
            return IDN_VOICE_OK;
        }
        if out.is_null() {
            return IDN_VOICE_BAD_ARGUMENT;
        }
        // SAFETY: as the caller promises.
        let out = unsafe { std::slice::from_raw_parts_mut(out, samples) };
        // (Not a number becomes 0.)
        c.pull_speaker_i16_at(out, (f64::from(output_ms) * 1e6) as i64);
        IDN_VOICE_OK
    })
}

/// The app's output ran empty (an underrun: `AAudioStream_getXRunCount` went up): from the
/// next pull on each talker is back at its delay at once. From any thread, the audio output
/// thread too.
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_speaker_fault(h: *const IdnVoiceClient) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(c) = (unsafe { handle(h) }) else {
            return IDN_VOICE_BAD_ARGUMENT;
        };
        c.speaker_fault();
        IDN_VOICE_OK
    })
}

/// The device's network changed (Android's `ConnectivityManager.NetworkCallback`).
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_network_changed(h: *const IdnVoiceClient) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(c) = (unsafe { handle(h) }) else {
            return IDN_VOICE_BAD_ARGUMENT;
        };
        c.network_changed();
        IDN_VOICE_OK
    })
}

/// The app runs again after it was stopped for a while (`Client::awake`): the link is
/// checked now, and made again at once if the server doesn't answer.
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_awake(h: *const IdnVoiceClient) -> i32 {
    guard(|| {
        // SAFETY: as the caller promises.
        let Some(c) = (unsafe { handle(h) }) else {
            return IDN_VOICE_BAD_ARGUMENT;
        };
        c.awake();
        IDN_VOICE_OK
    })
}

/// A channel's id by its name (from `hello`'s channel list), or -1 (no such channel, or
/// no `hello` yet, or a bad argument).
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed; `name` NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_channel_id(
    h: *const IdnVoiceClient,
    name: *const c_char,
) -> i64 {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let (Some(c), Some(n)) = (unsafe { handle(h) }, unsafe { text(name) }) else {
            return -1;
        };
        c.channel_id(n).map_or(-1, i64::from)
    }))
    .unwrap_or(-1)
}

/// How the client is doing, as JSON (`Stats`): `{"transport": "quic"|"websocket"|null,
/// "talking", "latency": "standard"|"low"|"datagram", "frame_ms", "streams", "packets",
/// "buffered_ms", "target_ms", "mic_held", "mic_dropped", "lost", "stalls", "late",
/// "duplicates", "dropped", "at_most", "speaker_held", "datagrams_out", "datagrams_in"}`.
/// Freed with `idn_voice_free_string`; null for a null handle.
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_stats_json(h: *const IdnVoiceClient) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let Some(c) = (unsafe { handle(h) }) else {
            return std::ptr::null_mut();
        };
        let s = c.stats();
        let v = json!({
            "transport": s.transport.map(|t| t.name()),
            "talking": s.talking,
            "latency": s.latency.name(),
            "frame_ms": s.frame_ms,
            "streams": s.streams,
            "packets": s.packets,
            "buffered_ms": s.buffered_ms,
            "target_ms": s.target_ms,
            "mic_held": s.mic_held,
            "mic_dropped": s.mic_dropped,
            "lost": s.lost,
            "stalls": s.stalls,
            "late": s.late,
            "duplicates": s.duplicates,
            "dropped": s.dropped,
            "at_most": s.at_most,
            "speaker_held": s.speaker_held,
            "datagrams_out": s.datagrams_out,
            "datagrams_in": s.datagrams_in,
        });
        CString::new(v.to_string())
            .map(CString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// The session to come back to after a restart, as JSON `{"resume", "have"}` (merge it
/// into the next configuration), or null while there is no token (none in the configuration
/// and no `hello` yet). Freed with
/// `idn_voice_free_string`.
///
/// # Safety
/// `h` from `idn_voice_connect`, not closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_resume_state(h: *const IdnVoiceClient) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises.
        let r = unsafe { handle(h) }.and_then(Client::resume_state);
        match r {
            Some(r) => {
                let v = json!({"resume": r.token, "have": r.have});
                CString::new(v.to_string())
                    .map(CString::into_raw)
                    .unwrap_or(std::ptr::null_mut())
            }
            None => std::ptr::null_mut(),
        }
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Signs off and frees the handle: the handle's last call. No callback comes after it
/// returns. It may be called from the callback (it then doesn't wait for the `bye`).
///
/// # Safety
/// `h` null or from `idn_voice_connect`, not closed, and no other call on it under way.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_close(h: *mut IdnVoiceClient) {
    if h.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as the caller promises: from idn_voice_connect, closed once.
        let b = unsafe { Box::from_raw(h) };
        b.client.close();
        drop(b);
    }));
}

/// Frees a string the library returned.
///
/// # Safety
/// `s` null or from this library, freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_voice_free_string(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: as the caller promises.
        drop(unsafe { CString::from_raw(s) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (defines, declared) =
            header_items(include_str!("../include/idn_voice_client.h"), "idn_voice_");
        let (consts, exported) = rust_items(include_str!("ffi.rs"), "idn_voice_");
        assert!(!consts.is_empty() && !exported.is_empty());
        assert_eq!(
            defines, consts,
            "the error codes: idn_voice_client.h vs ffi.rs"
        );
        assert_eq!(
            declared, exported,
            "the functions: idn_voice_client.h vs ffi.rs"
        );
    }
    use crate::LockOk as _;
    use std::sync::Mutex;

    static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());

    unsafe extern "C" fn record(_: *mut c_void, json: *const c_char) {
        // SAFETY: the library's string, valid during the call.
        let s = unsafe { CStr::from_ptr(json) }
            .to_string_lossy()
            .into_owned();
        SEEN.lock_ok().push(s);
    }

    #[test]
    fn a_bad_configuration_is_null_and_says_why_and_null_handles_are_refused() {
        let cfg = CString::new(r#"{"credential": "c"}"#).unwrap();
        // SAFETY: valid strings and a callback that may run anywhere.
        let h = unsafe { idn_voice_connect(cfg.as_ptr(), Some(record), std::ptr::null_mut()) };
        assert!(h.is_null());
        let seen = SEEN.lock_ok().clone();
        assert!(
            seen.iter().any(|s| s.contains("\"what\":\"config\"")),
            "{seen:?}"
        );
        // SAFETY: null handles, checked.
        unsafe {
            assert_eq!(
                idn_voice_talk(std::ptr::null(), 3, 1),
                IDN_VOICE_BAD_ARGUMENT
            );
            assert_eq!(
                idn_voice_send_json(std::ptr::null(), cfg.as_ptr()),
                IDN_VOICE_BAD_ARGUMENT
            );
            assert!(idn_voice_resume_state(std::ptr::null()).is_null());
            assert!(idn_voice_stats_json(std::ptr::null()).is_null());
            assert_eq!(idn_voice_channel_id(std::ptr::null(), cfg.as_ptr()), -1);
            idn_voice_close(std::ptr::null_mut());
            idn_voice_free_string(std::ptr::null_mut());
        }
    }

    #[test]
    fn a_handle_takes_commands_and_sound_before_it_connects_and_closes() {
        // Nothing listens there: it keeps trying; every call still answers.
        let cfg = CString::new(
            r#"{"credential": "idnv1.x.y", "urls": ["ws://127.0.0.1:9/voice"], "transport": "websocket"}"#,
        )
        .unwrap();
        // SAFETY: valid strings and a callback that may run anywhere.
        let h = unsafe { idn_voice_connect(cfg.as_ptr(), Some(record), std::ptr::null_mut()) };
        assert!(!h.is_null());
        let join = CString::new(r#"{"t": "join", "channel": 3}"#).unwrap();
        let not_json = CString::new("join 3").unwrap();
        let mut out = [1i16; 960];
        // SAFETY: the handle just made, buffers of the sizes given.
        unsafe {
            assert_eq!(idn_voice_send_json(h, join.as_ptr()), IDN_VOICE_OK);
            assert_eq!(
                idn_voice_send_json(h, not_json.as_ptr()),
                IDN_VOICE_BAD_JSON
            );
            // App data asked for before it connects: told so through the callback.
            let (id, word) = (CString::new("ask-1").unwrap(), CString::new("t").unwrap());
            assert_eq!(
                idn_voice_request_data(h, id.as_ptr(), word.as_ptr(), word.as_ptr(), 1000),
                IDN_VOICE_OK
            );
            assert_eq!(
                idn_voice_request_data(h, std::ptr::null(), word.as_ptr(), word.as_ptr(), 1000),
                IDN_VOICE_BAD_ARGUMENT
            );
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let told = || {
                SEEN.lock_ok()
                    .iter()
                    .any(|s| s.contains("ask-1") && s.contains("machine_offline"))
            };
            while !told() {
                assert!(std::time::Instant::now() < until, "no answer to ask-1");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert_eq!(idn_voice_talk(h, 3, 1), IDN_VOICE_OK);
            assert_eq!(
                idn_voice_push_mic_i16(h, [0i16; 960].as_ptr(), 960, 48_000),
                IDN_VOICE_OK
            );
            assert_eq!(
                idn_voice_push_mic_i16(h, [0i16; 441].as_ptr(), 441, 44_100),
                IDN_VOICE_OK
            );
            assert_eq!(
                idn_voice_push_mic_i16(h, [0i16; 441].as_ptr(), 441, 0),
                IDN_VOICE_BAD_RATE
            );
            assert_eq!(
                idn_voice_pull_speaker_i16(h, out.as_mut_ptr(), out.len()),
                IDN_VOICE_OK
            );
            let n = out.len();
            for (ms, answer) in [
                (12.5, IDN_VOICE_OK),
                (f32::NAN, IDN_VOICE_OK),
                (20_000.0, IDN_VOICE_BAD_ARGUMENT),
            ] {
                let got = idn_voice_pull_speaker_i16_at(h, out.as_mut_ptr(), n, ms);
                assert_eq!(got, answer, "{ms} ms");
            }
            assert_eq!(idn_voice_talk(h, 3, 0), IDN_VOICE_OK);
            assert_eq!(idn_voice_speaker_fault(h), IDN_VOICE_OK);
            assert_eq!(idn_voice_network_changed(h), IDN_VOICE_OK);
            assert_eq!(idn_voice_awake(h), IDN_VOICE_OK);
            assert_eq!(idn_voice_awake(std::ptr::null()), IDN_VOICE_BAD_ARGUMENT);
            let name = CString::new("Desk").unwrap();
            assert_eq!(idn_voice_channel_id(h, name.as_ptr()), -1, "no hello yet");
            let stats = idn_voice_stats_json(h);
            assert!(!stats.is_null());
            let text = CStr::from_ptr(stats).to_string_lossy().into_owned();
            assert!(text.contains("\"latency\":\"standard\""), "{text}");
            idn_voice_free_string(stats);
            idn_voice_close(h);
        }
        assert!(out.iter().all(|&s| s == 0), "silence");
    }
}
