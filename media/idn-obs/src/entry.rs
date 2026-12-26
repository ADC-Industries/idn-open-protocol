//! The way in from OBS: every callback's work runs through [`guarded`], or through [`on`]
//! when OBS hands back one of our objects ([`object`]). A panic of ours is then a line in
//! OBS's log and an answer that means "nothing", not the end of OBS.

use crate::{ffi, log};
use std::os::raw::c_void;

/// Runs the callback `entry`'s work; `safe` is the answer when it panics.
pub(crate) fn guarded<R>(entry: &'static str, safe: R, f: impl FnOnce() -> R) -> R {
    idn_common::entry::guarded(|m| log(ffi::LOG_ERROR, m), entry, safe, f)
}

/// The object behind OBS's `data`; `None` when there is none (its `create` failed).
///
/// # Safety
/// `data` is null, or the `Box<T>` its `create` made, alive for `'a` and borrowed only as
/// shared meanwhile.
pub(crate) unsafe fn object<'a, T>(data: *mut c_void) -> Option<&'a T> {
    // SAFETY: the caller's promise.
    unsafe { (data as *const T).as_ref() }
}

/// [`object`], for one only a single callback at a time uses.
///
/// # Safety
/// As [`object`], and nothing else borrows it meanwhile.
pub(crate) unsafe fn object_mut<'a, T>(data: *mut c_void) -> Option<&'a mut T> {
    // SAFETY: the caller's promise.
    unsafe { (data as *mut T).as_mut() }
}

/// [`guarded`], on the object a callback is for (a reference to it); `safe` too when
/// there is none.
pub(crate) fn on<O, R>(
    entry: &'static str,
    object: Option<O>,
    safe: R,
    f: impl FnOnce(O) -> R,
) -> R {
    match object {
        Some(o) => guarded(entry, safe, || f(o)),
        None => safe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::exports;

    /// The plugin's sources with functions OBS calls.
    const SOURCES: [(&str, &str); 7] = [
        ("lib.rs", include_str!("lib.rs")),
        ("output.rs", include_str!("output.rs")),
        ("panel.rs", include_str!("panel.rs")),
        ("routed.rs", include_str!("routed.rs")),
        ("source.rs", include_str!("source.rs")),
        ("properties.rs", include_str!("source/properties.rs")),
        ("tally.rs", include_str!("source/tally.rs")),
    ];

    /// Those with nothing in them that can panic: a constant, or one pointer kept or read.
    const PLAIN: [&str; 8] = [
        "obs_module_set_pointer",
        "obs_current_module",
        "obs_module_ver",
        "obs_module_name",
        "obs_module_description",
        "get_name",
        "get_name_gpu",
        "output_update",
    ];

    /// Every function OBS calls goes through the guard, but the plain ones.
    #[test]
    fn every_entry_point_is_guarded() {
        let mut seen = 0;
        for (file, text) in SOURCES {
            for part in text.split("extern \"C\" fn ").skip(1) {
                let name = part.split('(').next().unwrap_or_default();
                let body: String = part
                    .split("\n}")
                    .next()
                    .unwrap_or_default()
                    .split_whitespace()
                    .collect();
                seen += 1;
                assert!(
                    PLAIN.contains(&name) || body.contains("guarded(\"") || body.contains("on(\""),
                    "{file}: {name} is not guarded"
                );
            }
        }
        assert!(seen > 30, "only {seen} entry points found");
    }

    /// The names the Windows loader looks up are functions this plugin has.
    #[test]
    fn the_loaders_names_are_the_plugins() {
        for name in exports::ALL {
            let name = name.to_str().expect("plain ASCII");
            assert!(
                include_str!("lib.rs").contains(&format!("pub extern \"C\" fn {name}(")),
                "{name}"
            );
        }
    }

    /// The Windows loader (built on Windows only, so read here) has each function it passes
    /// on, exported under OBS's name for it, and its calls into the plugin guarded.
    #[test]
    fn the_loaders_exports_are_guarded() {
        let loader = include_str!("../../idn-obs-loader/src/lib.rs");
        for name in exports::ALL {
            let name = name.to_str().expect("plain ASCII");
            let start = format!("#[unsafe(no_mangle)]\npub extern \"C\" fn {name}(");
            let body = loader.split(start.as_str()).nth(1);
            let body = body.unwrap_or_else(|| panic!("the loader exports no {name}"));
            let body = body.split("\n}").next().unwrap_or_default();
            assert!(body.contains(&format!("guarded(\"{name}\"")), "{name}");
        }
        // The others keep a pointer or give a constant: they don't call the plugin.
        for part in loader.split("pub extern \"C\" fn ").skip(1) {
            let body = part.split("\n}").next().unwrap_or_default();
            assert!(
                !body.contains("plugin()") || body.contains("guarded(\""),
                "{body}"
            );
        }
    }

    /// No object (its `create` failed): the safe answer. With one, a panic gives it too.
    #[test]
    fn a_missing_object_and_a_panic_give_the_safe_answer() {
        // SAFETY: null, which `object` takes.
        let none = unsafe { object::<u32>(std::ptr::null_mut()) };
        assert_eq!(on("test: none", none, 3, |n| *n), 3);
        let mut n = 5u32;
        let data = (&raw mut n).cast::<c_void>();
        // SAFETY: a live u32, borrowed by one call after the other.
        let one = unsafe { object_mut::<u32>(data) };
        on("test: change", one, (), |n| *n += 1);
        // SAFETY: as above.
        let six = unsafe { object::<u32>(data) };
        assert_eq!(on("test: value", six, 0, |n| *n), 6);
        assert_eq!(on("test: fault", six, 9, |_| panic!("a fault")), 9);
    }
}
