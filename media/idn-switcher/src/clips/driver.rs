//! Which graphics driver this machine has now: what was learned of files and of the driver
//! itself holds for that one only.

use std::path::Path;
use std::time::UNIX_EPOCH;

/// The kernel's modules that say their version.
const MODULES: [&str; 5] = ["nvidia", "amdgpu", "i915", "xe", "nouveau"];
/// Where the drivers' own libraries are: an update changes the folder's time.
const FOLDERS: [&str; 4] = [
    "/usr/lib/x86_64-linux-gnu/dri",
    "/usr/lib/aarch64-linux-gnu/dri",
    "/usr/lib64/dri",
    "/usr/lib/dri",
];
/// The same on Windows, in the system's folder.
const STORE: &str = "System32/DriverStore/FileRepository";

/// The driver, told from another by any change of this text.
pub(super) fn now() -> String {
    let mut all = Vec::new();
    let text = |p: &str| std::fs::read_to_string(p).ok();
    all.extend(text("/proc/sys/kernel/osrelease"));
    for m in MODULES {
        for says in ["version", "srcversion"] {
            all.extend(text(&format!("/sys/module/{m}/{says}")));
        }
    }
    all.extend(FOLDERS.iter().filter_map(|f| changed(Path::new(f))));
    if let Some(root) = std::env::var_os("SystemRoot") {
        all.extend(changed(&Path::new(&root).join(STORE)));
    }
    all.iter().map(|t| t.trim()).collect::<Vec<_>>().join(" ")
}

/// When the folder `f` was last changed.
fn changed(f: &Path) -> Option<String> {
    let at = f.metadata().ok()?.modified().ok()?;
    let at = at.duration_since(UNIX_EPOCH).ok()?;
    Some(at.as_nanos().to_string())
}

#[cfg(test)]
mod tests {
    /// The same driver reads the same.
    #[test]
    fn it_stays_what_it_is() {
        assert_eq!(super::now(), super::now());
    }
}
