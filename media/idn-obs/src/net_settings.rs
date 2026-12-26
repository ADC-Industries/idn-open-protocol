//! The rows of the four network settings the sources and the outputs share (the kit's
//! `NetSettings`): whether the IDN Node's site identity is used, the site passphrase, the
//! Discovery Server and the site trust directory, here once so the two pages can't drift
//! apart.

use crate::ffi;
use idn_plugin_kit::keys;
use std::ffi::CStr;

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
            keys::USE_NODE.as_ptr(),
            c"Use the IDN Node (this machine's site identity; the fields below apply when off, or, if filled in, with no Node running)".as_ptr(),
        );
        ffi::obs_properties_add_text(
            props,
            keys::PASSPHRASE.as_ptr(),
            passphrase.as_ptr(),
            ffi::obs_text_type_OBS_TEXT_PASSWORD,
        );
        ffi::obs_properties_add_text(
            props,
            keys::SERVER.as_ptr(),
            c"Discovery Server (host[:port])".as_ptr(),
            ffi::obs_text_type_OBS_TEXT_DEFAULT,
        );
        ffi::obs_properties_add_text(
            props,
            keys::TRUST_DIR.as_ptr(),
            c"Site trust directory (enrols this OBS with the authority)".as_ptr(),
            ffi::obs_text_type_OBS_TEXT_DEFAULT,
        );
    }
}
