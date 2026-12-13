//! A device's services (§2.2–§2.5), as the shared responder engine publishes them.

use super::*;

/// The most a reply or announcement datagram carries (the engine's).
pub use idn_open_protocol::discovery::engine::PACKET_MOST;

// The class of a unique record: the cache-flush bit set (§2.1).
pub(crate) use idn_open_protocol::discovery::engine::UNIQUE;

/// The device's ports (§1.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ports {
    pub arc: u16,
    pub cmc: u16,
    pub flow: u16,
    pub settings: u16,
}

impl Ports {
    /// The defaults (§1.3), or a block from `base`: ARC, CMC, flow control, settings.
    pub fn block(base: Option<u16>) -> Ports {
        match base {
            Some(n) => Ports {
                arc: n,
                cmc: n + 1,
                flow: n + 2,
                settings: n + 3,
            },
            None => Ports {
                arc: 4440,
                cmc: 8800,
                flow: 4455,
                settings: 8700,
            },
        }
    }
}

/// One DNS-SD service.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Service {
    /// `_netaudio-arc` and so on (then `._udp.local`).
    pub kind: String,
    pub instance: String,
    pub port: u16,
    pub ttl: u32,
    pub txt: Vec<String>,
}

/// The device's host label: its name with what a host label can't hold made `-`.
pub fn host_label(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if s.is_empty() { "idn-aoip".into() } else { s }
}

/// The ARC, CMC and transmit-channel services of a device (§2.2–§2.4). `bundles`: per
/// transmit channel (1-based) the multicast flow and position it is in, if any.
pub fn services(dev: &Device, ports: Ports, bundles: &[(usize, u16, usize)]) -> Vec<Service> {
    let id = &dev.identity;
    let name = &id.name;
    let mut out = vec![
        Service {
            kind: "_netaudio-arc".into(),
            instance: name.clone(),
            port: ports.arc,
            ttl: 4500,
            txt: vec![
                "arcp_vers=2.7.41".into(),
                "arcp_min=0.2.4".into(),
                "router_vers=4.0.2".into(),
                format!("router_info={}", id.board_name),
                format!("mf={}", id.manufacturer),
                format!("model={}", id.model_number),
            ],
        },
        Service {
            kind: "_netaudio-cmc".into(),
            instance: name.clone(),
            port: ports.cmc,
            ttl: 120,
            txt: vec![
                format!("id={}", id.device_id_hex()),
                format!("process={}", id.process_id),
                "cmcp_vers=1.2.0".into(),
                "cmcp_min=1.0.0".into(),
                "server_vers=4.0.2".into(),
                "channels=0x6000004d".into(),
                format!("mf={}", id.manufacturer),
                format!("model={}", id.model_number),
                String::new(),
                String::new(),
            ],
        },
    ];
    let f = dev.format;
    let bytes = f.bits / 8;
    let nchan = dev.tx.len().min(8);
    for (i, ch) in dev.tx.iter().enumerate() {
        let n = i + 1;
        let mut txt = vec![
            "txtvers=2".into(),
            "dbcp1=0x1102".into(),
            "dbcp=0x1004".into(),
            format!("id={n}"),
            format!("rate={}", f.rate),
            format!("pcm={bytes} {:x}", f.pcm_type),
            format!("enc={}", f.bits),
            format!("en={}", f.bits),
            // The transmit latency is the right value here (§2.4).
            format!("latency_ns={}", dev.tx_latency_ns),
            "fpp=32,2".into(),
            format!("nchan={nchan}"),
        ];
        for (c, flow, pos) in bundles {
            if *c == n {
                txt.push(format!("b.{flow}={pos}"));
            }
        }
        let factory = Device::factory_channel_name(n);
        let mut with_default = txt.clone();
        with_default.push("default".into());
        out.push(Service {
            kind: "_netaudio-chan".into(),
            instance: format!("{factory}@{name}"),
            port: ports.flow,
            ttl: 120,
            txt: with_default,
        });
        if ch.name != factory {
            out.push(Service {
                kind: "_netaudio-chan".into(),
                instance: format!("{}@{name}", ch.name),
                port: ports.flow,
                ttl: 120,
                txt,
            });
        }
    }
    // Each multicast transmit flow (§2.5).
    for (i, fl) in dev.tx_flows.flows.iter().enumerate() {
        // Only once its group is checked and held (bug run K1-2).
        let Some(fl) = fl.as_ref().filter(|f| f.multicast && f.held) else {
            continue;
        };
        let n = i + 1;
        out.push(Service {
            kind: "_netaudio-bund".into(),
            instance: format!("{n}@{name}"),
            port: ports.flow,
            ttl: 120,
            txt: vec![
                "txtvers=1".into(),
                format!("id={n}"),
                format!("nchan={}", fl.channels.len()),
                format!("latency_ns={}", dev.tx_latency_ns),
                // One number here: the flow's (§2.5; "largest,smallest" is the channel
                // services' form, and a receiver reading one integer never joined: lab
                // 530(a)).
                format!("fpp={}", fl.fpp),
                format!("rate={}", f.rate),
                format!("enc={}", f.bits),
                format!("a.0={}", fl.to.0),
                format!("p.0={}", fl.to.1),
            ],
        });
    }
    out
}

/// `<kind>._udp.local`.
pub fn type_name(kind: &str) -> Name {
    vec![kind.to_owned(), "_udp".into(), "local".into()]
}

/// A service as the responder engine publishes it: one TTL for its three records.
pub(crate) fn entry(s: &Service) -> Entry {
    Entry {
        service: type_name(&s.kind),
        instance: s.instance.clone(),
        port: s.port,
        txt: s.txt.iter().map(|t| t.as_bytes().to_vec()).collect(),
        ttl: Ttls::all(s.ttl),
    }
}

/// The services as the responder engine publishes them.
pub(crate) fn entries(services: &[Service]) -> Vec<Entry> {
    services.iter().map(entry).collect()
}

/// A service's instance name, as its records carry it (for the tests).
#[cfg(test)]
pub(crate) fn instance_name(s: &Service) -> Name {
    entry(s).name()
}

/// The device's host: a name of its own, its address record unique (cache-flush bit) and
/// said goodbye to.
pub(crate) fn host(label: &str) -> Host {
    Host {
        label: label.to_owned(),
        shared: false,
    }
}

/// What the device answers with for `services`, its host `label` at `ip`.
pub(crate) fn record_set(services: &[Service], label: &str, ip: Ipv4Addr) -> RecordSet {
    engine::record_set(
        &entries(services),
        &host(label),
        ip,
        engine::Rules::DEVICE.lone_host,
    )
}
