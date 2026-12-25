//! What an application changes when it ships this plugin under its own name: what OBS
//! lists it as, the ids its sources and output are saved under in scene collections (two
//! plugins with the same ids can't both load), and what OBS shows for them. The library
//! file's name is the crate's (`[lib]` in `Cargo.toml`, and the Windows loader's
//! `BUILDS`).
//!
//! The Windows loader (`media/idn-obs-loader`) compiles this same file, so the two can't
//! differ. Only the standard library here.

use std::ffi::CStr;

/// OBS's list of modules.
pub const MODULE_NAME: &CStr = c"IDN Open Protocol";
pub const MODULE_DESCRIPTION: &CStr =
    c"IDN sources and outputs (NDI-Compatible network video) on the IDN Open Protocol";
/// The source: its id and its name in OBS's list of sources.
pub const SOURCE_ID: &CStr = c"idn_source";
pub const SOURCE_NAME: &CStr = c"IDN Source";
/// The source drawn from GPU textures (§E.27).
pub const SOURCE_GPU_ID: &CStr = c"idn_source_gpu";
pub const SOURCE_GPU_NAME: &CStr = c"IDN Source (GPU)";
/// The routed receiver.
pub const ROUTED_ID: &CStr = c"idn_routed_audio";
pub const ROUTED_NAME: &CStr = c"IDN Routed Audio";
/// The output, and the names of the program and preview outputs (`panel.rs`).
pub const OUTPUT_ID: &CStr = c"idn_output";
pub const OUTPUT_NAME: &CStr = c"IDN Output";
pub const PREVIEW_OUTPUT_NAME: &CStr = c"IDN Preview";
/// The program and preview outputs' settings file in the plugin's OBS configuration.
pub const CONFIG_FILE: &CStr = c"idn-output.json";
/// The plugin's lines in OBS's log: a prefix, then the line (one `%s`, nothing else
/// with a `%`).
pub const LOG_FORMAT: &CStr = c"[idn-obs] %s";
/// The host's short name in names and log lines ("OBS Camera 1"), and the program's
/// name the IDN Node is told.
pub const HOST_NAME: &str = "OBS";
pub const APP_NAME: &str = "OBS Studio";

/// The module functions the Windows loader looks up in the plugin and passes OBS's calls
/// on to (they are in `lib.rs`).
pub mod exports {
    use std::ffi::CStr;

    pub const SET_POINTER: &CStr = c"obs_module_set_pointer";
    pub const VER: &CStr = c"obs_module_ver";
    pub const LOAD: &CStr = c"obs_module_load";
    pub const POST_LOAD: &CStr = c"obs_module_post_load";
    pub const UNLOAD: &CStr = c"obs_module_unload";
    pub const ALL: [&CStr; 5] = [SET_POINTER, VER, LOAD, POST_LOAD, UNLOAD];
}
