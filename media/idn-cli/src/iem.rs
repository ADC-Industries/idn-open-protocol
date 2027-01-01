//! `idn iem listen`: the phone mixing library (idn-iem.md §I.8) as a test listener on a
//! computer: a desk's IEM mix on the sound card, its status once a second. (A phone's
//! talkback goes through IDN Voice, idn-iem.md §I.8.5, not the desk.)

use idn_iem::receiver::{Config, NetWait, Receiver, Transport, Trust};
use std::time::{Duration, Instant};

const USAGE: &str = "usage: idn iem listen --desk HOST[:PORT] [--token TOKEN | --token - | env IDN_TOKEN]\n\
\x20                      [--mix ID] [--multicast | --unicast] [--ca FILE [--machine FP] | --fingerprint SHA256 | --plain]\n\
\x20                      [--buffer MS] [--net-wait auto|ceiling|fixed] [--net-wait-ms MS] [--device NAME] [--no-sound] [--seconds N]\n\
A desk's IEM mix (spec/extensions/idn-iem.md) on this computer, as a phone takes it.\n\
\x20\x20--desk HOST[:PORT]   the desk (no port: 29214 on its own machine, 29215 with --ca/--fingerprint)\n\
\x20\x20--token TOKEN        a site token for the desk (iem:<mix>, control or read); - reads it\n\
\x20\x20                     from standard input (process listings show arguments)\n\
\x20\x20--mix ID             the mix to follow (an iem:<mix> token names its own)\n\
\x20\x20--multicast/--unicast  how the flow comes (default: multicast when it arrives, else unicast)\n\
\x20\x20--ca FILE            the desk's certificate or the site CA (DER or PEM): HTTPS, pinned\n\
\x20\x20--machine FP         with the site CA: the desk's machine, by its fingerprint in the site's\n\
\x20\x20                     list (without it any machine of the site is taken for the desk)\n\
\x20\x20--fingerprint FP     the desk's certificate's SHA-256 (as the desk prints it): HTTPS\n\
\x20\x20--plain              UNSAFE: a desk on another machine without its certificate pinned, over\n\
\x20\x20                     plain HTTP; the token and the session's keys cross the network in\n\
\x20\x20                     clear. For a network of your own you trust\n\
\x20\x20--buffer MS          the jitter buffer's start (default 15)\n\
\x20\x20--net-wait MODE      how long the network is waited for: auto (as learned), ceiling (the same,\n\
\x20\x20                     never longer than --net-wait-ms; the default) or fixed (always exactly\n\
\x20\x20                     that); what comes later is covered and counted late\n\
\x20\x20--net-wait-ms MS     its figure (0 to 1000, default 95)\n\
\x20\x20--device NAME        the sound output (a part of its name)\n\
\x20\x20--no-sound           no sound card: the mix rendered and dropped (status only)\n\
\x20\x20--seconds N          stop after N seconds";

pub fn main() -> std::io::Result<()> {
    let mut args = idn_open_protocol::cli::Args::new(USAGE);
    let mut cfg = Config::default();
    let (mut no_sound, mut device, mut seconds) = (false, None::<String>, None::<u64>);
    let mut listen = false;
    let (mut net_wait, mut net_wait_ms) = (None::<String>, None::<u32>);
    let mut token = idn_common::switches::value("IDN_TOKEN");
    while let Some(a) = args.next() {
        match a.as_str() {
            "listen" => listen = true,
            "--desk" => cfg.desk = args.value("--desk"),
            "--token" => token = Some(args.value("--token")),
            "--mix" => cfg.mix = Some(args.value("--mix")),
            "--multicast" => cfg.transport = Transport::Multicast,
            "--unicast" => cfg.transport = Transport::Unicast,
            "--ca" => {
                let path: String = args.value("--ca");
                let b = std::fs::read(&path)
                    .unwrap_or_else(|e| args.fail(&format!("--ca {path}: {e}")));
                cfg.trust = Some(
                    Trust::from_file_bytes(&b)
                        .unwrap_or_else(|e| args.fail(&format!("--ca {path}: {e}"))),
                );
            }
            "--fingerprint" => cfg.trust = Some(Trust::Sha256(args.value("--fingerprint"))),
            "--machine" => cfg.machine = Some(args.value("--machine")),
            "--plain" => cfg.plain = true,
            "--buffer" => cfg.buffer_ms = args.value("--buffer"),
            "--net-wait" => net_wait = Some(args.value("--net-wait")),
            "--net-wait-ms" => net_wait_ms = Some(args.value("--net-wait-ms")),
            "--device" => device = Some(args.value("--device")),
            "--no-sound" => no_sound = true,
            "--seconds" => seconds = Some(args.value("--seconds")),
            "-h" | "--help" => args.help(),
            s => args.fail(&format!("unexpected argument: {s}")),
        }
    }
    if !listen {
        args.fail("idn iem: listen is the only command");
    }
    if cfg.desk.is_empty() {
        args.fail("--desk is required");
    }
    // (With a certificate pinned it is HTTPS: one of the two was meant.)
    if cfg.plain && cfg.trust.is_some() {
        args.fail("--plain, or --ca/--fingerprint: not both");
    }
    if net_wait.is_some() || net_wait_ms.is_some() {
        let usual = cfg.net_wait;
        let ms = net_wait_ms.unwrap_or((usual.most_ns().unwrap_or(0) / 1_000_000) as u32);
        cfg.net_wait = NetWait::of(net_wait.as_deref().unwrap_or(usual.name()), ms)
            .unwrap_or_else(|e| args.fail(&e));
    }
    if token.as_deref() == Some("-") {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        token = Some(line.trim().to_owned());
    }
    cfg.token = token.unwrap_or_default();
    let rx = Receiver::connect(cfg).map_err(|e| std::io::Error::other(e.to_string()))?;
    let st = rx.status();
    idn_common::tool_line!(
        "idn iem: {} (mix {}), {} channels, {}",
        st.desk,
        st.mix.as_deref().unwrap_or("?"),
        rx.channels().len(),
        st.transport.name()
    );
    for c in rx.channels() {
        let side = c.side.map_or(String::new(), |s| format!(" {s:?}"));
        idn_common::tool_line!("  ch {:>2}  {}{side}", c.id, c.name);
    }
    // The sound card, or nothing at the sound card's pace.
    let _player = if no_sound {
        let r = rx.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut buf = vec![0f32; 480];
            for k in 1u64..=u64::MAX {
                r.render(&mut buf);
                let next = start + Duration::from_micros(5000 * k);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        None
    } else {
        let p =
            idn_iem::play::Player::start(&rx, device.as_deref()).map_err(std::io::Error::other)?;
        idn_common::tool_line!("playing on {} ({} Hz, {} ch)", p.device, p.rate, p.channels);
        Some(p)
    };
    let start = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        while let Some(e) = rx.next_event(Duration::ZERO) {
            idn_common::tool_line!("event: {}", e.to_json());
        }
        let s = rx.status();
        let stopped = rx.output_stopped();
        idn_common::tool_line!(
            "{} {:<9} buffer {:>5.1} ms (target {:>4.1}, network {:.1}, learned {:.1})  loss {:>4.1}%  rtt {}  latency ~{:.0} ms  \
             concealed {}  late {}  desk late {}  held up {:.1} ms  dead {}  output errors {}{}{}",
            word(s.connected, stopped.is_some()),
            s.transport.name(),
            s.buffer_ms,
            s.target_ms,
            s.net_ms,
            s.net_learned_ms,
            s.loss_pct,
            s.rtt_ms.map_or("?".into(), |r| format!("{r:.1} ms")),
            s.latency_ms,
            s.counters.concealed,
            s.counters.late,
            s.counters.desk_late,
            s.brief_ms,
            s.dead_moments,
            s.output_errors,
            clock(s.clock, s.clock_off_ms, s.way_or_clock_ms),
            stopped.map_or(String::new(), |why| {
                format!("  NOTHING HEARD, the sound output stopped: {why}")
            }),
        );
        if seconds.is_some_and(|n| start.elapsed() >= Duration::from_secs(n)) {
            rx.close();
            return Ok(());
        }
    }
}

/// The status line's words on the desk's clock: how it is taken, as the status names it (`?`
/// before the first frame), and how far off it is while it is not believed.
fn clock(name: &str, off_ms: Option<f32>, way_or_clock_ms: Option<f32>) -> String {
    let name = if name.is_empty() { "?" } else { name };
    let Some(off) = off_ms else {
        return format!("  clock {name}");
    };
    let lies = if off < 0.0 { "ahead" } else { "old" };
    let or = match way_or_clock_ms {
        Some(ms) => format!(", or the network takes longer than {ms:.0} ms"),
        None => String::new(),
    };
    format!("  clock {name} ({:.0} ms {lies}{or})", off.abs())
}

/// The status line's first word: `OK` only while the desk's sound comes and the sound
/// output takes it.
fn word(connected: bool, stopped: bool) -> &'static str {
    match (connected, stopped) {
        (false, _) => "WAIT",
        (true, true) => "STOP",
        (true, false) => "OK  ",
    }
}

#[cfg(test)]
mod tests {
    use super::{clock, word};

    /// How the desk's clock is taken is always said, how far off it is while it is not
    /// believed, and the network beside it where it may be that.
    #[test]
    fn the_status_line_says_how_the_desk_s_clock_is_taken() {
        assert_eq!(clock("", None, None), "  clock ?");
        assert_eq!(clock("measured", None, None), "  clock measured");
        assert_eq!(clock("estimated", None, None), "  clock estimated");
        let old = clock("not_believed", Some(153.2), None);
        assert_eq!(old, "  clock not_believed (153 ms old)");
        let ahead = clock("not_believed", Some(-17.0), None);
        assert_eq!(ahead, "  clock not_believed (17 ms ahead)");
        let either = clock("not_believed", Some(60.0), Some(50.0));
        assert!(either.contains("(60 ms old, or the network takes longer than 50 ms)"));
    }

    /// Never `OK` with a sound output that takes nothing.
    #[test]
    fn the_status_says_a_stopped_output() {
        assert_eq!(word(true, false), "OK  ");
        assert_eq!(word(true, true), "STOP");
        assert_eq!(word(false, false), "WAIT");
        assert_eq!(word(false, true), "WAIT");
    }
}
