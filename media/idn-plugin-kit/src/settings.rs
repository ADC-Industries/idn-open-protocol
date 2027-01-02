//! The settings of a source, an output and a routed receiver: their keys, their
//! defaults and their reading from the host's saved settings ([`SettingsRead`]). The
//! host's properties page shows them under these keys; nothing here knows how.

use std::ffi::CStr;

/// The settings' keys, NUL-ended for C hosts. Sources, outputs and routed receivers share
/// the network ones and the video threads.
pub mod keys {
    use std::ffi::CStr;

    /// A source: the source picked from the list ([`crate::find_sources`]).
    pub const SOURCE: &CStr = c"source";
    /// A source: a typed-in address (wins over the picked source).
    pub const ADDRESS: &CStr = c"address";
    pub const LOW_BANDWIDTH: &CStr = c"low_bandwidth";
    /// A source's, or a routed receiver's, receiver name.
    pub const RECEIVER: &CStr = c"receiver_name";
    /// A source: a name the Discovery Server doesn't have looked for on the local network
    /// (mDNS) too.
    pub const MDNS_FALLBACK: &CStr = c"mdns_fallback";
    /// `auto`, `buffered` or `unbuffered` ([`super::Timing`]).
    pub const TIMING: &CStr = c"timing";
    /// `never`, `allow` or `prefer`.
    pub const CODEC: &CStr = c"codec_use";
    /// `machine` (the IDN Node's setting), `on` or `off`.
    pub const PARALLEL: &CStr = c"two_at_once";
    /// `machine`, `auto`, `gpu` or `software`.
    pub const DECODER: &CStr = c"decoder";
    /// SpeedHQ decoding: `auto` (measured), `gpu` or `cpu`.
    pub const SHQ: &CStr = c"shq_decode";
    /// `plugin` (tone-mapped here) or `host` (handed to the host as HDR).
    pub const HDR: &CStr = c"hdr";
    pub const SDR_WHITE: &CStr = c"sdr_white";
    /// The video threads, on sources and outputs alike: the library has one pool for the
    /// whole process.
    pub const THREADS: &CStr = c"video_threads";
    pub const USE_NODE: &CStr = c"use_node";
    pub const PASSPHRASE: &CStr = c"passphrase";
    pub const SERVER: &CStr = c"server";
    pub const TRUST_DIR: &CStr = c"trust_dir";
    /// An output's name.
    pub const NAME: &CStr = c"name";
    pub const QUALITY: &CStr = c"quality";
    /// `machine`, `auto`, `offer`, `cpu` or `force`.
    pub const ENCODING: &CStr = c"encoding";
    /// `program` (the default) or `preview`.
    pub const ROLE: &CStr = c"role";
    /// A routed receiver's channels (1–8).
    pub const CHANNELS: &CStr = c"channels";
    pub const LOW_LATENCY: &CStr = c"low_latency";
    pub const LOSSLESS: &CStr = c"lossless";
}

/// A host's saved settings for one source or output, read by key.
pub trait SettingsRead {
    /// The string at `key` (empty when unset).
    fn string(&self, key: &CStr) -> String;
    fn bool(&self, key: &CStr) -> bool;
    fn int(&self, key: &CStr) -> i64;

    /// A non-empty string setting, trimmed, or `None`.
    fn opt(&self, key: &CStr) -> Option<String> {
        let s = self.string(key);
        (!s.trim().is_empty()).then(|| s.trim().to_owned())
    }
}

/// A setting's default, for the host to record under its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Str(String),
}

fn s(v: &str) -> Value {
    Value::Str(v.to_owned())
}

/// The four network settings the sources and the outputs share: whether the IDN Node's
/// site identity is used, the site passphrase, the Discovery Server and the site trust
/// directory.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct NetSettings {
    /// Encryption and identity from the machine's IDN Node.
    pub use_node: bool,
    pub passphrase: Option<String>,
    pub server: Option<String>,
    pub trust_dir: Option<String>,
}

impl std::fmt::Debug for NetSettings {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            use_node,
            passphrase: _,
            server,
            trust_dir,
        } = self;
        f.debug_struct("NetSettings")
            .field("use_node", use_node)
            .field("passphrase", &idn_common::secret::hidden(&self.passphrase))
            .field("server", server)
            .field("trust_dir", trust_dir)
            .finish()
    }
}

impl NetSettings {
    /// Their defaults: the IDN Node used, the fields empty.
    pub fn defaults() -> Vec<(&'static CStr, Value)> {
        vec![(keys::USE_NODE, Value::Bool(true))]
    }

    pub fn read(r: &impl SettingsRead) -> Self {
        NetSettings {
            use_node: r.bool(keys::USE_NODE),
            passphrase: r.opt(keys::PASSPHRASE),
            server: r.opt(keys::SERVER),
            trust_dir: r.opt(keys::TRUST_DIR),
        }
    }
}

/// How the host times a source's frames. Automatic is buffered for every sender:
/// IDN senders' sound sits within about −12 to +5 ms of the picture buffered, against
/// +14 to +45 ms unbuffered; the frames NDI 6.3 senders seemed to drop under buffered
/// timing didn't happen again in the lab. Kept apart from Buffered so what Automatic
/// means can change without touching saved settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    Auto,
    Buffered,
    Unbuffered,
}

/// What one source's receiving thread runs with.
#[derive(Clone, PartialEq, Eq)]
pub struct SourceSettings {
    /// The source's name or address; empty: none picked.
    pub source: String,
    /// Encryption, identity and the Discovery Server.
    pub net: NetSettings,
    /// Whether a name the Discovery Server doesn't have is looked for on the local network
    /// too ([`idn_open_protocol::input::InputConfig::mdns_fallback`]).
    pub mdns_fallback: bool,
    pub low: bool,
    pub receiver_name: String,
    pub timing: Timing,
    /// Compressed video from IDN senders that offer it (`codec/1`): never, when the
    /// sender insists (allow), or by preference (Wi-Fi, remote rooms). NDI|HX sources
    /// are compressed regardless.
    pub codec_use: idn_open_protocol::codec::CodecUse,
    /// PQ/HLG sources: converted to SDR here (default), or handed to the host as HDR
    /// frames for its own tone mapping.
    pub hdr_in_plugin: bool,
    /// The brightness, in nits, an HDR source shows SDR white at (the plugin's tone map).
    pub sdr_white: u32,
    /// Two pictures decoding at once (4K at 50/60 fps); `None`: the machine's setting.
    pub parallel_decode: Option<bool>,
    /// Where compressed video is decoded; `None`: the machine's setting.
    pub decoder: Option<idn_ffmpeg::DecoderChoice>,
    /// SpeedHQ: measured (GPU or CPU decoder), or fixed.
    pub shq: crate::shq_choice::Prefer,
    /// Video threads for the whole process's sources and outputs; 0 leaves them.
    pub threads: usize,
}

impl SourceSettings {
    /// The defaults, in the order the host records them.
    pub fn defaults() -> Vec<(&'static CStr, Value)> {
        let mut v = vec![
            (keys::LOW_BANDWIDTH, Value::Bool(false)),
            (keys::TIMING, s("auto")),
            (keys::CODEC, s("allow")),
            (keys::PARALLEL, s("machine")),
            (keys::DECODER, s("machine")),
            (keys::SHQ, s("auto")),
            (keys::THREADS, Value::Int(0)),
        ];
        v.extend(NetSettings::defaults());
        let usual = idn_open_protocol::input::MdnsFallback::usual();
        v.push((keys::MDNS_FALLBACK, Value::Bool(usual)));
        v.push((keys::HDR, s("plugin")));
        // A Windows desktop in HDR mode shows SDR content at its "SDR content brightness",
        // 80 nits on the laptops seen so far; a screen capture of it is PQ-coded at that.
        v.push((keys::SDR_WHITE, Value::Int(80)));
        v
    }

    /// The settings in `r`, for the host's source named `own_name` (its default
    /// receiver name).
    pub fn read(r: &impl SettingsRead, own_name: &str) -> Self {
        // A typed-in address wins over the picked source.
        let picked = r
            .opt(keys::ADDRESS)
            .or_else(|| r.opt(keys::SOURCE))
            .unwrap_or_default();
        // Each host source has a receiver name of its own by default: senders keep
        // records by receiver name (sticky encryption, tally), and two IDN sources
        // sharing one name would be taken for one receiver.
        let receiver_name = r.opt(keys::RECEIVER).unwrap_or_else(|| {
            let host = crate::host().name;
            if own_name.is_empty() {
                host.to_owned()
            } else {
                format!("{host} {own_name}")
            }
        });
        SourceSettings {
            source: picked,
            net: NetSettings::read(r),
            mdns_fallback: r.bool(keys::MDNS_FALLBACK),
            low: r.bool(keys::LOW_BANDWIDTH),
            receiver_name,
            timing: match r.opt(keys::TIMING).as_deref() {
                Some("buffered") => Timing::Buffered,
                Some("unbuffered") => Timing::Unbuffered,
                _ => Timing::Auto,
            },
            codec_use: match r.opt(keys::CODEC).as_deref() {
                Some("never") => idn_open_protocol::codec::CodecUse::Never,
                Some("prefer") => idn_open_protocol::codec::CodecUse::Prefer,
                _ => idn_open_protocol::codec::CodecUse::Allow,
            },
            hdr_in_plugin: r.opt(keys::HDR).as_deref() != Some("host"),
            sdr_white: r.int(keys::SDR_WHITE).clamp(1, 10000) as u32,
            // (`on`, `off`, or `machine`: the IDN Node's setting.)
            parallel_decode: r
                .opt(keys::PARALLEL)
                .as_deref()
                .and_then(idn_common::text::parse_on_off),
            decoder: match r.opt(keys::DECODER).as_deref() {
                Some("auto") => Some(idn_ffmpeg::DecoderChoice::Auto),
                Some("gpu") => Some(idn_ffmpeg::DecoderChoice::Gpu),
                Some("software") => Some(idn_ffmpeg::DecoderChoice::Software),
                _ => None,
            },
            threads: r.int(keys::THREADS).clamp(0, 64) as usize,
            shq: crate::shq_choice::Prefer::from_setting(r.opt(keys::SHQ).as_deref()),
        }
    }
}

/// What an output is started with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputSettings {
    /// Its name, shown as "HOST (name)".
    pub name: String,
    /// SpeedHQ quality, 1–100.
    pub quality: u8,
    /// `machine`, `auto`, `offer`, `cpu` or `force` (anything else: the machine's).
    pub encoding: String,
    /// Video threads for the whole process; 0 leaves them.
    pub threads: usize,
    /// The host's preview output, not its program.
    pub preview: bool,
    pub net: NetSettings,
}

impl OutputSettings {
    /// The defaults, in the order the host records them.
    pub fn defaults() -> Vec<(&'static CStr, Value)> {
        let mut v = vec![
            (keys::NAME, s(crate::host().name)),
            (keys::QUALITY, Value::Int(92)),
        ];
        v.extend(NetSettings::defaults());
        v.push((keys::ENCODING, s("machine")));
        v.push((keys::THREADS, Value::Int(0)));
        v
    }

    pub fn read(r: &impl SettingsRead) -> Self {
        OutputSettings {
            name: r
                .opt(keys::NAME)
                .unwrap_or_else(|| crate::host().name.to_owned()),
            net: NetSettings::read(r),
            quality: r.int(keys::QUALITY).clamp(1, 100) as u8,
            encoding: r.opt(keys::ENCODING).unwrap_or_else(|| "machine".into()),
            threads: r.int(keys::THREADS).clamp(0, 64) as usize,
            preview: r.opt(keys::ROLE).as_deref() == Some("preview"),
        }
    }
}

/// What a routed receiver ([`crate::RoutedSide`]) runs with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutedSettings {
    /// Its name in the IDN Site Manager's routing matrix.
    pub name: String,
    /// 1–8.
    pub channels: u16,
    /// The lowest delay the path allows, without the margin (wired networks).
    pub low_latency: bool,
    /// Lossless float sound from IDN sources.
    pub lossless: bool,
}

impl RoutedSettings {
    /// The defaults, in the order the host records them.
    pub fn defaults() -> Vec<(&'static CStr, Value)> {
        vec![
            (keys::RECEIVER, s(crate::host().name)),
            (keys::CHANNELS, Value::Int(2)),
            (keys::LOW_LATENCY, Value::Bool(false)),
            // On by default, as every IDN receiver.
            (keys::LOSSLESS, Value::Bool(true)),
        ]
    }

    pub fn read(r: &impl SettingsRead) -> Self {
        RoutedSettings {
            name: r
                .opt(keys::RECEIVER)
                .unwrap_or_else(|| crate::host().name.to_owned()),
            channels: r.int(keys::CHANNELS).clamp(1, 8) as u16,
            low_latency: r.bool(keys::LOW_LATENCY),
            lossless: r.bool(keys::LOSSLESS),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Settings as a map, unset keys empty.
    struct Map(HashMap<&'static str, &'static str>);

    impl SettingsRead for Map {
        fn string(&self, key: &CStr) -> String {
            let k = key.to_str().unwrap_or("");
            self.0.get(k).copied().unwrap_or("").to_owned()
        }
        fn bool(&self, key: &CStr) -> bool {
            self.string(key) == "true"
        }
        fn int(&self, key: &CStr) -> i64 {
            self.string(key).parse().unwrap_or(0)
        }
    }

    /// A typed-in address wins over the picked source; the receiver name defaults to the
    /// host's name and the source's; HDR goes to the host only when set so.
    #[test]
    fn a_source_reads_its_settings() {
        let m = Map(HashMap::from([
            ("source", "HOST (cam)"),
            ("address", "  10.0.0.2:5960 "),
            ("timing", "unbuffered"),
            ("hdr", "host"),
            ("sdr_white", "0"),
            ("video_threads", "99"),
            ("use_node", "true"),
            ("mdns_fallback", "true"),
        ]));
        let s = SourceSettings::read(&m, "Camera 1");
        assert!(s.mdns_fallback);
        assert!(SourceSettings::defaults().iter().any(|(k, v)| {
            let usual = idn_open_protocol::input::MdnsFallback::usual();
            *k == keys::MDNS_FALLBACK && *v == Value::Bool(usual)
        }));
        assert_eq!(s.source, "10.0.0.2:5960");
        assert_eq!(s.receiver_name, format!("{} Camera 1", crate::host().name));
        assert_eq!(s.timing, Timing::Unbuffered);
        assert!(!s.hdr_in_plugin);
        assert_eq!((s.sdr_white, s.threads), (1, 64));
        assert!(s.net.use_node && s.net.passphrase.is_none());
        let s = SourceSettings::read(&Map(HashMap::new()), "");
        assert_eq!(s.receiver_name, crate::host().name);
        assert!(s.hdr_in_plugin);
        assert_eq!(s.timing, Timing::Auto);
    }

    #[test]
    fn an_output_reads_its_settings() {
        let m = Map(HashMap::from([
            ("name", " Program "),
            ("quality", "120"),
            ("role", "preview"),
        ]));
        let o = OutputSettings::read(&m);
        assert_eq!(o.name, "Program");
        assert_eq!(o.quality, 100);
        assert_eq!(o.encoding, "machine");
        assert!(o.preview);
        let r = RoutedSettings::read(&Map(HashMap::from([("channels", "12")])));
        assert_eq!((r.name.as_str(), r.channels), (crate::host().name, 8));
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn a_debug_line_has_no_secret() {
        let settings = NetSettings {
            passphrase: Some("hunter2".into()),
            ..Default::default()
        };
        let line = format!("{:?}", settings);
        assert!(!line.contains("hunter2"), "{line}");
    }
}
