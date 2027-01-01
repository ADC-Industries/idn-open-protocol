//! The camera's class id and name, from the build's environment (`IDN_CAMERA_CLSID`,
//! `IDN_CAMERA_NAME`; without them IDN's own): checked here, so a wrong one fails the build
//! and not the camera, and written as constants for `src/lib.rs`.

#[path = "src/settings.rs"]
mod settings;

/// A setting's value; `None` where it isn't set.
fn setting(name: &str) -> Option<String> {
    println!("cargo:rerun-if-env-changed={name}");
    match std::env::var(name) {
        Ok(v) => Some(v),
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => refuse(name, &e.to_string()),
    }
}

/// Ends the build, saying which setting is wrong and why.
fn refuse(name: &str, why: &str) -> ! {
    eprintln!("error: {name}: {why}");
    std::process::exit(1)
}

fn main() {
    let clsid = setting("IDN_CAMERA_CLSID").map_or(settings::DEFAULT_CLSID, |v| {
        settings::parse_guid(&v).unwrap_or_else(|e| refuse("IDN_CAMERA_CLSID", &e))
    });
    let name = setting("IDN_CAMERA_NAME").unwrap_or_else(|| settings::DEFAULT_NAME.to_owned());
    if let Err(e) = settings::check_name(&name) {
        refuse("IDN_CAMERA_NAME", &e);
    }
    if clsid == settings::DEFAULT_CLSID && name != settings::DEFAULT_NAME {
        println!(
            "cargo:warning=IDN_CAMERA_NAME without a class id of your own (IDN_CAMERA_CLSID): the camera shares IDN's registration with every other product that does so"
        );
    }
    let out = std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR");
    let text = format!(
        "pub const CLSID_TEXT: &str = {:?};\npub const CLSID_U128: u128 = {clsid:#034x};\npub const CAMERA_NAME: &str = {name:?};\n",
        settings::format_guid(clsid)
    );
    std::fs::write(std::path::Path::new(&out).join("camera.rs"), text)
        .expect("the build's own folder can be written");
}
