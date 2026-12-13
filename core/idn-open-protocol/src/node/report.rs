//! A machine's report to its Site Manager on the trust connection (idn-node.md §N.11.2):
//! `<idn_node_report …>`, written by the IDN Node and by the Android display, read by the
//! site authority and the Site Manager. The parts every sender and reader shares are typed
//! here, so their names are written once: the report's own attributes ([`Head`]), what
//! machine it is ([`Machine`]) and its health values ([`HealthValue`], idn-node.md
//! §N.47.1). A sender adds its own parts (settings groups, services, audio) as children.

use crate::xml::Element;

/// The report's element name.
pub const ELEMENT: &str = "idn_node_report";

/// The report's format (`v`).
pub const FORMAT: &str = "1";

/// The report's own attributes: who and what is reporting.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Head {
    /// The build line (`idn_open_protocol::build_line()`).
    pub build: String,
    /// Its IDN version (`0.4.9`).
    pub version: String,
    /// Seconds since the reporting program started.
    pub uptime_s: u64,
    /// The machine's name on the site.
    pub name: String,
    /// Its host name.
    pub host: String,
    /// Its trust state (`enrolled`, `waiting`, …).
    pub state: String,
    /// Its Node's API port on the LAN; 0: none.
    pub lan_port: u16,
    /// What it is when it isn't a desktop's IDN Node (`android`); empty: a Node.
    pub platform: String,
    /// The machine's CPU use, % of all its cores, when known.
    pub cpu_percent: Option<f64>,
    /// The machine's GPU use, %, when known.
    pub gpu_percent: Option<f64>,
}

impl Head {
    /// The report's element with these attributes and no children (a sender adds its
    /// own). An unknown load is empty ([`with_load`]); an empty platform is left out.
    pub fn element(&self) -> Element {
        let mut e = Element::new(ELEMENT)
            .with_attr("v", FORMAT)
            .with_attr("build", &self.build)
            .with_attr("version", &self.version)
            .with_attr("uptime_s", &self.uptime_s.to_string())
            .with_attr("name", &self.name)
            .with_attr("host", &self.host)
            .with_attr("state", &self.state)
            .with_attr("lan_port", &self.lan_port.to_string());
        if !self.platform.is_empty() {
            e = e.with_attr("platform", &self.platform);
        }
        with_load(e, self.cpu_percent, self.gpu_percent)
    }

    /// A report's head; `None` when `e` isn't a report. What a sender left out is empty,
    /// 0 or `None`.
    pub fn read(e: &Element) -> Option<Head> {
        if e.name != ELEMENT {
            return None;
        }
        let s = |k: &str| e.attr(k).unwrap_or("").to_owned();
        let pct = |k: &str| e.attr(k).and_then(|v| v.trim().parse::<f64>().ok());
        Some(Head {
            build: s("build"),
            version: s("version"),
            uptime_s: e.attr("uptime_s").and_then(|v| v.parse().ok()).unwrap_or(0),
            name: s("name"),
            host: s("host"),
            state: s("state"),
            lan_port: e.attr("lan_port").and_then(|v| v.parse().ok()).unwrap_or(0),
            platform: s("platform"),
            cpu_percent: pct("cpu_percent"),
            gpu_percent: pct("gpu_percent"),
        })
    }
}

/// `e` (a report) with the machine's load as it is sent (`cpu_percent`, `gpu_percent`,
/// whole percents; empty when not known). Set again when the attributes are there.
pub fn with_load(mut e: Element, cpu: Option<f64>, gpu: Option<f64>) -> Element {
    for (k, v) in [("cpu_percent", cpu), ("gpu_percent", gpu)] {
        let text = v.map_or(String::new(), |p| format!("{p:.0}"));
        e.attrs.retain(|(a, _)| a != k);
        e = e.with_attr(k, &text);
    }
    e
}

/// What machine it is (`<machine cpu cpus os os_version kernel boot_time mem_total
/// mem_free><gpu name/>…</machine>`): what the system doesn't say is empty or `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Machine {
    /// The CPU's model name.
    pub cpu: String,
    /// Logical CPUs.
    pub cpus: Option<u32>,
    /// Its GPUs' adapter names.
    pub gpus: Vec<String>,
    /// The operating system.
    pub os: String,
    /// Its version.
    pub os_version: String,
    /// The kernel's release, or Windows' build.
    pub kernel: String,
    /// When the machine started (seconds since 1970).
    pub boot_time: Option<u64>,
    /// Its memory, bytes.
    pub mem_total: Option<u64>,
    /// Its memory available now, bytes.
    pub mem_free: Option<u64>,
}

impl Machine {
    /// The `machine` element: what isn't known left out, each GPU once in the order given.
    pub fn element(&self) -> Element {
        let mut e = Element::new("machine");
        let num = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_default();
        for (k, v) in [
            ("cpu", self.cpu.clone()),
            ("cpus", num(self.cpus.map(u64::from))),
            ("os", self.os.clone()),
            ("os_version", self.os_version.clone()),
            ("kernel", self.kernel.clone()),
            ("boot_time", num(self.boot_time)),
            ("mem_total", num(self.mem_total)),
            ("mem_free", num(self.mem_free)),
        ] {
            if !v.is_empty() {
                e = e.with_attr(k, &v);
            }
        }
        for g in &self.gpus {
            e = e.with_child(Element::new("gpu").with_attr("name", g));
        }
        e
    }

    /// The report's `machine` element read; `None` when it has none.
    pub fn read(report: &Element) -> Option<Machine> {
        let m = report.child("machine")?;
        let s = |k: &str| m.attr(k).unwrap_or("").to_owned();
        let n = |k: &str| m.attr(k).and_then(|v| v.parse::<u64>().ok());
        Some(Machine {
            cpu: s("cpu"),
            cpus: m.attr("cpus").and_then(|v| v.parse().ok()),
            gpus: m
                .children_named("gpu")
                .filter_map(|g| g.attr("name").filter(|v| !v.is_empty()).map(str::to_owned))
                .collect(),
            os: s("os"),
            os_version: s("os_version"),
            kernel: s("kernel"),
            boot_time: n("boot_time"),
            mem_total: n("mem_total"),
            mem_free: n("mem_free"),
        })
    }
}

/// One health value (idn-node.md §N.47.1) as the report carries it: its name
/// (`health/cpu/percent`), its value and when it was read (ms since 1970).
#[derive(Debug, Clone, PartialEq)]
pub struct HealthValue {
    /// Its name.
    pub name: String,
    /// Its value.
    pub value: serde_json::Value,
    /// When it was read, ms since 1970.
    pub time_ms: i64,
}

/// The health value names (idn-node.md §N.47.1), one list for every sender (the Node,
/// Android) and reader.
pub mod health {
    /// The CPU in use over the interval, in percent.
    pub const CPU_PERCENT: &str = "health/cpu/percent";
    /// Memory available, in bytes.
    pub const MEMORY_AVAILABLE: &str = "health/memory/available_bytes";
    /// Memory in all, in bytes.
    pub const MEMORY_TOTAL: &str = "health/memory/total_bytes";
    /// Swap in use, in bytes.
    pub const SWAP_USED: &str = "health/swap/used_bytes";
    /// Seconds since the machine started.
    pub const UPTIME: &str = "health/uptime_s";
    /// When the machine started, ms since 1970.
    pub const BOOT_MS: &str = "health/boot_ms";
    /// The sender's own memory, in bytes.
    pub const SELF_MEMORY: &str = "health/self/memory_bytes";
    /// The sender's own CPU, in percent of one core.
    pub const SELF_CPU_PERCENT: &str = "health/self/cpu_percent";

    /// A sensor or zone label as a name part: lower case, anything but letters and digits
    /// as `_`.
    pub fn label(label: &str) -> String {
        label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect()
    }

    /// A temperature: `health/temperature/<label>_c` (label as [`label`] makes it).
    pub fn temperature(sensor: &str) -> String {
        format!("health/temperature/{}_c", label(sensor))
    }

    /// A volume's free bytes: `health/disk/<volume>/free_bytes`.
    pub fn disk_free(volume: &str) -> String {
        format!("health/disk/{volume}/free_bytes")
    }

    /// A volume's size: `health/disk/<volume>/total_bytes`.
    pub fn disk_total(volume: &str) -> String {
        format!("health/disk/{volume}/total_bytes")
    }

    /// Whether a watched process runs: `health/process/<level>/running` (`level` already
    /// made safe as a topic level).
    pub fn process_running(level: &str) -> String {
        format!("health/process/{level}/running")
    }
}

/// The report's `health` element (`<health><value name value time_ms/>…</health>`,
/// `value` its JSON); `None` for no values (the element is left out).
pub fn health_element<'a>(values: impl IntoIterator<Item = &'a HealthValue>) -> Option<Element> {
    let e = values.into_iter().fold(Element::new("health"), |e, v| {
        e.with_child(
            Element::new("value")
                .with_attr("name", &v.name)
                .with_attr("value", &v.value.to_string())
                .with_attr("time_ms", &v.time_ms.to_string()),
        )
    });
    (!e.children.is_empty()).then_some(e)
}

/// The report's health values; a value that isn't JSON is null, a value with no name
/// left out.
pub fn health_values(report: &Element) -> Vec<HealthValue> {
    report
        .child("health")
        .into_iter()
        .flat_map(|h| h.children_named("value"))
        .filter_map(|v| {
            Some(HealthValue {
                name: v.attr("name").filter(|n| !n.is_empty())?.to_owned(),
                value: v
                    .attr("value")
                    .and_then(|t| serde_json::from_str(t).ok())
                    .unwrap_or(serde_json::Value::Null),
                time_ms: v.attr("time_ms").and_then(|t| t.parse().ok()).unwrap_or(0),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a sender writes, a reader reads back: the head, the machine and the health
    /// values, through the XML text.
    #[test]
    fn a_report_written_and_read_back() {
        let head = Head {
            build: "Build abc (2026-12-08)".into(),
            version: "0.4.9".into(),
            uptime_s: 61,
            name: "Lobby".into(),
            host: "lobby-pc".into(),
            state: "enrolled".into(),
            lan_port: 29201,
            platform: "android".into(),
            cpu_percent: Some(12.0),
            gpu_percent: None,
        };
        let machine = Machine {
            cpu: "AMD Ryzen 7".into(),
            cpus: Some(16),
            gpus: vec!["Radeon 780M".into()],
            os: "Ubuntu".into(),
            os_version: "24.04".into(),
            kernel: "6.8.0".into(),
            boot_time: Some(1_790_000_000),
            mem_total: Some(32 << 30),
            mem_free: None,
        };
        let health = [
            HealthValue {
                name: health::CPU_PERCENT.into(),
                value: serde_json::json!(12.5),
                time_ms: 2000,
            },
            HealthValue {
                name: health::temperature("CPU"),
                value: serde_json::json!(55),
                time_ms: 2000,
            },
        ];
        let e = head
            .element()
            .with_child(machine.element())
            .with_child(health_element(&health).unwrap());
        let back = crate::xml::parse(&e.to_xml()).unwrap();
        assert_eq!(Head::read(&back), Some(head));
        assert_eq!(Machine::read(&back), Some(machine));
        assert_eq!(health_values(&back), health);
        assert!(health_element(&[]).is_none(), "no values: no element");
        assert!(Head::read(&Element::new("other")).is_none());
        // A sender that leaves the load and the platform out.
        let bare = Element::new(ELEMENT).with_attr("name", "X");
        let h = Head::read(&bare).unwrap();
        assert_eq!(
            (h.cpu_percent, h.platform.as_str(), h.lan_port),
            (None, "", 0)
        );
        assert!(Machine::read(&bare).is_none());
        // The load set again, not twice.
        let twice = with_load(with_load(bare, Some(3.4), None), Some(7.6), Some(1.0));
        assert_eq!(twice.attr("cpu_percent"), Some("8"));
        assert_eq!(
            twice
                .attrs
                .iter()
                .filter(|(k, _)| k == "cpu_percent")
                .count(),
            1
        );
    }
}
