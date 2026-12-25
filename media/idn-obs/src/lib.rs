//! An example OBS Studio plugin on the IDN Open Protocol: IDN sources (the network into
//! OBS) and IDN outputs (OBS's program out to the network). Built against the installed
//! OBS's public plugin API (see `build.rs`); design and status in `README.md`.
//!
//! Only OBS's side is here: libobs's calls, the registration of the sources and the
//! output, their properties, the program and preview outputs kept on and their settings
//! ([`panel`]: for the plugin's own UI, from Rust or a local JSON API), and OBS's structs
//! turned into the kit's types and back. Everything else is `idn-plugin-kit`. An application ships this
//! plugin under its own name: [`names`] holds what it renames.
//!
//! The plugin as distributed is GPL (it links libobs); the kit and the library it uses
//! stay MIT OR Apache-2.0.

#![allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code
)]

use entry::guarded;
use idn_plugin_kit as kit;

/// libobs's C API, generated at build time from the installed headers.
pub mod ffi {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

mod audio;
mod convert;
mod entry;
mod gpu_view;
pub mod names;
mod net_settings;
mod output;
pub mod panel;
mod routed;
mod source;

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};

/// What `OBS_DECLARE_MODULE()` expands to, written out: OBS hands the module its
/// pointer and asks the API version it was built for.
static mut MODULE: *mut ffi::obs_module_t = std::ptr::null_mut();

#[unsafe(no_mangle)]
pub extern "C" fn obs_module_set_pointer(module: *mut ffi::obs_module_t) {
    // SAFETY: OBS calls this once, at load, before any other call into the module.
    unsafe { MODULE = module };
}

#[unsafe(no_mangle)]
pub extern "C" fn obs_current_module() -> *mut ffi::obs_module_t {
    // SAFETY: written once at load (above), before anything reads it; no reference is
    // taken.
    unsafe { MODULE }
}

#[unsafe(no_mangle)]
pub extern "C" fn obs_module_ver() -> u32 {
    // MAKE_SEMANTIC_VERSION(major, minor, patch) of the headers this was built against.
    (ffi::LIBOBS_API_MAJOR_VER << 24)
        | (ffi::LIBOBS_API_MINOR_VER << 16)
        | ffi::LIBOBS_API_PATCH_VER
}

#[unsafe(no_mangle)]
pub extern "C" fn obs_module_name() -> *const c_char {
    names::MODULE_NAME.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn obs_module_description() -> *const c_char {
    names::MODULE_DESCRIPTION.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn obs_module_load() -> bool {
    guarded("obs_module_load", false, load)
}

/// The plugin's start: its log, and its sources and output registered. `false`: it stays
/// off.
fn load() -> bool {
    idn_open_protocol::log::set_logger(library_log);
    kit::init(kit::Host {
        name: names::HOST_NAME,
        app: names::APP_NAME,
        log: kit_log,
        clock_ns: obs_clock_ns,
    });
    // Another copy of this plugin loaded first (an old one left in a system folder): its
    // sources are the ones OBS uses, and two copies' threads crashed OBS at exit. This one
    // stays off and says where it is.
    // SAFETY: a NUL-ended id; a plain libobs call during module load.
    if !unsafe { ffi::obs_source_get_display_name(names::SOURCE_ID.as_ptr()) }.is_null() {
        log(
            ffi::LOG_WARNING,
            &format!(
                "idn-obs {} ({}): another IDN plugin is already loaded and is the one in use; this copy ({}) stays off. Remove the other one (see the modules loaded above).",
                env!("CARGO_PKG_VERSION"),
                idn_open_protocol::build_line(),
                own_path()
            ),
        );
        return false;
    }
    // Never unloaded: the library's threads (network, discovery, the Node) may still be
    // running when OBS frees its modules at exit.
    pin();
    source::register();
    routed::register();
    output::register();
    log(
        ffi::LOG_INFO,
        &format!(
            "idn-obs {} ({}) loaded (libobs API {}.{}.{})",
            env!("CARGO_PKG_VERSION"),
            idn_open_protocol::build_line(),
            ffi::LIBOBS_API_MAJOR_VER,
            ffi::LIBOBS_API_MINOR_VER,
            ffi::LIBOBS_API_PATCH_VER
        ),
    );
    true
}

/// After the frontend exists: its events drive the sources' tally; the program and
/// preview outputs' settings and local API, and those outputs started if they were on.
#[unsafe(no_mangle)]
pub extern "C" fn obs_module_post_load() {
    // (Each on its own: a fault in one leaves the other working.)
    guarded("obs_module_post_load: tally", (), source::watch_frontend);
    guarded("obs_module_post_load: outputs", (), panel::start);
}

#[unsafe(no_mangle)]
pub extern "C" fn obs_module_unload() {
    guarded("obs_module_unload: outputs", (), panel::stop);
    guarded("obs_module_unload: tally", (), source::unwatch_frontend);
    // From here on nothing goes to OBS's log: the library's threads (a receiver's session
    // ending, a link closing) outlive the module, and OBS frees its log handler as it
    // exits; a line written then took OBS down after "Freeing OBS context data".
    UNLOADED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Set by `obs_module_unload`.
static UNLOADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This library's file.
#[cfg(unix)]
fn own_path() -> String {
    // SAFETY: `Dl_info` is plain pointers and integers; all zeros is a valid value.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    let addr = obs_module_load as *const libc::c_void;
    // SAFETY: an address in this library and a `Dl_info` to fill.
    if unsafe { libc::dladdr(addr, &mut info) } == 0 || info.dli_fname.is_null() {
        return "?".into();
    }
    // SAFETY: checked non-null above; the loader's string for this library, which stays
    // loaded.
    unsafe { CStr::from_ptr(info.dli_fname) }
        .to_string_lossy()
        .into_owned()
}

/// Kept loaded until the process ends (`RTLD_NODELETE`).
#[cfg(unix)]
fn pin() {
    let Ok(path) = CString::new(own_path()) else {
        return;
    };
    // A second reference that is never closed, and marks the library not to be unloaded.
    // SAFETY: a NUL-ended path; the handle is kept on purpose (never closed).
    unsafe {
        libc::dlopen(
            path.as_ptr(),
            libc::RTLD_NOW | libc::RTLD_NOLOAD | libc::RTLD_NODELETE,
        )
    };
}

#[cfg(windows)]
fn own_module(flags: u32) -> windows_sys::Win32::Foundation::HMODULE {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GetModuleHandleExW,
    };
    let mut h = std::ptr::null_mut();
    // SAFETY: an address in this module and a handle to fill.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | flags,
            obs_module_load as *const u16,
            &mut h,
        )
    };
    h
}

#[cfg(windows)]
fn own_path() -> String {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
    };
    let h = own_module(GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT);
    let mut buf = [0u16; 1024];
    // SAFETY: the buffer and its length in u16s; the count returned is within it.
    let n = unsafe { GetModuleFileNameW(h, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// Kept loaded until the process ends.
#[cfg(windows)]
fn pin() {
    own_module(windows_sys::Win32::System::LibraryLoader::GET_MODULE_HANDLE_EX_FLAG_PIN);
}

/// The library's log lines, into OBS's log.
fn library_log(msg: &str) {
    log(ffi::LOG_INFO, &format!("idn: {msg}"));
}

/// The kit's log lines, into OBS's log.
fn kit_log(level: kit::Level, msg: &str) {
    let level = match level {
        kit::Level::Info => ffi::LOG_INFO,
        kit::Level::Warning => ffi::LOG_WARNING,
    };
    log(level, msg);
}

/// OBS's clock (`os_gettime_ns`, monotonic): what its frames and sound are stamped with.
fn obs_clock_ns() -> u64 {
    // SAFETY: no arguments.
    unsafe { ffi::os_gettime_ns() }
}

/// One line into OBS's log (`blog`), with the text passed as an argument so that '%'
/// in it is harmless.
pub(crate) fn log(level: u32, msg: &str) {
    if UNLOADED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let Ok(c) = CString::new(msg.replace('\0', " ")) else {
        return;
    };
    // SAFETY: one "%s" in the format and one NUL-ended string for it.
    unsafe { ffi::blog(level as c_int, names::LOG_FORMAT.as_ptr(), c.as_ptr()) };
}

/// A string setting, owned.
pub(crate) unsafe fn setting_str(settings: *mut ffi::obs_data_t, name: &CStr) -> String {
    // SAFETY: the caller's settings (this function's contract) and a NUL-ended name.
    let p = unsafe { ffi::obs_data_get_string(settings, name.as_ptr()) };
    if p.is_null() {
        return String::new();
    }
    // SAFETY: checked non-null; the settings own the string, copied here before returning.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// OBS's settings of one source or output, read by the kit.
pub(crate) struct ObsSettings(*mut ffi::obs_data_t);

impl ObsSettings {
    /// # Safety
    /// `settings` is OBS's, live for as long as this value.
    pub(crate) unsafe fn new(settings: *mut ffi::obs_data_t) -> Self {
        ObsSettings(settings)
    }
}

impl kit::SettingsRead for ObsSettings {
    fn string(&self, key: &CStr) -> String {
        // SAFETY: live settings (`new`'s contract).
        unsafe { setting_str(self.0, key) }
    }

    fn bool(&self, key: &CStr) -> bool {
        // SAFETY: live settings (`new`'s contract); a NUL-ended key.
        unsafe { ffi::obs_data_get_bool(self.0, key.as_ptr()) }
    }

    fn int(&self, key: &CStr) -> i64 {
        // SAFETY: live settings (`new`'s contract); a NUL-ended key.
        unsafe { ffi::obs_data_get_int(self.0, key.as_ptr()) }
    }
}

/// Records the kit's `defaults` as OBS's defaults in `settings`.
///
/// # Safety
/// `settings` is OBS's, live for the call.
pub(crate) unsafe fn set_defaults(
    settings: *mut ffi::obs_data_t,
    defaults: &[(&CStr, kit::Value)],
) {
    for (key, value) in defaults {
        // SAFETY: the caller's settings; NUL-ended keys and values, which OBS copies.
        unsafe {
            match value {
                kit::Value::Bool(b) => ffi::obs_data_set_default_bool(settings, key.as_ptr(), *b),
                kit::Value::Int(i) => ffi::obs_data_set_default_int(settings, key.as_ptr(), *i),
                kit::Value::Str(s) => {
                    let s = CString::new(s.as_str()).unwrap_or_default();
                    ffi::obs_data_set_default_string(settings, key.as_ptr(), s.as_ptr());
                }
            }
        }
    }
}

/// Adds the video threads setting to a properties page.
pub(crate) unsafe fn add_threads_property(props: *mut ffi::obs_properties_t) {
    let label = format!(
        "Video threads, shared by every IDN source and output in OBS (0: the machine's \
         setting in the IDN Node, else automatic: {} here; the one set last wins)",
        idn_open_protocol::default_worker_threads()
    );
    let label = std::ffi::CString::new(label).unwrap_or_default();
    // SAFETY: the caller's properties page; NUL-ended strings that outlive the call.
    unsafe {
        ffi::obs_properties_add_int(props, kit::keys::THREADS.as_ptr(), label.as_ptr(), 0, 64, 1);
    }
}
