//! VST3 plugins through the `vst3` bindings (Steinberg's SDK interfaces, MIT since VST
//! 3.8): the module, its factory, the component with its audio processor and edit
//! controller (one object or two, connected), and what a host must provide itself: the
//! host application (with messages for plugins whose two halves talk), parameter-change
//! queues, a memory stream for state, and a component handler.
//!
//! VST3 parameters are normalised (0–1); the desk sees them that way, with the plugin's
//! own text for each value.
//!
//! Here: the module and what is read from it ([`describe`]). The host's own COM objects
//! are in `host_objects`, the plugin (main-thread and audio sides) in `plugin`.

mod host_objects;
mod plugin;

pub use plugin::open;

use std::ffi::c_char;
#[cfg(unix)]
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vst3::ComPtr;
use vst3::Steinberg::*;

// ---------------------------------------------------------------------------------------
// The module.

/// A loaded `.vst3` module; its exit function runs when the last plugin from it is gone.
struct Module {
    factory: Option<ComPtr<IPluginFactory>>,
    lib: Option<libloading::Library>,
}

impl Drop for Module {
    fn drop(&mut self) {
        // The factory before the library's exit function.
        self.factory = None;
        let lib = self.lib.take();
        if let Some(lib) = lib {
            let exit: &[u8] = if cfg!(windows) {
                b"ExitDll"
            } else if cfg!(target_os = "macos") {
                b"bundleExit"
            } else {
                b"ModuleExit"
            };
            // SAFETY: the module's own exit function, as the VST3 module rules ask.
            if let Ok(f) = unsafe { lib.get::<unsafe extern "C" fn() -> bool>(exit) } {
                // SAFETY: called once, with the factory released above and the library still
                // loaded.
                unsafe { f() };
            }
        }
    }
}

/// The library inside a bundle (`NAME.vst3/Contents/ARCH-OS/NAME.so|.vst3`), or the file.
fn binary(path: &Path) -> PathBuf {
    if !path.is_dir() {
        return path.into();
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    };
    if cfg!(windows) {
        path.join("Contents")
            .join(format!("{arch}-win"))
            .join(format!("{stem}.vst3"))
    } else {
        path.join("Contents")
            .join(format!("{arch}-linux"))
            .join(format!("{stem}.so"))
    }
}

fn load(path: &str) -> Result<Arc<Module>, String> {
    let bin = binary(Path::new(path));
    // SAFETY: loading a plugin runs its code; that is what this process is for.
    let lib =
        unsafe { libloading::Library::new(&bin) }.map_err(|e| format!("{}: {e}", bin.display()))?;
    #[cfg(unix)]
    {
        // ModuleEntry gets the library's handle (some plugins find their resources by it).
        let lib = libloading::os::unix::Library::from(lib);
        let handle = lib.into_raw();
        // SAFETY: the handle was just taken from a library we own; it is put back below.
        let lib = unsafe { libloading::os::unix::Library::from_raw(handle) };
        // SAFETY: the module's entry function, given its own handle, called once before anything
        // else in it (the VST3 module rules).
        if let Ok(entry) =
            unsafe { lib.get::<unsafe extern "C" fn(*mut c_void) -> bool>(b"ModuleEntry") }
            && !unsafe { entry(handle) }
        {
            return Err("its ModuleEntry failed".into());
        }
        finish_load(libloading::Library::from(lib))
    }
    #[cfg(windows)]
    {
        // SAFETY: as above: the Windows entry function, once, before the factory.
        if let Ok(init) = unsafe { lib.get::<unsafe extern "system" fn() -> bool>(b"InitDll") }
            && !unsafe { init() }
        {
            return Err("its InitDll failed".into());
        }
        finish_load(lib)
    }
}

fn finish_load(lib: libloading::Library) -> Result<Arc<Module>, String> {
    // SAFETY: the VST3 module's factory function.
    let get = unsafe {
        lib.get::<unsafe extern "system" fn() -> *mut IPluginFactory>(b"GetPluginFactory")
    }
    .map_err(|_| "no GetPluginFactory: not a VST3 plugin")?;
    // SAFETY: GetPluginFactory hands over a counted reference (or null), which the ComPtr now owns.
    let factory = unsafe { ComPtr::from_raw(get()) }.ok_or("no factory")?;
    Ok(Arc::new(Module {
        factory: Some(factory),
        lib: Some(lib),
    }))
}

fn cstr(b: &[c_char]) -> String {
    let bytes: Vec<u8> = b
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn utf16(s: &[u16]) -> String {
    String::from_utf16_lossy(&s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())])
}

/// A class id as VST3 writes it: 32 upper-case hex digits.
fn hex(cid: &TUID) -> String {
    idn_common::hex::hex(&cid.map(|b| b as u8)).to_ascii_uppercase()
}

fn unhex(s: &str) -> Option<TUID> {
    let b: [u8; 16] = idn_common::hex::unhex(s)?.try_into().ok()?;
    Some(b.map(|b| b as c_char))
}

/// The audio effects in a `.vst3` module: (class id, name, vendor).
pub fn describe(path: &str) -> Result<Vec<(String, String, String)>, String> {
    let m = load(path)?;
    let f = m.factory.as_ref().expect("loaded");
    // SAFETY: PFactoryInfo is plain C data (zero is a valid value) for the factory to fill; the
    // factory is alive while `m` is.
    let mut fi: PFactoryInfo = unsafe { std::mem::zeroed() };
    unsafe { f.getFactoryInfo(&mut fi) };
    let vendor = cstr(&fi.vendor);
    let f2 = f.cast::<IPluginFactory2>();
    let mut out = Vec::new();
    // SAFETY: the live factory, as above; a zeroed PClassInfo is plain C data for it to fill.
    for i in 0..unsafe { f.countClasses() } {
        let mut ci: PClassInfo = unsafe { std::mem::zeroed() };
        if unsafe { f.getClassInfo(i, &mut ci) } != kResultOk
            || cstr(&ci.category) != "Audio Module Class"
        {
            continue;
        }
        let v = f2
            .as_ref()
            .and_then(|f2| {
                // SAFETY: as above, for PClassInfo2.
                let mut c2: PClassInfo2 = unsafe { std::mem::zeroed() };
                (unsafe { f2.getClassInfo2(i, &mut c2) } == kResultOk).then(|| cstr(&c2.vendor))
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vendor.clone());
        out.push((hex(&ci.cid), cstr(&ci.name), v));
    }
    Ok(out)
}
