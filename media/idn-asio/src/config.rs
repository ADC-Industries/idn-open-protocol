//! The driver's settings: `asio.json`, for each instance.

use serde_json::Value;

/// The driver's settings (`asio.json` in the IDN state folder; all optional).
#[derive(Debug, Clone)]
pub struct Config {
    /// The name on the network (default: the program's, `Reaper`).
    pub name: String,
    pub inputs: u16,
    pub outputs: u16,
    /// The inputs' delay, ms, where it was set by hand; else what the program is told of
    /// beside its buffer until something plays.
    pub latency_ms: u32,
    /// Whether that figure was set by hand. The inputs' delay is then exactly it (0: the
    /// lowest there can be); else it is found.
    pub latency_by_hand: bool,
}

/// The driver's own instance (its registration's name): the one hosts without instances
/// load, set by `asio.json`'s top level.
pub const DEFAULT_INSTANCE: &str = "IDN";

impl Config {
    /// From `dir/asio.json` if there is one; defaults (16 × 16, 10 ms) otherwise.
    pub fn load(dir: Option<&std::path::Path>, program: &str) -> Config {
        Config::load_instance(dir, program, DEFAULT_INSTANCE)
    }

    /// Instance `instance`'s (a cwASIO host's registration name, §A.6): the default
    /// instance from `asio.json`'s top level; another from `instances.NAME`, what it
    /// leaves out from the top level, and named on the network `PROGRAM INSTANCE` (two
    /// instances in one program are two sources, not one name twice). `asio.json` is
    /// written by hand, never by a program: a damaged one is logged (its name, line and
    /// column) and left where it is for the person to mend; the defaults then.
    pub fn load_instance(dir: Option<&std::path::Path>, program: &str, instance: &str) -> Config {
        let v: Value =
            match dir.map(|d| idn_common::fsutil::load_json_readonly(&d.join("asio.json"))) {
                Some(Ok(Some(v))) => v,
                Some(Err(e)) => {
                    idn_open_protocol::log::log(&format!("idn-asio: {e}; the defaults used"));
                    Value::Null
                }
                _ => Value::Null,
            };
        // (`instances.IDN` counts too, over the top level.)
        let own = &v["instances"][instance];
        let n = |k: &str, d: u64, max: u64| {
            own[k]
                .as_u64()
                .or_else(|| v[k].as_u64())
                .unwrap_or(d)
                .clamp(0, max)
        };
        let named = |x: &Value| {
            x.as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
        };
        let name = named(&own["name"]).unwrap_or_else(|| {
            if instance == DEFAULT_INSTANCE {
                named(&v["name"]).unwrap_or_else(|| program.to_owned())
            } else {
                format!("{program} {instance}")
            }
        });
        Config {
            name,
            inputs: n("inputs", 16, 64) as u16,
            outputs: n("outputs", 16, 64) as u16,
            latency_ms: n("latency_ms", 10, 500) as u32,
            latency_by_hand: [own, &v].iter().any(|x| x["latency_ms"].is_u64()),
        }
    }
}
