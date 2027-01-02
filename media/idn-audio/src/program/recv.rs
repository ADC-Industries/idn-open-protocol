//! `idn audio recv`: an IDN source played on a sound card; and the routable receiver
//! (`recv --routable`, and `mic`'s).

use super::{Aside, finish};
use crate::card_margin::{CardHistory, MarginSettings};
use crate::kept_delays::{KeepSettings, KeptFile};
use crate::places::Places;
use crate::timed_recv::{Arrival, DelayMode, ReceiveSettings, Receiver};
use crate::{Playback, PlaybackConfig};
use idn_common::sync::LockOk as _;
use idn_open_protocol::discovery;
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
use idn_sound::delay::NetWait;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How a receiver plays (`crate::timed_recv`).
#[derive(Clone, Copy, Default)]
pub(super) struct Engine {
    /// How the delay is chosen, unless the site sets the receiver's.
    pub(super) mode: DelayMode,
    /// How the automatic delay's margin is taken from what the card showed.
    pub(super) margin: MarginSettings,
    /// How long the network is waited for, where the delay is not set.
    pub(super) net_wait: NetWait,
}

/// `--net-wait` and `--net-wait-ms`, as they are given.
#[derive(Default)]
pub(super) struct NetWaitArgs {
    mode: Option<String>,
    ms: Option<u32>,
}

impl NetWaitArgs {
    /// Takes `a` where it is one of the two.
    pub(super) fn take(&mut self, a: &str, args: &mut idn_open_protocol::cli::Args) -> bool {
        match a {
            "--net-wait" => self.mode = Some(args.value("--net-wait")),
            "--net-wait-ms" => self.ms = Some(args.value("--net-wait-ms")),
            _ => return false,
        }
        true
    }

    /// The setting they make. `set`: the whole delay is set by hand.
    pub(super) fn wait(&self, set: bool) -> Result<NetWait, String> {
        let mode = match (self.mode.as_deref(), self.ms) {
            (None, None) => return Ok(NetWait::Auto),
            (None, Some(_)) => {
                return Err("--net-wait-ms goes with --net-wait ceiling or fixed".into());
            }
            (Some(mode), _) => mode,
        };
        if set {
            return Err("--latency sets the whole delay: --net-wait does not go with it".into());
        }
        let wait =
            NetWait::of(mode, self.ms.unwrap_or(0)).map_err(|e| format!("--net-wait: {e}"))?;
        match (wait, self.ms) {
            (NetWait::Ceiling(_) | NetWait::Fixed(_), None) => {
                Err(format!("--net-wait {mode} needs --net-wait-ms MS"))
            }
            (NetWait::Auto, Some(_)) => {
                Err("--net-wait-ms goes with --net-wait ceiling or fixed, not auto".into())
            }
            _ => Ok(wait),
        }
    }
}

/// What a receiver's card was found to do, in this run and those before, for the margin.
type Cards = Arc<Mutex<Option<(String, CardHistory)>>>;

impl Engine {
    /// How the delay is chosen, for the start line.
    fn words(&self) -> String {
        let mode = match self.mode {
            DelayMode::Auto => "the delay found, with a margin".into(),
            DelayMode::Lowest => "the lowest delay".into(),
            DelayMode::Set(ms) => format!("a delay of {ms} ms"),
        };
        match self.net_wait {
            NetWait::Auto => mode,
            NetWait::Ceiling(ns) => {
                format!("{mode}, at most {} ms for the network", ns / 1_000_000)
            }
            NetWait::Fixed(ns) => format!("{mode}, {} ms for the network", ns / 1_000_000),
        }
    }

    /// The receiver on the card just opened, its margin from what is known of the card.
    fn open(&self, playback: &Playback, cards: &Cards) -> Receiver {
        let device = playback.stats().device;
        let mut cards = cards.lock_ok();
        if cards.as_ref().is_none_or(|(name, _)| *name != device) {
            *cards = Some((device.clone(), CardHistory::open(&device, self.margin)));
        }
        let margin_ns = cards
            .as_ref()
            .map_or(self.margin.first_ns, |(_, history)| history.margin_ns());
        playback.receiver(ReceiveSettings {
            margin_ns,
            net_wait: self.net_wait,
            ..Default::default()
        })
    }
}

/// Keeps how late the card's calls came. Writes a file: not on a thread sound waits for.
fn keep(cards: &Cards, late_ns: Option<i64>) {
    if let Some(late_ns) = late_ns
        && let Some((device, history)) = cards.lock_ok().as_mut()
        && let Err(e) = history.note(late_ns)
    {
        idn_open_protocol::log::log(&format!(
            "audio playback: {device:?}: how evenly it runs is not kept: {e}"
        ));
    }
}

/// How often what was learned of the sources' paths is looked at, to be kept.
const KEEP_EVERY: Duration = Duration::from_secs(60);

/// Keeps what the receiver has learned of its sources' paths. Writes a file: not on a
/// thread sound waits for.
fn keep_delays(delays: &Mutex<KeptFile>, receiver: Option<&Receiver>, at_end: bool) {
    let now_s = idn_common::epoch::secs();
    let learned = receiver.map_or_else(Vec::new, |r| r.learned(now_s));
    if let Err(e) = delays.lock_ok().note(learned, now_s, at_end) {
        idn_open_protocol::log::log(&format!(
            "audio: what the sources' delays are is not kept: {e}"
        ));
    }
}

/// `recv --routable`: a receiver on the Node, playing whatever is routed to it
/// (spec/extensions/idn-routing.md §A.8), registered as `kind`. Its device lost (a USB
/// interface unplugged) is opened again when it comes back (`crate::reopen`), and the
/// transmitters go on there at their delays.
#[allow(clippy::too_many_arguments)]
pub(super) fn recv_routable(
    name: &str,
    cfg: &PlaybackConfig,
    channels: Option<u16>,
    lossless: bool,
    seconds: u64,
    engine: Engine,
    kind: idn_open_protocol::node::routing::ReceiverKind,
    identifier: crate::identify::Identifier,
) {
    use idn_open_protocol::node::routing::{AudioReceiver, Router, RouterConfig, RouterEvent};
    let fail = |m: String| -> ! {
        idn_common::err_line!("idn-audio: {m}");
        // The stop hooks first: a virtual device made for it (mic's microphone) is taken
        // out of the sound server, not left there recording silence.
        idn_open_protocol::shutdown::run_hooks();
        idn_common::log::exit(1)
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
    idn_common::tool_line!(
        "receiver {name:?}: {n} of {:?}'s {} channels ({} Hz), {}; routes: {}",
        st.device,
        dev_ch,
        st.device_rate,
        engine.words(),
        rx.routes().len()
    );
    // All sound is played by its place on the sample timeline, the source's own or counted
    // here (`None`: the device is away).
    let cards = Cards::default();
    let timed: Arc<Mutex<Option<Receiver>>> =
        Arc::new(Mutex::new(Some(engine.open(first, &cards))));
    // What each source's path was found to need, from this receiver's runs before.
    let delays = Arc::new(Mutex::new(KeptFile::open(
        name,
        KeepSettings::default(),
        idn_common::epoch::secs(),
    )));
    let of = timed.lock_ok().clone();
    if let Some(receiver) = of {
        receiver.set_kept(delays.lock_ok().list().to_vec());
    }
    // (Also when the program is told to stop.)
    let _keep_at_stop = {
        let (delays, timed) = (delays.clone(), timed.clone());
        idn_open_protocol::shutdown::register(move || {
            let receiver = timed.lock_ok().clone();
            keep_delays(&delays, receiver.as_ref(), true);
        })
    };
    // Each route's playout to the Node, for its status and the Site Manager's.
    let of = timed.clone();
    rx.playouts_from(move |tx| {
        let receiver = of.lock_ok().clone();
        receiver?.playout(tx)
    });
    // Its need to the site and the site's floor for it (§A.14). (A delay set by hand has none
    // and follows none.)
    let of = timed.clone();
    rx.need_from(move |floor| {
        let receiver = of.lock_ok().clone()?;
        receiver.follow_floor(floor);
        receiver.need_ms().map(|ms| ms.ceil() as u32)
    });
    let aside = Aside::start();
    let router = {
        let timed = timed.clone();
        let places = Mutex::new(Places::default());
        let (identifier, aside) = (identifier.clone(), aside.clone());
        Router::start(
            node.clone(),
            rx.clone(),
            // Transmitters' requests are shown (below): `identify/1` announced.
            RouterConfig {
                lossless,
                identify: true,
                ..Default::default()
            },
            move |ev| match ev {
                RouterEvent::Block(b) => {
                    // (The device away: the block dropped, its samples counted all the same.)
                    let (now, clock) = crate::timed::now();
                    let account = places.lock_ok().of(b.tx, b.audio, now);
                    let receiver = timed.lock_ok().clone();
                    if let Some(receiver) = receiver {
                        let arrival = Arrival {
                            source: b.tx,
                            account: &account,
                            trip: b.audio.trip,
                            channels: &b.audio.channels,
                            numbers: b.numbers,
                            map: b.map,
                            // The site's figure for the receiver is one set by hand (§A.12).
                            mode: b.latency_ms.map_or(engine.mode, DelayMode::Set),
                        };
                        receiver.arrived_at(&arrival, now, clock);
                    }
                }
                RouterEvent::Connected(tx) => places.lock_ok().connected(tx),
                RouterEvent::Gone(tx) => {
                    if let Some(receiver) = &*timed.lock_ok() {
                        receiver.gone(tx);
                    }
                    places.lock_ok().gone(tx);
                }
                // A transmitter asks this receiver to identify itself: it plays sound, so
                // the tone when asked, on its channels only, on the device as it is now.
                // (Aside: it writes a line and starts threads, and that transmitter's
                // blocks wait for this handler.)
                RouterEvent::Identify { tx, identify } => {
                    let receiver = timed.lock_ok().clone();
                    let (identifier, tx) = (identifier.clone(), tx.to_owned());
                    aside.run(move || {
                        identifier.act(&tx, identify, receiver.as_ref().map(|r| (r, n)));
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
    let mut keep_next = Instant::now() + KEEP_EVERY;
    loop {
        std::thread::sleep(Duration::from_millis(100));
        // The device lost (unplugged) or not open: opened again once it is back.
        let (lost, moved) = match &playback {
            Some(p) => (
                p.status().state == crate::DeviceState::Lost,
                p.clock().is_some_and(|c| c.0 > 0),
            ),
            None => (true, true),
        };
        if again.due(lost, moved) {
            let gone = timed.lock_ok().take();
            if let Some(receiver) = &gone {
                keep_delays(&delays, Some(receiver), false);
            }
            drop(gone);
            // The old one closed first (a driver may take one at a time).
            playback = None;
            let line = match Playback::start(cfg) {
                Ok(p) => {
                    let receiver = engine.open(&p, &cards);
                    receiver.set_kept(delays.lock_ok().list().to_vec());
                    *timed.lock_ok() = Some(receiver);
                    let line = format!("receiver {name:?}: {:?} opened again", p.stats().device);
                    playback = Some(p);
                    line
                }
                Err(e) => format!("receiver {name:?}: the sound card: {e} (tried again later)"),
            };
            again.opened();
            if again.say(&line) {
                idn_common::tool_line!("{line}");
            }
        }
        let done = seconds > 0 && start.elapsed() >= Duration::from_secs(seconds);
        if Instant::now() >= keep_next || done {
            let receiver = timed.lock_ok().clone();
            keep_delays(&delays, receiver.as_ref(), done);
            // (For a source that goes and comes back in this run.)
            if let Some(receiver) = receiver {
                receiver.set_kept(delays.lock_ok().list().to_vec());
            }
            keep_next = Instant::now() + KEEP_EVERY;
        }
        if Instant::now() >= next || done {
            let routes = rx.routes();
            idn_common::tool_line!(
                "{:4.0} s: {} route(s){}",
                start.elapsed().as_secs_f64(),
                routes.len(),
                if playback.is_none() {
                    ", the sound card away (opened again when it is back)"
                } else {
                    ""
                }
            );
            let receiver = timed.lock_ok().clone();
            if let Some(receiver) = receiver {
                for (tx, line) in receiver.lines() {
                    idn_common::tool_line!("      {tx}: {line}");
                }
                keep(&cards, receiver.calls_late_ns());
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
    drop(playback);
}

/// Each of `channels` channels onto the card's of the same number, a lone one onto the first
/// two. (The receiver leaves out what the card does not have.)
fn one_to_one(channels: usize, map: &mut Vec<(usize, u16)>) {
    map.clear();
    map.extend((0..channels).map_while(|c| Some((c, u16::try_from(c).ok()?))));
    if channels == 1 {
        map.push((0, 1));
    }
}

pub(super) fn recv(mut args: idn_open_protocol::cli::Args) {
    let mut cfg = PlaybackConfig::default();
    let (mut source, mut server, mut seconds, mut lossless) =
        (None::<String>, None::<String>, 0u64, true);
    let (mut routable, mut channels) = (None::<String>, None::<u16>);
    let (mut latency, mut low_latency, mut ultra) = (None::<u32>, false, false);
    let (mut led, mut blink_ms) = (None::<String>, crate::identify::BLINK_MS);
    let mut margin = MarginSettings::default();
    let mut net_wait = NetWaitArgs::default();
    let mut secure = idn_open_protocol::cli::SecureArgs::default();
    while let Some(a) = args.next() {
        if secure.take(&a, &mut args) || net_wait.take(&a, &mut args) {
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
            "--margin-most" => {
                margin.most_ns = i64::from(args.value::<u32>("--margin-most")) * 1_000_000
            }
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
    // A delay set by hand is that delay, the two low modes take what the path needs and no
    // more, and with none of them there is a margin on top.
    let engine = Engine {
        mode: match latency {
            Some(ms) => DelayMode::Set(ms),
            None if ultra || low_latency => DelayMode::Lowest,
            None => DelayMode::Auto,
        },
        margin,
        net_wait: (net_wait.wait(latency.is_some())).unwrap_or_else(|e| args.fail(&e)),
    };
    // The device is opened as for 10 ms (R.14 stage 2), ultra-low (§A.12) for 2 ms and with
    // a small buffer, unless --latency / --device-buffer say otherwise.
    cfg.latency_ms = latency.unwrap_or(if ultra { 2 } else { 10 });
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
            engine,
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
        idn_common::err_line!("{e}");
        idn_common::log::exit(1)
    }));
    let input = Input::open(InputConfig {
        discovery_server: server,
        secure: secure_cfg,
        lossless_audio: lossless,
        kind: Some(idn_open_protocol::node::routing::ReceiverKind::SoundCard),
        // The source's requests are shown (below): `identify/1` announced.
        identify: true,
        // Sound alone: no pictures asked for, and the threads that read it are sound
        // threads.
        receive_video: false,
        ..InputConfig::new(&source)
    })
    .unwrap_or_else(|e| args.fail(&format!("input: {e}")));
    let st = playback.as_ref().expect("just opened").stats();
    idn_common::tool_line!(
        "playing {source:?} on {:?} ({} ch {} Hz), {}",
        st.device,
        st.device_channels,
        st.device_rate,
        engine.words()
    );
    idn_open_protocol::shutdown::install();
    let (start, mut next) = (Instant::now(), Instant::now() + Duration::from_secs(10));
    // (For looking at the sound closely: its line each second.)
    let fast = idn_common::switches::on("IDN_SOUND_STATUS_FAST");
    if fast {
        next = start + Duration::from_secs(1);
    }
    // The source asking this receiver to identify itself: it plays sound, so the tone
    // when asked.
    let identifier = crate::identify::Identifier::new(led, blink_ms);
    // This thread pushes the sound: its lines are written on another.
    let aside = Aside::start();
    // The device lost (a USB interface unplugged): opened again once it is back.
    let mut again = crate::reopen::Reopen::default();
    // Blocks are played by their place on the sample timeline, their own or counted here.
    let mut places = Places::default();
    let mut map: Vec<(usize, u16)> = Vec::new();
    let cards = Cards::default();
    // (`None` while the device is away.)
    let mut timed: Option<Receiver> = playback.as_ref().map(|p| engine.open(p, &cards));
    // This thread hands each block to the engine: a sound thread as the others on the block's
    // way (its lines are written on another).
    idn_common::rt::sound_thread(idn_common::rt::Ask::FromCallback);
    loop {
        let (lost, moved) = match &playback {
            Some(p) => (
                p.status().state == crate::DeviceState::Lost,
                p.clock().is_some_and(|c| c.0 > 0),
            ),
            None => (true, true),
        };
        if again.due(lost, moved) {
            // The old one closed first (a driver may take one at a time).
            playback = None;
            timed = None;
            let line = match Playback::start(&cfg) {
                Ok(p) => {
                    let line = format!("{:?} opened again", p.stats().device);
                    timed = Some(engine.open(&p, &cards));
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
            let receiver = timed.clone();
            let (identifier, source) = (identifier.clone(), source.clone());
            aside.run(move || {
                let sound = receiver.as_ref().map(|r| (r, r.channels()));
                identifier.act(&source, i, sound);
            });
        }
        match input.recv(Duration::from_millis(100)) {
            Some(InputEvent::Audio(a)) => {
                if let Some(receiver) = &timed {
                    let (now, clock) = crate::timed::now();
                    let account = places.of(&source, &a, now);
                    one_to_one(a.channels.len(), &mut map);
                    let arrival = Arrival {
                        source: &source,
                        account: &account,
                        trip: a.trip,
                        channels: &a.channels,
                        numbers: None,
                        map: &map,
                        mode: engine.mode,
                    };
                    receiver.arrived_at(&arrival, now, clock);
                }
            }
            Some(InputEvent::State(s)) => {
                if matches!(s, ConnectionState::Connected(_)) {
                    places.connected(&source);
                }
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
            let at_s = start.elapsed().as_secs_f64();
            if let (Some(p), Some(receiver)) = (&playback, &timed) {
                let st = p.stats();
                let (cards, late_ns) = (cards.clone(), receiver.calls_late_ns());
                aside.run(move || keep(&cards, late_ns));
                // (The source's: the receiver's own tone may be beside it. None while nothing
                // has come from it: the card's own figures alone.)
                let line = receiver.lines().into_iter().rfind(|(of, _)| *of == source);
                aside.say(format!(
                    "{at_s:4.0} s: {} frames out (device block {}), card errors {}; {}",
                    st.frames_out,
                    st.device_block,
                    st.errors,
                    line.map_or_else(|| "nothing played yet".to_owned(), |(_, l)| l),
                ));
            } else {
                aside.say(format!(
                    "{at_s:4.0} s: the sound card away (opened again when it is back)"
                ));
            }
            next += Duration::from_secs(if fast { 1 } else { 10 });
        }
        if done {
            break;
        }
    }
    aside.wait(Aside::END);
    identifier.stop();
    finish(playback, input);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timed_recv::ends;
    use idn_open_protocol::input::AudioIn;
    use idn_open_protocol::media::AudioHeader;
    use idn_sound::time::{Account, Clock, Ns, start_of};

    const RATE: u32 = 48_000;
    /// A source's block: 10 ms.
    const LEN: i64 = 480;
    /// The card's: 5 ms.
    const CARD: i64 = 240;
    /// How long after its call the card's block is heard.
    const LATENCY_NS: i64 = 5_000_000;
    /// When everything begins, in samples of this machine's timeline.
    const BASE: i64 = 1_000 * 48_000;
    /// What each sample is higher than the one before: a sample's value says which it is.
    const RISE: f64 = 1.0 / 400_000.0;
    const HERE: Clock = Clock::Own(7);

    /// A block of a source as an input gives it, without its place on the timeline.
    fn block(stamp: i64, row: Vec<f32>) -> AudioIn {
        let header = AudioHeader {
            fourcc: AudioHeader::FOWT,
            samples: row.len() as u32,
            channels: 1,
            sample_rate: RATE,
            timecode: stamp,
            timestamp: stamp,
            metadata: None,
            account: None,
        };
        AudioIn::new(header, vec![row], "test", Instant::now())
    }

    /// Six seconds of a source without numbers, received at a delay of 40 ms set by hand.
    /// After three seconds `gap_ms` of its sound are lost, and its stamps are `jump_ms`
    /// ahead. How many samples what is heard lies behind what is being taken, in the third
    /// second and the last two, and the samples missing.
    fn played(stamped: bool, gap_ms: i64, jump_ms: i64) -> (Vec<i64>, u64) {
        let (receiver, mut out) = ends(RATE, 2, ReceiveSettings::default());
        let mut places = Places::default();
        let (mut behind, mut b) = (Vec::new(), 0i64);
        for k in 0..6 * i64::from(RATE) / CARD {
            let now = start_of(BASE + k * CARD, RATE);
            loop {
                let (later, ahead) = if b >= 300 { (gap_ms, jump_ms) } else { (0, 0) };
                let taken = b * LEN + later * 48;
                let arrives = start_of(BASE + taken + LEN, RATE) + 1_000_000;
                if arrives > now {
                    break;
                }
                // (In 100 ns, of a clock far from this machine's; 0: none.)
                let stamp = (1_700_000_000_000 + b * 10 + later + ahead) * 10_000;
                let row = (0..LEN).map(|i| ((taken + i) as f64 * RISE) as f32);
                let a = block(if stamped { stamp } else { 0 }, row.collect());
                let account = places.of("CAM (other)", &a, arrives);
                let arrival = Arrival {
                    source: "CAM (other)",
                    account: &account,
                    trip: a.trip,
                    channels: &a.channels,
                    numbers: None,
                    map: &[(0, 0)],
                    mode: DelayMode::Set(40),
                };
                receiver.arrived_at(&arrival, arrives, HERE);
                b += 1;
            }
            let mut mix = vec![0f32; 2 * CARD as usize];
            out.add_at(&mut mix, 2, LATENCY_NS, now, HERE);
            let ms = k * CARD * 1_000 / i64::from(RATE);
            if (2_000..2_900).contains(&ms) || ms >= 4_000 {
                let heard = k * CARD + LATENCY_NS * i64::from(RATE) / 1_000_000_000;
                behind.push(heard - (f64::from(mix[0]) / RISE).round() as i64);
            }
        }
        let p = receiver.playout("CAM (other)").expect("it plays");
        (behind, p.missing_samples)
    }

    /// A source without numbers is played at the delay set, as one with numbers is: its
    /// even blocks without a break, stamped or not; what comes after a hole of 50 ms in its
    /// stamps at the same delay as before; and what comes after they jumped by 2 s too,
    /// once its new count could be placed.
    #[test]
    fn a_source_without_numbers_is_played_at_its_delay() {
        for (stamped, gap_ms, jump_ms, missing) in [
            (true, 0, 0, 0..=0),
            (false, 0, 0, 0..=0),
            (true, 50, 0, 2_300..=2_900),
            (true, 0, 2_000, 0..=9_000),
        ] {
            let what = format!("stamped {stamped}, gap {gap_ms} ms, jump {jump_ms} ms");
            let (behind, lost) = played(stamped, gap_ms, jump_ms);
            let (least, most) = (behind.iter().min().unwrap(), behind.iter().max().unwrap());
            // 40 ms, and the 1 ms its blocks take to come, which nothing here can know.
            assert!(
                *least > 1_920 && *most < 2_016,
                "{what}: {least} to {most} behind"
            );
            assert!(missing.contains(&lost), "{what}: {lost} missing");
        }
    }

    /// The two arguments make one setting: none is the automatic one, a mode with a figure
    /// needs it, the automatic one takes none, and neither goes with a whole delay set by hand.
    #[test]
    fn the_wait_for_the_network_as_arguments() {
        let given = |mode: Option<&str>, ms| NetWaitArgs {
            mode: mode.map(str::to_owned),
            ms,
        };
        assert_eq!(given(None, None).wait(true), Ok(NetWait::Auto));
        assert_eq!(given(Some("auto"), None).wait(false), Ok(NetWait::Auto));
        let fixed = given(Some("fixed"), Some(12));
        assert_eq!(fixed.wait(false), Ok(NetWait::Fixed(12_000_000)));
        assert!(fixed.wait(true).is_err());
        for wrong in [
            given(None, Some(5)),
            given(Some("ceiling"), None),
            given(Some("fixed"), Some(NetWait::MOST_MS + 1)),
            given(Some("never"), Some(5)),
        ] {
            assert!(wrong.wait(false).is_err());
        }
        // A figure the automatic one has no use for is not passed over in silence.
        let e = given(Some("auto"), Some(5)).wait(false).unwrap_err();
        assert!(e.contains("--net-wait-ms") && e.contains("not auto"), "{e}");
    }

    /// A block's own numbers are taken as they are; sources without any are counted each
    /// for itself, and one that went begins a new count.
    #[test]
    fn each_source_has_its_own_count() {
        let mut places = Places::default();
        let mut a = block(0, vec![0.0; 480]);
        let first = places.of("A", &a, 0);
        assert_eq!((first.first, places.of("A", &a, 0).first), (0, 480));
        let other = places.of("B", &a, 0);
        assert_eq!(other.first, 0);
        assert_ne!(other.clock, first.clock);
        places.gone("A");
        assert_eq!(places.of("A", &a, 0).first, 0);
        // Connected to again it goes on, unless some of its sound is missing then.
        for (missing_ms, goes_on) in [(0, true), (100, false)] {
            let mut places = Places::default();
            let first = places.of("A", &a, 0);
            places.connected("A");
            let next = places.of("A", &a, Ns::from(10 + missing_ms) * 1_000_000);
            assert_eq!(next.clock == first.clock, goes_on, "{missing_ms} ms");
        }
        let own = Account::taken(96, RATE, Clock::Site(3));
        a.account = Some(own);
        assert_eq!(places.of("B", &a, 0), own);
    }
}
