//! `idn audio recv`: an IDN source played on a sound card; and the routable receiver
//! (`recv --routable`, and `mic`'s).

use super::{Aside, finish, held_silent, jumps, level, through};
use crate::{Playback, PlaybackConfig};
use idn_common::sync::LockOk as _;
use idn_open_protocol::discovery;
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
    use idn_open_protocol::audio::{Follow, RoutedLanes};
    use idn_open_protocol::node::routing::{AudioReceiver, Router, RouterConfig, RouterEvent};
    let fail = |m: String| -> ! {
        eprintln!("idn-audio: {m}");
        // The stop hooks first: a virtual device made for it (mic's microphone) is taken
        // out of the sound server, not left there recording silence.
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
    let lanes: Arc<std::sync::Mutex<RoutedLanes>> = Arc::default();
    // The device lanes are made on now (`None` while it is away); taken with `lanes`
    // held (that order), so no lane is made on a device just let go.
    let maker = Arc::new(std::sync::Mutex::new(Some(first.lanes())));
    // Adapting: its need to the site and the site's floor for it (§A.14).
    if adaptive {
        rx.attach_mixer(&first.lanes().mixer());
    }
    // Each route's lane lock to the Node, for its status and the Site Manager's.
    RoutedLanes::report_to(&lanes, &rx);
    // The playback's own latency, unless the site sets the receiver's (§A.12).
    let own_ms = st.target_ms;
    let aside = Aside::start();
    let router = {
        let (lanes, maker) = (lanes.clone(), maker.clone());
        let (identifier, aside) = (identifier.clone(), aside.clone());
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
                    let follow = if adaptive {
                        Follow::Site(b.latency_ms)
                    } else {
                        Follow::Held(b.latency_ms.unwrap_or(own_ms))
                    };
                    RoutedLanes::play_in(&lanes, &b, follow, || {
                        // The device away: the block dropped.
                        let m = maker.lock_ok().clone()?;
                        // Adapting (no latency asked for, R.30): from the path's start,
                        // in line with the other transmitters; the site's latency still
                        // wins.
                        Some(if adaptive {
                            m.lane_adaptive(b.path.start_ms())
                        } else {
                            m.lane()
                        })
                    });
                }
                RouterEvent::Gone(tx) => {
                    lanes.lock_ok().gone(tx);
                }
                // A transmitter asks this receiver to identify itself: it plays sound, so
                // the tone when asked, on its channels only, on the device as it is now.
                // (Aside: it writes a line and starts threads, and that transmitter's
                // blocks wait for this handler.)
                RouterEvent::Identify { tx, identify } => {
                    let m = maker.lock_ok().clone();
                    let (identifier, tx) = (identifier.clone(), tx.to_owned());
                    aside.run(move || {
                        identifier.act(&tx, identify, m.as_ref().map(|m| (m, n)));
                    });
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
            // (The figures first, the lanes let go before a line is written: every route's
            // blocks go through them, and an output that blocked stopped all the sound.)
            for (tx, st) in RoutedLanes::stats_of(&lanes) {
                println!(
                    "      {tx}: {} blocks ({} ch {} Hz), {}, correction {:+.1} ppm, underruns {}, pauses {}, dropped {:.0} ms, {}{}{}",
                    st.blocks_in,
                    st.source_channels,
                    st.source_rate,
                    level(&st),
                    st.correction_ppm,
                    st.underruns,
                    st.pauses,
                    st.dropped_ms,
                    jumps(&st),
                    through(&st),
                    held_silent(&st),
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
    aside.wait(Aside::END);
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
    let secure_cfg = secure.config_with(
        &args,
        server.as_deref(),
        &discovery::full_name(&discovery::hostname(), "idn-audio"),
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
    // This thread pushes the sound: its lines are written on another.
    let aside = Aside::start();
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
                aside.say(line);
            }
        }
        if let Some(i) = input.take_identify() {
            // The device as it is now (none while it is away: no tone).
            let maker = playback.as_ref().map(Playback::lanes);
            let (identifier, source) = (identifier.clone(), source.clone());
            aside.run(move || {
                identifier.act(&source, i, maker.as_ref().map(|m| (m, m.device_channels())));
            });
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
                aside.say(format!(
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
                ));
            }
            Some(InputEvent::Error(e)) => aside.say(format!("error: {e}")),
            _ => {}
        }
        let done = seconds > 0 && start.elapsed() >= Duration::from_secs(seconds);
        if Instant::now() >= next || done {
            let Some(p) = &playback else {
                aside.say(format!(
                    "{:4.0} s: the sound card away (opened again when it is back)",
                    start.elapsed().as_secs_f64()
                ));
                next += Duration::from_secs(10);
                if done {
                    break;
                }
                continue;
            };
            let st = p.stats();
            aside.say(format!(
                "{:4.0} s: {} blocks in ({} ch {} Hz), {} frames out (device block {}), {}, correction {:+.1} ppm, underruns {}, pauses {}, dropped {:.0} ms, errors {}, {}{}{}",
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
                jumps(&st),
                through(&st),
                held_silent(&st),
            ));
            next += Duration::from_secs(10);
        }
        if done {
            break;
        }
    }
    aside.wait(Aside::END);
    identifier.stop();
    finish(playback, input);
}
