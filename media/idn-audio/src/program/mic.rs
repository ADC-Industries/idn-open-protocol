//! `idn audio mic`: what the routing matrix sends "IDN Microphone", played into a
//! virtual cable.

use super::recv::recv_routable;
#[cfg(target_os = "linux")]
use super::remove_on_stop;
use crate::PlaybackConfig;
use crate::timed_recv::DelayMode;
#[cfg(target_os = "linux")]
use std::sync::Arc;

/// The microphone's name when `--name` doesn't say.
pub(super) const DEFAULT_NAME: &str = "IDN Microphone";

/// The flags `mic` reads a value after (whatever it is), for the early aim
/// (`super::aim`), which reads the arguments as `mic` does.
#[cfg(target_os = "linux")]
pub(super) const VALUE_FLAGS: &[&str] = &[
    "--name",
    "--device",
    "--latency",
    "--net-wait",
    "--net-wait-ms",
    "--seconds",
];

/// Linux: the microphone of IDN's own made for `name` (as programs show it), unless a
/// `device` is named (then it plays into that). Both the early aim and [`mic`] ask this.
#[cfg(target_os = "linux")]
pub(super) fn own_microphone(name: &str, device: Option<&str>) -> Option<String> {
    device.is_none().then(|| name.to_owned())
}

/// `mic`: what the routing matrix sends "IDN Microphone", played into a virtual cable.
pub(super) fn mic(mut args: idn_open_protocol::cli::Args) {
    let (mut name, mut device, mut latency, mut seconds) =
        (DEFAULT_NAME.to_owned(), None::<String>, None::<u32>, 0u64);
    let mut net_wait = super::recv::NetWaitArgs::default();
    while let Some(a) = args.next() {
        if net_wait.take(&a, &mut args) {
            continue;
        }
        match a.as_str() {
            "--name" => name = args.value("--name"),
            "--device" => device = Some(args.value("--device")),
            "--latency" => latency = Some(args.value("--latency")),
            "--seconds" => seconds = args.value("--seconds"),
            "--help" | "-h" => args.help(),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }
    let net_wait = (net_wait.wait(latency.is_some())).unwrap_or_else(|e| args.fail(&e));
    // The virtual cables (Windows products: IDN's virtual sound card, VoiceMeeter, Virtual
    // Audio Cable). On Linux looked for only when a device is named (for what programs
    // record it from): with none, the microphone is IDN's own, which this process's sound
    // was aimed at when the program started, before any look could be made (`super::aim`).
    let cables = if cfg!(target_os = "linux") && device.is_none() {
        Vec::new()
    } else {
        crate::virtual_cables().unwrap_or_default()
    };
    // Linux: a microphone of our own in the desktop's sound server, unless a device is named.
    #[cfg(target_os = "linux")]
    let (_mic, _remove) = if let Some(own) = own_microphone(&name, device.as_deref()) {
        use crate::virtual_dev::{VirtualDevice, VirtualKind};
        match VirtualDevice::create(VirtualKind::Microphone, &own, 2) {
            Ok(d) => {
                let d = Arc::new(d);
                device = Some(d.alsa_device.to_owned());
                idn_common::tool_line!("{name:?}: programs pick it as their microphone");
                let r = remove_on_stop(&d);
                (Some(d), Some(r))
            }
            Err(e) => {
                idn_common::err_line!("idn-audio: can't make the microphone: {e}");
                idn_common::log::exit(1)
            }
        }
    } else {
        (None, None)
    };
    let (dev, record) = match device {
        Some(d) => {
            let rec = cables
                .iter()
                .find(|(c, _)| c.name.eq_ignore_ascii_case(&d) || c.id.eq_ignore_ascii_case(&d))
                .map(|(_, r)| r.clone());
            (d, rec.unwrap_or_else(|| "its other side".into()))
        }
        None => match cables.first() {
            Some((c, r)) => (c.id.clone(), r.clone()),
            None => {
                idn_common::err_line!(
                    "idn-audio: no virtual cable found, so no virtual microphone is available. On Windows 11 install IDN's virtual sound card \
                     (idn node driver install audio) and run this again (Windows 10 has none); or name a playback device with --device."
                );
                idn_common::log::exit(1)
            }
        },
    };
    idn_common::tool_line!(
        "{name:?}: what is routed to it plays into {dev:?}; programs record it from {record:?}"
    );
    let cfg = PlaybackConfig {
        device: Some(dev),
        latency_ms: latency.unwrap_or(30),
        ..Default::default()
    };
    recv_routable(
        &name,
        &cfg,
        Some(2),
        false,
        seconds,
        // (A delay only when one was asked for.)
        super::recv::Engine {
            mode: latency.map_or(DelayMode::Auto, DelayMode::Set),
            net_wait,
            ..Default::default()
        },
        // Programs record it: a virtual microphone, not a room's sound card.
        idn_open_protocol::node::routing::ReceiverKind::Program,
        // Its outputs are a virtual microphone, not a room: never the tone.
        crate::identify::Identifier::new(None, crate::identify::BLINK_MS).without_tone(),
    );
}
