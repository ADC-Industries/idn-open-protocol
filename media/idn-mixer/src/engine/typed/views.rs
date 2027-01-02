//! What the desk reports, as typed values: its network routing ([`Console::routing_view`])
//! and its meters ([`Console::meters_view`]). The same data as [`Console::routing`] and
//! [`Console::meters`] give as JSON, for a program that holds the desk in its own process.

use super::Console;
use crate::desk::{BUS_STRIPS, bus_strip_name};
use crate::dsp::to_db;
use idn_open_protocol::node::routing::RoutePlayout;
use serde::{Deserialize, Deserializer, Serialize};

/// A value that may be null in the JSON, as its default.
fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(
    d: D,
) -> Result<T, D::Error> {
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// The desk's network routing ([`Console::routing`]).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RoutingView {
    /// This machine's transmitters and receivers, with the routes onto each receiver.
    pub audio: MachineAudio,
    /// The desk's own two ends among them.
    pub desk: DeskEnds,
    /// The sources found on the network (a route's `tx` is one of these names).
    #[serde(default)]
    pub network: Vec<NetworkSource>,
}

/// One machine's transmitters and receivers.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MachineAudio {
    #[serde(default)]
    pub transmitters: Vec<Transmitter>,
    #[serde(default)]
    pub receivers: Vec<Receiver>,
}

/// The desk's receiver (its inputs from the network) and transmitter (its buses onto the
/// network), by name: the receiver's as the `route` command takes it, without the
/// machine's name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DeskEnds {
    #[serde(default, deserialize_with = "or_default")]
    pub receiver: String,
    #[serde(default, deserialize_with = "or_default")]
    pub transmitter: String,
}

/// A source on the network.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NetworkSource {
    /// Its full name, `HOST (name)`.
    pub name: String,
    /// Its channel count where the site knows it.
    #[serde(default)]
    pub channels: Option<u64>,
    /// Where it was found: `site` (the Discovery Server's list) or `local_network` (mDNS; in a
    /// site, as the list doesn't have the name: it gets none of the site's encryption).
    #[serde(default)]
    pub found_by: String,
}

/// A transmitter of this machine.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Transmitter {
    #[serde(default, deserialize_with = "or_default")]
    pub name: String,
    #[serde(default)]
    pub channels: u16,
    /// Its channels' labels, in order (empty: none given).
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, deserialize_with = "or_default")]
    pub machine: String,
    /// Where its sound comes from, where the sending program said.
    #[serde(default)]
    pub origin: Option<Origin>,
}

/// Where a transmitter's sound comes from.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Origin {
    /// `sound_card`, `network_device`, `desk`, `program`, …
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub device: String,
    /// What each channel is there, in order.
    #[serde(default)]
    pub channels: Vec<String>,
}

/// A receiver of this machine, with its routes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Receiver {
    #[serde(default, deserialize_with = "or_default")]
    pub name: String,
    #[serde(default)]
    pub channels: u16,
    #[serde(default)]
    pub labels: Vec<String>,
    /// The program it belongs to, where said.
    #[serde(default)]
    pub app: Option<String>,
    /// Its kind, as the Node names it.
    #[serde(default, deserialize_with = "or_default")]
    pub rx_kind: String,
    #[serde(default, deserialize_with = "or_default")]
    pub machine: String,
    /// Its latency setting in ms, where one is set.
    #[serde(default)]
    pub latency_ms: Option<u32>,
    /// Its routes, by receiver channel.
    #[serde(default)]
    pub routes: Vec<RouteView>,
}

/// One route: the receiver's channel `ch` plays the channel `tx_ch` of `tx`. Channels
/// count from 0.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct RouteView {
    #[serde(default)]
    pub ch: Option<u16>,
    /// The source's full name, `HOST (name)`.
    #[serde(default)]
    pub tx: String,
    #[serde(default)]
    pub tx_ch: Option<u16>,
    /// The route's state in a word, as the Node says it.
    #[serde(default)]
    pub state: String,
    /// Sound is arriving.
    #[serde(default)]
    pub signal: bool,
    /// How the sound arrives once it came: `machine` or `network`.
    #[serde(default)]
    pub via: Option<String>,
    /// On the network: `multicast` or `unicast`.
    #[serde(default)]
    pub cast: Option<String>,
    /// The transport, as the library names it.
    #[serde(default)]
    pub transport: Option<String>,
    /// How its sound is played: the delay, what its path needs, and what was missing.
    /// `None`: not said (nothing plays it yet).
    #[serde(default, with = "playout_json")]
    pub playout: Option<RoutePlayout>,
}

/// A route's playout as the routing's JSON has it ([`RoutePlayout::json`]; null: none).
mod playout_json {
    use super::RoutePlayout;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use serde_json::Value;

    pub(super) fn serialize<S: Serializer>(
        p: &Option<RoutePlayout>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        p.as_ref().map(RoutePlayout::json).serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<RoutePlayout>, D::Error> {
        // (One that doesn't read is none: the rest of the routing is still good.)
        let v = Option::<Value>::deserialize(d)?;
        Ok(v.as_ref().and_then(RoutePlayout::from_json))
    }
}

/// A level in dBFS (silence: −144).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Level {
    pub peak: f32,
    pub rms: f32,
}

/// What a desk output's last stage has done since the desk started.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct LastMeters {
    /// How often it turned the sound down.
    pub limited: u64,
    /// By how much at most, dB.
    pub most_db: f32,
    /// Samples it still had to cut (0, unless its settings are out of proportion).
    pub cut: u64,
}

/// A loudness reading, LUFS.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Lufs {
    /// Over the last 400 ms.
    pub momentary: f32,
    /// Over the last 3 s.
    pub short_term: f32,
    /// Since the last loudness reset.
    pub integrated: f32,
}

impl From<(f32, f32, f32)> for Lufs {
    fn from((momentary, short_term, integrated): (f32, f32, f32)) -> Self {
        Lufs {
            momentary,
            short_term,
            integrated,
        }
    }
}

/// One channel's meters.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ChannelMeters {
    /// After the trim.
    pub input: Level,
    /// After the fader.
    pub output: Level,
    /// Gain reduction, dB: the gate's, the compressor's, the limiter's, the de-esser's.
    pub gate: f32,
    pub compressor: f32,
    pub limiter: f32,
    pub de_esser: f32,
    /// What the automix, the duckers and audio-follows-video do to it together, dB
    /// (0: nothing).
    pub auto: f32,
    /// Blocks whose plugins did not finish in time (passed on dry), counted since the
    /// desk started (on a linked pair's first channel).
    pub late: u64,
}

/// One bus strip's meters.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BusMeters {
    /// The strip, as the commands name it (`main`, `aux 3`, `stream`, …).
    pub name: String,
    /// Gain reduction, dB: the compressor's and the limiter's.
    pub compressor: f32,
    pub limiter: f32,
    /// Blocks whose plugins did not finish in time, counted since the desk started.
    pub late: u64,
    /// Its loudness where it is metered: the main and stream buses always, another bus
    /// with its `loudness` on.
    pub loudness: Option<Lufs>,
}

/// The desk's meters ([`Console::meters`]), not rounded.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct MetersView {
    /// Per channel, from channel 1.
    pub channels: Vec<ChannelMeters>,
    /// Per internal bus channel, as the output patch numbers them (`bus:J`).
    pub outputs: Vec<Level>,
    /// Per desk output, its last stage; empty where no last stage runs.
    #[serde(default)]
    pub last: Vec<LastMeters>,
    /// Per bus strip: main, the aux buses, the groups, the matrix mixes, the FX buses, the
    /// stream bus, the headphones.
    pub buses: Vec<BusMeters>,
    /// The main bus's loudness.
    pub main: Lufs,
    /// The stream bus's loudness.
    pub stream: Lufs,
}

impl MetersView {
    /// A bus strip's meters by its name (`main`, `aux 3`, `fx 1`, `stream`, …).
    pub fn bus(&self, name: &str) -> Option<&BusMeters> {
        self.buses.iter().find(|b| b.name == name)
    }
}

impl Console {
    /// The network routing as typed values: what [`Console::routing`] gives as JSON.
    /// Needs an IDN Node on the machine, as that does.
    pub fn routing_view(&self) -> Result<RoutingView, String> {
        serde_json::from_value(self.routing()?).map_err(|e| format!("the routing: {e}"))
    }

    /// The meters as typed values: what [`Console::meters`] gives as JSON, not rounded.
    pub fn meters_view(&self) -> MetersView {
        let m = self.shared.said.meters();
        let level = |x: &crate::dsp::Meter| Level {
            peak: to_db(x.peak),
            rms: to_db(x.rms),
        };
        let channels = (0..m.channel_in.len())
            .map(|i| {
                let gr = m.channel_gr.get(i).copied().unwrap_or_default();
                ChannelMeters {
                    input: level(&m.channel_in[i]),
                    output: m.channel_out.get(i).map(level).unwrap_or_default(),
                    gate: gr.0,
                    compressor: gr.1,
                    limiter: gr.2,
                    de_esser: gr.3,
                    auto: m.channel_auto.get(i).map_or(0.0, |g| g.max(-144.0)),
                    late: m.channel_late.get(i).copied().unwrap_or(0),
                }
            })
            .collect();
        let buses = (0..BUS_STRIPS)
            .map(|k| {
                let gr = m.bus_gr.get(k).copied().unwrap_or_default();
                BusMeters {
                    name: bus_strip_name(k),
                    compressor: gr.0,
                    limiter: gr.1,
                    late: m.bus_late.get(k).copied().unwrap_or(0),
                    loudness: m.bus_lufs.get(k).copied().flatten().map(Lufs::from),
                }
            })
            .collect();
        MetersView {
            channels,
            outputs: m.outputs.iter().map(level).collect(),
            last: (m.last.iter())
                .map(|&(limited, most_db, cut)| LastMeters {
                    limited,
                    most_db,
                    cut,
                })
                .collect(),
            buses,
            main: Lufs::from((m.lufs_m, m.lufs_s, m.lufs_i)),
            stream: Lufs::from(m.stream_lufs),
        }
    }
}
