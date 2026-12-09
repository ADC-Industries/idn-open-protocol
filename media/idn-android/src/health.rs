//! The device's health as the site sees a machine's (idn-node.md §N.47.1): CPU, memory,
//! uptime and the temperatures Android's thermal zones give, named as the Node names its
//! own (`health/...`, idn-node's `link/health.rs`; the test below holds them to it).

use serde_json::{Value, json};
use std::path::Path;

/// One reading: its name and value.
pub type Reading = (String, Value);

/// The CPU in use over the interval, in percent (the Node's name).
pub const CPU_PERCENT: &str = "health/cpu/percent";
/// Memory available, in bytes (the Node's name).
pub const MEMORY_AVAILABLE: &str = "health/memory/available_bytes";
/// Memory in all, in bytes (the Node's name).
pub const MEMORY_TOTAL: &str = "health/memory/total_bytes";
/// Seconds since the device started (the Node's name).
pub const UPTIME: &str = "health/uptime_s";

/// A temperature's name, as the Node names its sensors': `health/temperature/<label>_c`,
/// the label lower case with anything but letters and digits as `_`.
pub fn temperature_name(label: &str) -> String {
    let label: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("health/temperature/{label}_c")
}

/// The readings now. `cpu` holds the last `/proc/stat` totals between calls (for the
/// percentage over the interval).
pub fn read(cpu: &mut Option<(u64, u64)>) -> Vec<Reading> {
    let mut out = Vec::new();
    if let Some((busy, total)) = proc_stat()
        && let Some((b0, t0)) = cpu.replace((busy, total))
        && total > t0
    {
        let pct = (busy.saturating_sub(b0)) as f64 * 100.0 / (total - t0) as f64;
        out.push((CPU_PERCENT.into(), json!((pct * 10.0).round() / 10.0)));
    }
    if let Some((avail, total)) = meminfo() {
        out.push((MEMORY_AVAILABLE.into(), json!(avail)));
        out.push((MEMORY_TOTAL.into(), json!(total)));
    }
    out.push((UPTIME.into(), json!(crate::clock::uptime_s())));
    for (zone, c) in thermal(Path::new("/sys/class/thermal")) {
        out.push((temperature_name(&zone), json!(c)));
    }
    out
}

/// Busy and total jiffies from the first line of `/proc/stat`.
fn proc_stat() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    parse_stat(s.lines().next()?)
}

fn parse_stat(line: &str) -> Option<(u64, u64)> {
    let mut it = line.split_whitespace();
    if it.next()? != "cpu" {
        return None;
    }
    let v: Vec<u64> = it.filter_map(|x| x.parse().ok()).collect();
    if v.len() < 4 {
        return None;
    }
    let total: u64 = v.iter().sum();
    // Idle and I/O wait are not busy.
    let idle = v[3] + v.get(4).copied().unwrap_or(0);
    Some((total - idle, total))
}

/// Available and total memory, in bytes.
fn meminfo() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo(&s)
}

fn parse_meminfo(s: &str) -> Option<(u64, u64)> {
    let kb = |key: &str| -> Option<u64> {
        s.lines()
            .find(|l| l.starts_with(key))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()
    };
    Some((kb("MemAvailable:")? * 1024, kb("MemTotal:")? * 1024))
}

/// Each thermal zone's type (as the kernel names it) and temperature in °C (zones report
/// millidegrees; a few old kernels whole degrees). Zones Android hides from apps are left
/// out.
fn thermal(dir: &Path) -> Vec<(String, f64)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, f64)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("thermal_zone"))
        .filter_map(|e| {
            let p = e.path();
            let raw: f64 = std::fs::read_to_string(p.join("temp"))
                .ok()?
                .trim()
                .parse()
                .ok()?;
            let kind = std::fs::read_to_string(p.join("type"))
                .map(|t| t.trim().to_owned())
                .unwrap_or_else(|_| e.file_name().to_string_lossy().into_owned());
            let c = if raw.abs() > 1000.0 {
                raw / 1000.0
            } else {
                raw
            };
            Some((kind, (c * 10.0).round() / 10.0))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_and_memory_lines_are_read() {
        assert_eq!(
            parse_stat("cpu  100 0 50 800 50 0 0 0 0 0"),
            Some((150, 1000))
        );
        assert_eq!(parse_stat("intr 1 2 3"), None);
        let m = "MemTotal:        2000000 kB\nMemFree: 1 kB\nMemAvailable:    500000 kB\n";
        assert_eq!(parse_meminfo(m), Some((512_000_000, 2_048_000_000)));
    }

    #[test]
    fn thermal_zones_are_named_by_their_type_in_degrees() {
        let d = std::env::temp_dir().join(format!("idn-thermal-{}", std::process::id()));
        for (z, t, v) in [
            ("thermal_zone0", "soc-thermal", "51234"),
            ("thermal_zone1", "ddr", "47"),
        ] {
            std::fs::create_dir_all(d.join(z)).unwrap();
            std::fs::write(d.join(z).join("type"), t).unwrap();
            std::fs::write(d.join(z).join("temp"), v).unwrap();
        }
        assert_eq!(
            thermal(&d),
            [("ddr".to_owned(), 47.0), ("soc-thermal".to_owned(), 51.2)]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_names_are_the_nodes() {
        // As idn-node's `link/health.rs` sends them (and idn-node.md §N.47.1 lists them).
        assert_eq!(CPU_PERCENT, "health/cpu/percent");
        assert_eq!(MEMORY_AVAILABLE, "health/memory/available_bytes");
        assert_eq!(MEMORY_TOTAL, "health/memory/total_bytes");
        assert_eq!(UPTIME, "health/uptime_s");
        assert_eq!(
            temperature_name("soc-thermal"),
            "health/temperature/soc_thermal_c"
        );
        let mut cpu = None;
        read(&mut cpu);
        for (name, _) in read(&mut cpu) {
            assert!(
                [CPU_PERCENT, MEMORY_AVAILABLE, MEMORY_TOTAL, UPTIME].contains(&name.as_str())
                    || (name.starts_with("health/temperature/") && name.ends_with("_c")),
                "{name}"
            );
        }
    }
}
