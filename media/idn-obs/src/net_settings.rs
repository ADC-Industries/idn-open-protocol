//! The four network settings the sources and the outputs share: whether the IDN Node's
//! site identity is used, the site passphrase, the Discovery Server and the site trust
//! directory. Their names, defaults, rows and reading are here once, so the two pages
//! can't drift apart.

use crate::{ffi, setting_opt};
use std::ffi::CStr;

const S_PASSPHRASE: &CStr = c"passphrase";
const S_SERVER: &CStr = c"server";
const S_TRUST_DIR: &CStr = c"trust_dir";
const S_USE_NODE: &CStr = c"use_node";

/// The settings as read, for [`crate::net_config`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct NetSettings {
    /// Encryption and identity from the machine's IDN Node.
    pub use_node: bool,
    pub passphrase: Option<String>,
    pub server: Option<String>,
    pub trust_dir: Option<String>,
}

/// Their defaults: the IDN Node used, the fields empty.
///
/// # Safety
/// `settings` is OBS's, live for the call.
pub(crate) unsafe fn defaults(settings: *mut ffi::obs_data_t) {
    // SAFETY: the caller's settings; a NUL-ended name.
    unsafe { ffi::obs_data_set_default_bool(settings, S_USE_NODE.as_ptr(), true) };
}

/// Their rows on a properties page; `passphrase` labels the passphrase's row (what it
/// encrypts with).
///
/// # Safety
/// `props` is OBS's, live for the call.
pub(crate) unsafe fn add_properties(props: *mut ffi::obs_properties_t, passphrase: &CStr) {
    // SAFETY: the caller's properties; NUL-ended names and labels that outlive the call.
    unsafe {
        ffi::obs_properties_add_bool(
            props,
            S_USE_NODE.as_ptr(),
            c"Use the IDN Node (this machine's site identity; the fields below apply when off or with no Node running)".as_ptr(),
        );
        ffi::obs_properties_add_text(
            props,
            S_PASSPHRASE.as_ptr(),
            passphrase.as_ptr(),
            ffi::obs_text_type_OBS_TEXT_PASSWORD,
        );
        ffi::obs_properties_add_text(
            props,
            S_SERVER.as_ptr(),
            c"Discovery Server (host[:port])".as_ptr(),
            ffi::obs_text_type_OBS_TEXT_DEFAULT,
        );
        ffi::obs_properties_add_text(
            props,
            S_TRUST_DIR.as_ptr(),
            c"Site trust directory (enrols this OBS with the authority)".as_ptr(),
            ffi::obs_text_type_OBS_TEXT_DEFAULT,
        );
    }
}

/// Their values in `settings`.
///
/// # Safety
/// `settings` is OBS's, live for the call.
pub(crate) unsafe fn read(settings: *mut ffi::obs_data_t) -> NetSettings {
    // SAFETY: the caller's settings; NUL-ended names.
    unsafe {
        NetSettings {
            use_node: ffi::obs_data_get_bool(settings, S_USE_NODE.as_ptr()),
            passphrase: setting_opt(settings, S_PASSPHRASE),
            server: setting_opt(settings, S_SERVER),
            trust_dir: setting_opt(settings, S_TRUST_DIR),
        }
    }
}
