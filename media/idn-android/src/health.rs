//! The device's health as the site sees a machine's (idn-node.md §N.47.1): CPU, memory,
//! uptime and the temperatures Android's thermal zones give, named from the one list in
//! `idn_open_protocol::node::report::health` that the Node uses too.

use idn_common::machine::CpuUse;
use serde_json::{Value, json};
use std::path::Path;

/// One reading: its name and value.
pub type Reading = (String, Value);

pub use idn_open_protocol::node::report::health::{
    CPU_PERCENT, MEMORY_AVAILABLE, MEMORY_TOTAL, UPTIME, temperature as temperature_name,
};

/// The readings now. `cpu` is kept between calls (for the percentage over the interval).
pub fn read(cpu: &mut CpuUse) -> Vec<Reading> {
    let mut out = Vec::new();
    if let Some(pct) = cpu.percent() {
        out.push((CPU_PERCENT.into(), json!((pct * 10.0).round() / 10.0)));
    }
    if let Some((total, avail)) = idn_common::machine::memory() {
        out.push((MEMORY_AVAILABLE.into(), json!(avail)));
        out.push((MEMORY_TOTAL.into(), json!(total)));
    }
    out.push((UPTIME.into(), json!(crate::clock::uptime_s())));
    for (zone, c) in thermal(Path::new("/sys/class/thermal")) {
        out.push((temperature_name(&zone), json!(c)));
    }
    out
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
        let mut cpu = CpuUse::new();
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
