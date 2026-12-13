//! `idn audio recv`: an IDN source played on a sound card; and the routable receiver
//! (`recv --routable`, and `mic`'s).

use super::{finish, level, through};
use crate::{Playback, PlaybackConfig};
use idn_common::sync::LockOk as _;
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// `recv --routable`: a receiver on the Node, playing whatever is routed to it
/// (spec/extensions/idn-routing.md §A.8), registered as `kind`. Its device lost (a USB
/// interface unplugged) is opened again when it comes back (`crate::reopen`), the
/// transmitters' lanes made afresh on it.
#[allow(clippy::too_many_arguments)]
pub(super) fn recv_routable(
    name: &str,
    cfg: &PlaybackConfig,
    channels: Option<u16>,
    lossless: bool,
    seconds: u64,
    adaptive: bool,
    kind: idn_open_protocol::node::routing::ReceiverKind,
    identifier: crate::identify::Identifier,
) {
    use idn_open_protocol::node::routing::{AudioReceiver, Router, RouterConfig, RouterEvent};
    let fail = |m: String| -> ! {
        eprintln!("idn-audio: {m}");
        // The stop hooks first: a virtual device made for it (mic's microphone) is taken
        // out of the sound server, not left there recording silence (bug run 2026-12).
        idn_open_protocol::shutdown::run_hooks();
        std::process::exit(1)
    };
    let node = Arc::new(
        idn_open_protocol::node::Node::connect("idn-audio")
            .unwrap_or_else(|e| fail(format!("a routable receiver needs the IDN Node: {e}"))),
    );
    let mut playback = Some(Playback::start(cfg).unwrap_or_else(|e| fail(e.to_string())));
    let first = playback.as_ref().expect("just opened");
    let dev_ch = first.device_channels();
    let n = channels.unwrap_or(dev_ch).clamp(1, dev_ch);
    let rx = Arc::new(
        AudioReceiver::register_as(&node, name, n, &[], kind)
            .unwrap_or_else(|e| fail(e.to_string())),
    );
    let st = first.stats();
    println!(
        "receiver {name:?}: {n} of {:?}'s {} channels ({} Hz), {} ms buffer; routes: {}",
        st.device,
        dev_ch,
        st.device_rate,
        st.target_ms,
        rx.routes().len()
    );
    // One lane per transmitter, made as its sound first arrives.
    let lanes: Arc<std::sync::Mutex<std::collections::BTreeMap<String, crate::Lane>>> =
        Arc::default();
    // The device lanes are made on now (`None` while it is away); taken with `lanes`
    // held (that order), so no lane is made on a device just let go.
    let maker = Arc::new(std::sync::Mutex::new(Some(first.lanes())));
    // Adapting: its need to the site and the site's floor for it (§A.14).
    if adaptive {
        rx.attach_mixer(&first.lanes().mixer());
    }
    // Each route's lane lock to the Node, for its status and the Site Manager's.
    {
        let lanes = lanes.clone();
        rx.lanes_from(move |tx| lanes.lock_ok().get(tx).map(crate::Lane::stats));
    }
    // The playback's own latency, unless the site sets the receiver's (§A.12).
    let own_ms = st.target_ms;
    let router = {
        let (lanes, maker, identifier) = (lanes.clone(), maker.clone(), identifier.clone());
        Router::start(
            node.clone(),
            rx.clone(),
            // Transmitters' requests are shown (below): `identify/1` announced.
            RouterConfig {
                lossless,
                identify: true,
            },
            move |ev| match ev {
                RouterEvent::Block(b) => {
                    let mut l = lanes.lock_ok();
                    let lane = match l.entry(b.tx.to_owned()) {
                        std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                        std::collections::btree_map::Entry::Vacant(e) => {
                            // The device away: the block dropped.
                            let Some(m) = maker.lock_ok().clone() else {
                                return;
                            };
                            // Adapting (no latency asked for, R.30): from the path's
                            // start, in line with the other transmitters; the site's
                            // latency still wins.
                            e.insert(if adaptive {
                                m.lane_adaptive(b.path.start_ms())
                            } else {
                                m.lane()
                            })
                        }
                    };
                    if adaptive {
                        lane.follow_site(b.latency_ms);
                    } else {
                        lane.follow_latency(b.latency_ms.unwrap_or(own_ms));
                    }
                    let at = idn_open_protocol::audio::site_time(
                        b.audio.header.timestamp,
                        b.audio.header.metadata.as_deref(),
                    );
                    lane.push_timed(
                        b.audio.header.sample_rate,
                        &b.audio.channels,
                        Some(b.map),
                        at,
                    );
                }
                RouterEvent::Gone(tx) => {
                    lanes.lock_ok().remove(tx);
                }
                // A transmitter asks this receiver to identify itself: it plays sound, so
                // the tone when asked, on its channels only, on the device as it is now.
                RouterEvent::Identify { tx, identify } => {
                    let m = maker.lock_ok().clone();
                    identifier.act(tx, identify, m.as_ref().map(|m| (m, n)));
                }
                _ => {}
            },
        )
        .unwrap_or_else(|e| fail(e.to_string()))
    };
    idn_open_protocol::shutdown::install();
    let (start, mut next) = (Instant::now(), Instant::now() + Duration::from_secs(10));
    let mut again = crate::reopen::Reopen::default();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        // The device lost (unplugged) or not open: opened again once it is back.
        let (lost, moved) = match &playback {
            Some(p) => (
                p.status().state == crate::DeviceState::Lost,
                p.lanes().clock().is_some_and(|c| c.0 > 0),
            ),
            None => (true, true),
        };
        if again.due(lost, moved) {
            {
                let mut l = lanes.lock_ok();
                *maker.lock_ok() = None;
                l.clear();
            }
            // The old one closed first (a driver may take one at a time).
            playback = None;
            let line = match Playback::start(cfg) {
                Ok(p) => {
                    {
                        let mut l = lanes.lock_ok();
                        *maker.lock_ok() = Some(p.lanes());
                        l.clear();
                    }
                    if adaptive {
                        rx.attach_mixer(&p.lanes().mixer());
                    }
                    let line = format!("receiver {name:?}: {:?} opened again", p.stats().device);
                    playback = Some(p);
                    line
                }
                Err(e) => format!("receiver {name:?}: the sound card: {e} (tried again later)"),
            };
            again.opened();
            if again.say(&line) {
                println!("{line}");
            }
        }
        let done = seconds > 0 && start.elapsed() >= Duration::from_secs(seconds);
        if Instant::now() >= next || done {
            let routes = rx.routes();
            println!(
                "{:4.0} s: {} route(s){}",
                start.elapsed().as_secs_f64(),
                routes.len(),
                if playback.is_none() {
                    ", the sound card away (opened again when it is back)"
                } else {
                    ""
                }
            );
            for (tx, lane) in lanes.lock_ok().iter() {
                let st = lane.stats();
                println!(
                    "      {tx}: {} blocks ({} ch {} Hz), {}, correction {:+.1} ppm, underruns {}, pauses {}, dropped {:.0} ms{}",
                    st.blocks_in,
                    st.source_channels,
                    st.source_rate,
                    level(&st),
                    st.correction_ppm,
                    st.underruns,
                    st.pauses,
                    st.dropped_ms,
                    through(&st),
                );
            }
            next += Duration::from_secs(10);
        }
        if done {
            break;
        }
    }
    // The router first: a request arriving late would start a blink again after the stop.
    drop(router);
    identifier.stop();
    drop(lanes);
    drop(playback);
}

pub(super) fn recv(mut args: idn_open_protocol::cli::Args) {
    let mut cfg = PlaybackConfig::default();
    let (mut source, mut server, mut seconds, mut lossless) =
        (None::<String>, None::<String>, 0u64, true);
    let (mut routable, mut channels) = (None::<String>, None::<u16>);
    let (mut latency, mut low_latency, mut ultra) = (None::<u32>, false, false);
    let (mut led, mut blink_ms) = (None::<String>, crate::identify::BLINK_MS);
    let mut secure = idn_open_protocol::cli::SecureArgs::default();
    while let Some(a) = args.next() {
        if secure.take(&a, &mut args) {
            continue;
        }
        match a.as_str() {
            "--identify-led" => {
                led = Some(
                    crate::identify::led_name(args.value("--identify-led"))
                        .unwrap_or_else(|e| args.fail(&e)),
                )
            }
            "--identify-blink-ms" => blink_ms = args.value("--identify-blink-ms"),
            "--device" => cfg.device = Some(args.value("--device")),
            "--latency" => latency = Some(args.value("--latency")),
            "--low-latency" => low_latency = true,
            "--ultra-low" => ultra = true,
            "--device-buffer" => cfg.device_buffer = Some(args.value("--device-buffer")),
            "--no-correction" => cfg.max_correction_ppm = 0.0,
            "--server" => server = Some(args.value("--server")),
            // Lossless is the default; the flag stays for scripts.
            "--lossless-audio" => lossless = true,
            "--baseline-audio" => lossless = false,
            "--seconds" => seconds = args.value("--seconds"),
            "--routable" => routable = Some(args.value("--routable")),
            "--channels" => channels = Some(args.value("--channels")),
            "--help" | "-h" => args.help(),
            s if s.starts_with("--") => args.fail(&format!("unexpected argument: {s}")),
            s => source = Some(s.to_owned()),
        }
    }
    // No latency asked for: a routable receiver adapts each transmitter's lane to its
    // path (R.30), the device opened as for the low-latency 10 ms.
    let adaptive = latency.is_none() && !ultra && !low_latency;
    if adaptive && routable.is_some() {
        low_latency = true;
    }
    // Low latency (R.14 stage 2): a 10 ms buffer; ultra-low (§A.12): 2 ms and a small
    // device buffer; unless --latency / --device-buffer say otherwise.
    cfg.latency_ms = latency.unwrap_or(if ultra {
        2
    } else if low_latency {
        10
    } else {
        cfg.latency_ms
    });
    if ultra {
        cfg.device_buffer = cfg.device_buffer.or(Some(128));
    }
    if let Some(name) = routable {
        if source.is_some() {
            args.fail("--routable takes no SOURCE: the routes say what plays");
        }
        let identifier = crate::identify::Identifier::new(led, blink_ms);
        recv_routable(
            &name,
            &cfg,
            channels,
            lossless,
            seconds,
            adaptive,
            idn_open_protocol::node::routing::ReceiverKind::SoundCard,
            identifier,
        );
        return;
    }
    let source = source.unwrap_or_else(|| args.fail("missing source"));
    let host = idn_open_protocol::discovery::hostname().to_uppercase();
    let secure_cfg = secure.config_with(
        &args,
        server.as_deref(),
        &format!("{host} (idn-audio)"),
        idn_open_protocol::trust::DeviceRole::Input,
    );
    let mut playback = Some(Playback::start(&cfg).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1)
    }));
    let input = Input::open(InputConfig {
        discovery_server: server,
        secure: secure_cfg,
        lossless_audio: lossless,
        kind: Some(idn_open_protocol::node::routing::ReceiverKind::SoundCard),
        // The source's requests are shown (below): `identify/1` announced.
        identify: true,
        ..InputConfig::new(&source)
    })
    .unwrap_or_else(|e| args.fail(&format!("input: {e}")));
    let st = playback.as_ref().expect("just opened").stats();
    println!(
        "playing {source:?} on {:?} ({} ch {} Hz), {} ms buffer",
        st.device, st.device_channels, st.device_rate, st.target_ms
    );
    idn_open_protocol::shutdown::install();
    let (start, mut next) = (Instant::now(), Instant::now() + Duration::from_secs(10));
    // The source asking this receiver to identify itself: it plays sound, so the tone
    // when asked.
    let identifier = crate::identify::Identifier::new(led, blink_ms);
    // The device lost (a USB interface unplugged): opened again once it is back.
    let mut again = crate::reopen::Reopen::default();
    loop {
        let (lost, moved) = match &playback {
            Some(p) => (
                p.status().state == crate::DeviceState::Lost,
                p.lanes().clock().is_some_and(|c| c.0 > 0),
            ),
            None => (true, true),
        };
        if again.due(lost, moved) {
            // The old one closed first (a driver may take one at a time).
            playback = None;
            let line = match Playback::start(&cfg) {
                Ok(p) => {
                    let line = format!("{:?} opened again", p.stats().device);
                    playback = Some(p);
                    line
                }
                Err(e) => format!("the sound card: {e} (tried again later)"),
            };
            again.opened();
            if again.say(&line) {
                println!("{line}");
            }
        }
        if let Some(i) = input.take_identify() {
            // The device as it is now (none while it is away: no tone).
            let maker = playback.as_ref().map(Playback::lanes);
            identifier.act(&source, i, maker.as_ref().map(|m| (m, m.device_channels())));
        }
        match input.recv(Duration::from_millis(100)) {
            Some(InputEvent::Audio(a)) => {
                if let Some(p) = &playback {
                    p.push_timed(
                        a.header.sample_rate,
                        &a.channels,
                        idn_open_protocol::audio::site_time(
                            a.header.timestamp,
                            a.header.metadata.as_deref(),
                        ),
                    )
                }
            }
            Some(InputEvent::State(s)) => {
                let st = input.stats();
                println!(
                    "{s:?}; encrypted: {}",
                    match (st.link_mode, st.encrypted, st.site_trust) {
                        (Some("open"), _, _) => "yes (IDN link, not authenticated)",
                        (Some("s1"), _, _) => "yes (IDN link, secure/1 passphrase)",
                        (Some("pair"), _, _) => "yes (IDN link, linked computers)",
                        (Some(_), _, _) => "yes (IDN link, secure/2 site trust)",
                        (None, true, _) if st.linked => "yes (pair/1, linked computers)",
                        (None, true, true) => "yes (secure/2, site trust)",
                        (None, true, false) => "yes (secure/1, passphrase)",
                        _ => "no",
                    }
                );
            }
            Some(InputEvent::Error(e)) => println!("error: {e}"),
            _ => {}
        }
        let done = seconds > 0 && start.elapsed() >= Duration::from_secs(seconds);
        if Instant::now() >= next || done {
            let Some(p) = &playback else {
                println!(
                    "{:4.0} s: the sound card away (opened again when it is back)",
                    start.elapsed().as_secs_f64()
                );
                next += Duration::from_secs(10);
                if done {
                    break;
                }
                continue;
            };
            let st = p.stats();
            println!(
                "{:4.0} s: {} blocks in ({} ch {} Hz), {} frames out (device block {}), {}, correction {:+.1} ppm, underruns {}, pauses {}, dropped {:.0} ms, errors {}, streams {}{}",
                start.elapsed().as_secs_f64(),
                st.blocks_in,
                st.source_channels,
                st.source_rate,
                st.frames_out,
                st.device_block,
                level(&st),
                st.correction_ppm,
                st.underruns,
                st.pauses,
                st.dropped_ms,
                st.errors,
                st.streams,
                through(&st),
            );
            next += Duration::from_secs(10);
        }
        if done {
            break;
        }
    }
    identifier.stop();
    finish(playback, input);
}
