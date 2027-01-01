//! IDN Camera (spec/extensions/idn-display.md §D.5): a switcher output (or any source) as a
//! webcam on Windows 11, through Media Foundation's virtual cameras. `idn-display
//! --virtual-camera` creates the camera while it runs; Windows' Frame Server then loads the
//! media source (`idn-camera-source`, `idn_camera.dll`), which shows what `idn-display`
//! writes to the shared memory ([`shm`]). What both sides share is here.
//!
//! A product that builds IDN gives its camera a class id and a name of its own with the build
//! settings `IDN_CAMERA_CLSID` and `IDN_CAMERA_NAME` ([`settings`],
//! docs/WINDOWS-COMPONENTS.md section 8).

pub mod settings;
pub mod shm;

/// What this build was set to (`build.rs`).
mod built {
    include!(concat!(env!("OUT_DIR"), "/camera.rs"));
}

/// The camera's media source's COM class (`idn_camera.dll`), as the registry has it:
/// `{6EB55C36-2402-46E0-89C1-D28956A21F23}`, or the build's `IDN_CAMERA_CLSID`.
pub const CLSID_TEXT: &str = built::CLSID_TEXT;
/// The same, as a number.
pub const CLSID_U128: u128 = built::CLSID_U128;
/// The camera's name, as apps list it, and its class's description in the registry:
/// "IDN Camera", or the build's `IDN_CAMERA_NAME`.
pub const CAMERA_NAME: &str = built::CAMERA_NAME;

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever this build was set to: the id's two forms are one id, and the name is one
    /// a camera may have.
    #[test]
    fn the_builds_settings_agree() {
        assert_eq!(settings::parse_guid(CLSID_TEXT), Ok(CLSID_U128));
        assert_eq!(settings::format_guid(CLSID_U128), CLSID_TEXT);
        assert_eq!(settings::check_name(CAMERA_NAME), Ok(()));
    }
}
