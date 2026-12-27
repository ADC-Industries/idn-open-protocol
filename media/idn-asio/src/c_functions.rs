//! The `idn_asio_*` functions the driver object calls. Their contract is the crate's
//! ("Safety" in `lib.rs`).

use crate::{BUFFER, Config, DEFAULT_INSTANCE, Driver, RATES, Switch, on_a_clock};
use idn_open_protocol::node::Node;
use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

// ---------------------------------------------------------------------------------------
// What the ASIO object calls (plain values only). `d` is the pointer `idn_asio_new` gave.

/// A driver handed to a thread to be dropped there.
struct SendDriver {
    _d: Box<Driver>,
}
// SAFETY: the driver is shared across threads already (its state behind locks and
// atomics); here it only moves to be dropped.
unsafe impl Send for SendDriver {}

/// The program's name (its executable's), for the defaults.
fn program_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .map(|s| {
            let mut c = s.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        })
        .unwrap_or_else(|| "ASIO".into())
}

fn put_str(dst: *mut c_char, cap: usize, s: &str) {
    if dst.is_null() || cap == 0 {
        return;
    }
    let b: Vec<u8> = s.bytes().filter(|&c| c != 0).take(cap - 1).collect();
    // SAFETY: `dst` is non-null with `cap` bytes (checked above, the module's contract); at most
    // `cap - 1` bytes and the NUL are written.
    unsafe {
        std::ptr::copy_nonoverlapping(b.as_ptr() as *const c_char, dst, b.len());
        *dst.add(b.len()) = 0;
    }
}

/// The driver, shared: no entry point makes a `&mut` of it (the program calls from its own
/// threads while others run).
pub(super) unsafe fn dr<'a>(p: *mut c_void) -> &'a Driver {
    // SAFETY: the module's contract: `p` came from `idn_asio_new` and is not yet freed.
    unsafe { &*(p as *const Driver) }
}

/// Runs a step that may fail: 1 on success; else 0, with the reason for
/// `idn_asio_error`. A panic (a bug) is a failure too: unwinding out of these functions
/// would end the program (the DAW) on the spot.
fn guarded(drv: &Driver, f: impl FnOnce(&Driver) -> Result<(), String>) -> i32 {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(drv)));
    match r {
        Ok(Ok(())) => 1,
        Ok(Err(e)) => {
            drv.set_error(e);
            0
        }
        Err(_) => {
            drv.set_error("internal error in the IDN driver".into());
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn idn_asio_new() -> *mut c_void {
    idn_asio_new_instance(DEFAULT_INSTANCE)
}

/// A driver for instance `instance` (see [`Config::load_instance`]).
pub fn idn_asio_new_instance(instance: &str) -> *mut c_void {
    // (A panic kept inside: unwinding out of an extern function aborts the host.)
    std::panic::catch_unwind(|| {
        // The IDN state folder (on Windows %LOCALAPPDATA%\idn-open-protocol, as the mixer's).
        let dir = Some(idn_common::paths::state_dir_or_temp());
        Box::into_raw(Box::new(Driver::new(Config::load_instance(
            dir.as_deref(),
            &program_name(),
            instance,
        )))) as *mut c_void
    })
    .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_free(p: *mut c_void) {
    if !p.is_null() {
        // SAFETY: `p` came from `Box::into_raw` in `idn_asio_new`; freed once, last.
        let d = unsafe { Box::from_raw(p as *mut Driver) };
        // The last release from inside the program's callback: the network let go on a
        // thread of its own, not on the time-critical one.
        if on_a_clock() {
            let d = SendDriver { _d: d };
            let _ = std::thread::Builder::new()
                .name("idn-asio-free".into())
                .spawn(move || drop(d));
        } else {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(d)));
        }
    }
}

/// 1 when ready, also while the machine's Node doesn't answer yet (nothing is on the
/// network until it does); else 0, with the reason in `idn_asio_error`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_init(p: *mut c_void) -> i32 {
    // SAFETY: the module's contract (`p` from `idn_asio_new`, not freed).
    guarded(unsafe { dr(p) }, |drv| {
        let app = format!("idn-asio ({})", drv.config.name);
        if idn_open_protocol::node::endpoints().is_empty() {
            idn_open_protocol::log::log(
                "idn-asio: the IDN Node is turned off: outputs only, unencrypted, no inputs from the routing matrix",
            );
            return drv.init(None, None);
        }
        match Node::connect(&app) {
            Ok(n) => drv.init(Some(Arc::new(n)), None),
            // Never unencrypted because the Node is late: joined once it answers, asked on a
            // thread of its own, and the host goes on meanwhile.
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "idn-asio: waiting for the IDN Node, nothing is sent until it answers ({e}); IDN_NODE=off in the program's environment: without it, unencrypted"
                ));
                drv.init_later(None, move |ends: &AtomicBool| {
                    let ended = || ends.load(Ordering::Relaxed);
                    idn_open_protocol::cli::node_to_send_with(&app, |_| {}, ended).map(Arc::new)
                })
            }
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_error(p: *mut c_void, buf: *mut c_char, cap: i32) {
    // SAFETY: as above.
    put_str(buf, cap.max(0) as usize, &unsafe { dr(p) }.error());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_channels(p: *mut c_void, inputs: *mut i32, outputs: *mut i32) {
    // SAFETY: as above; `inputs` and `outputs` are the shim's own variables.
    let c = &unsafe { dr(p) }.config;
    unsafe {
        *inputs = c.inputs as i32;
        *outputs = c.outputs as i32;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_channel_name(
    p: *mut c_void,
    input: i32,
    ch: i32,
    buf: *mut c_char,
    cap: i32,
) -> i32 {
    // SAFETY: as above.
    let c = &unsafe { dr(p) }.config;
    let n = if input != 0 { c.inputs } else { c.outputs } as i32;
    if ch < 0 || ch >= n {
        return 0;
    }
    put_str(
        buf,
        cap.max(0) as usize,
        &format!("IDN {} {}", if input != 0 { "In" } else { "Out" }, ch + 1),
    );
    1
}

/// # Safety
///
/// The three pointers are valid for writes (the shim's own variables).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_buffer_sizes(min: *mut i32, max: *mut i32, preferred: *mut i32) {
    // SAFETY: the shim's own variables, valid for writes.
    unsafe {
        *min = BUFFER.0 as i32;
        *max = BUFFER.1 as i32;
        *preferred = BUFFER.2 as i32;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_latencies(p: *mut c_void, input: *mut i32, output: *mut i32) {
    // SAFETY: as above; `input` and `output` are the caller's own variables.
    let drv = unsafe { dr(p) };
    let (i, o) = drv.latencies();
    unsafe {
        *input = i as i32;
        *output = o as i32;
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn idn_asio_can_rate(rate: f64) -> i32 {
    RATES.iter().any(|&r| (r as f64 - rate).abs() < 0.5) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_rate(p: *mut c_void) -> f64 {
    // SAFETY: the module's contract (`p` from `idn_asio_new`, not freed).
    unsafe { dr(p) }.rate() as f64
}

/// 1 on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_set_rate(p: *mut c_void, rate: f64) -> i32 {
    // SAFETY: as above.
    guarded(unsafe { dr(p) }, |drv| drv.set_rate(rate.round() as u32))
}

/// 1 on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_create_buffers(p: *mut c_void, frames: i32) -> i32 {
    // SAFETY: as above.
    guarded(unsafe { dr(p) }, |drv| {
        drv.create_buffers(frames.max(0) as u32)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_buffer(
    p: *mut c_void,
    input: i32,
    ch: i32,
    half: i32,
) -> *mut f32 {
    // SAFETY: as above.
    let drv = unsafe { dr(p) };
    // A channel or half that doesn't exist: none (two entries sharing channel 0's
    // buffers).
    if ch < 0 || !(0..=1).contains(&half) {
        return std::ptr::null_mut();
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drv.buffer(input != 0, ch as usize, half as usize)
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// A step with nothing to answer, a panic in it kept from unwinding into the host.
fn quietly(drv: &Driver, f: impl FnOnce(&Driver)) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(drv))).is_err() {
        drv.set_error("internal error in the IDN driver".into());
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_dispose_buffers(p: *mut c_void) {
    // SAFETY: as above.
    quietly(unsafe { dr(p) }, |drv| drv.dispose_buffers());
}

/// 1 on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_start(p: *mut c_void, switch: Switch, ctx: *mut c_void) -> i32 {
    // SAFETY: as above; `ctx` is the shim's object, alive until it frees the driver (which stops
    // the clock first).
    guarded(unsafe { dr(p) }, |drv| drv.start(switch, ctx))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_stop(p: *mut c_void) {
    // SAFETY: the module's contract (`p` from `idn_asio_new`, not freed).
    quietly(unsafe { dr(p) }, |drv| drv.stop());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn idn_asio_position(p: *mut c_void, samples: *mut u64, nanos: *mut u64) {
    // SAFETY: as above; `samples` and `nanos` are the shim's own variables.
    let (s, n) = unsafe { dr(p) }.position();
    unsafe {
        *samples = s;
        *nanos = n;
    }
}
