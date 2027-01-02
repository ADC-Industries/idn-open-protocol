//! `idn-codec link`: a site link.

use super::*;

pub(super) fn link(mut args: idn_open_protocol::cli::Args) {
    use idn_ffmpeg::sitelink::{Gateway, LinkSettings, LinkStatus, RemoteLink};
    // Where the hand-offs meet (idn-node.md §N.14.2): the gateway listens there, the remote end dials
    // its IDN Node's relay (the Node gives it in IDN_SITE_LINK_RELAY).
    let (mut serve, mut at, mut secs) = (None::<bool>, None::<String>, u64::MAX);
    let (mut limit, mut groups, mut mbps, mut codec, mut server, mut name) = (
        None::<f64>,
        None::<String>,
        None::<f64>,
        None::<Codec>,
        None::<String>,
        String::from("Site link"),
    );
    let mut sec = idn_open_protocol::cli::SecureArgs::default();
    let mut site_server = None::<String>;
    let mut bits = None::<idn_ffmpeg::gateway::Bits>;
    let mut sound = None::<idn_ffmpeg::sitelink::SoundCoding>;
    let mut campus = Some(idn_open_protocol::discovery::ds::DEFAULT_PORT);
    // Sources straight from their machines at a remote end (idn-link.md §L.4.6).
    let mut direct = Some(idn_ffmpeg::sitelink::DIRECT_MBPS);
    while let Some(a) = args.next() {
        match a.as_str() {
            "serve" => serve = Some(true),
            "connect" => serve = Some(false),
            "--local" | "--via" => at = Some(args.value("--local|--via")),
            "--limit" => limit = Some(args.value("--limit")),
            "--groups" => groups = Some(args.value("--groups")),
            "--mbps" => mbps = Some(args.value("--mbps")),
            "--codec" => {
                let c: String = args.value("--codec");
                codec = (c != "auto").then(|| {
                    Codec::from_name(&c).unwrap_or_else(|| args.fail("--codec auto|h264|hevc|av1"))
                });
            }
            "--bits" => {
                let b: String = args.value("--bits");
                bits = Some(
                    idn_ffmpeg::gateway::Bits::from_name(&b)
                        .unwrap_or_else(|| args.fail("--bits auto|8|10")),
                );
            }
            "--discovery-server" => server = Some(args.value("--discovery-server")),
            "--site-server" => site_server = Some(args.value("--site-server")),
            "--campus-server" => {
                let v: String = args.value("--campus-server");
                campus = if v == "off" {
                    None
                } else {
                    Some(
                        v.parse()
                            .unwrap_or_else(|_| args.fail("--campus-server PORT|off")),
                    )
                };
            }
            "--direct" => {
                let v: String = args.value("--direct");
                direct = if v == "off" {
                    None
                } else {
                    Some(v.parse().unwrap_or_else(|_| args.fail("--direct MBPS|off")))
                };
            }
            "--seconds" => secs = args.value("--seconds"),
            "--name" => name = args.value("--name"),
            "--sound" => {
                let v: String = args.value("--sound");
                sound = Some(
                    idn_ffmpeg::sitelink::SoundCoding::from_name(&v)
                        .unwrap_or_else(|| args.fail("--sound auto|pcm|opus")),
                );
            }
            f if sec.take(f, &mut args) => {}
            _ => args.help(),
        }
    }
    let Some(serve) = serve else { args.help() };
    let secure = sec
        .config_with(&args, site_server.as_deref().or(server.as_deref()), &name, idn_open_protocol::trust::DeviceRole::App)
        .filter(|c| c.site.is_some())
        .unwrap_or_else(|| {
            // A state, not a mistake in the arguments: the reason alone (the Node's log).
            idn_common::err_line!("idn link: the site link needs this machine's site identity: enrol it with the site in the IDN Node (or --trust-dir DIR --discovery-server HOST)");
            idn_common::log::exit(4)
        });
    // The machine's Discovery Server (the IDN Node's setting) unless one is given.
    let server = server.or_else(|| {
        secure
            .site
            .as_ref()
            .and_then(|e| e.node_machine())
            .and_then(|m| m.discovery_server)
    });
    let mut s = LinkSettings::new(secure);
    if let Some(v) = sound {
        s.sound = v;
    }
    s.campus_server = campus;
    // The main site's end takes its own sources on its LAN.
    s.direct_mbps = direct.filter(|_| !serve);
    s.discovery_server = server;
    if let Some(v) = idn_common::switches::value("IDN_SITE_LINK_SOURCES") {
        s.sources_most = v
            .trim()
            .parse()
            .ok()
            .filter(|n| (1..=1024).contains(n))
            .unwrap_or_else(|| args.fail("IDN_SITE_LINK_SOURCES: a number of sources, 1 to 1024"));
    }
    if let Some(v) = idn_common::switches::value("IDN_SITE_LINK_SLEW_PPM") {
        s.times.slew_ppm = v
            .trim()
            .parse()
            .ok()
            .filter(|n| (10..=10_000).contains(n))
            .unwrap_or_else(|| args.fail("IDN_SITE_LINK_SLEW_PPM: 10 to 10000"));
    }
    if let Some(l) = limit {
        s.limit_mbps = l;
    }
    if let Some(g) = groups {
        s.groups = g
            .split(',')
            .map(|x| x.trim().to_owned())
            .filter(|x| !x.is_empty())
            .collect();
    }
    if let Some(m) = mbps {
        s.mbps_1080p = m;
    }
    s.codec = codec;
    if let Some(b) = bits {
        s.bits = b;
    }
    let ff = Arc::new(Ffmpeg::probe());
    let least = s.codec.unwrap_or(Codec::H264);
    let here = EncoderFactory::codecs(&*ff);
    if here.is_empty() || s.codec.is_some_and(|c| !here.contains(&c)) {
        match ff.cpu_h264().filter(|_| least == Codec::H264) {
            Some(b) => idn_common::err_line!(
                "idn link: no GPU H.264 encoder here: the CPU's ({b:?}) sends this side's sources"
            ),
            None => idn_common::err_line!(
                "idn link: no {} encoder here: this side can receive the far side's sources but not send its own (NDI|HX sources still cross)",
                least.name()
            ),
        }
    }
    // The status in the Node's report, for the Site Manager's "Linked sites" (idn-node.md §N.14.2).
    let node = (!sec.no_node && sec.trust_dir.is_none())
        .then(|| idn_open_protocol::node::Node::connect("idn link").ok())
        .flatten();
    let reg = node
        .as_ref()
        .and_then(|n| n.register("sitelink", "Site link", None).ok());
    let report = |role: &str, links: &[LinkStatus], note: &str| {
        if let Some(r) = &reg {
            let v = serde_json::json!({"role": role, "note": note, "links": links.iter().map(LinkStatus::to_json).collect::<Vec<_>>()});
            r.update(&[("status", &v.to_string())]);
        }
    };
    let show = |st: &[LinkStatus]| {
        for l in st {
            idn_common::err_line!(
                "{}: {} | {:.0} ms | out {:.1} / in {:.1} of {:.0} Mbit/s | sending {:?} | offered {} | receiving {:?}",
                l.peer,
                if l.connected {
                    "connected".to_owned()
                } else {
                    l.note.clone()
                },
                l.rtt_ms,
                l.out_mbps,
                l.in_mbps,
                l.limit_mbps,
                l.sending,
                l.offered.len(),
                l.receiving
            );
            for (source, why) in &l.refused {
                idn_common::err_line!("{}: {source}: {why}", l.peer);
            }
        }
    };
    // The hand-off's secret and place, from whoever started this (Site Manager or Node).
    let token = idn_common::switches::value("IDN_SITE_LINK_TOKEN").unwrap_or_default();
    let at = at
        .or_else(|| {
            (!serve)
                .then(|| idn_common::switches::value("IDN_SITE_LINK_RELAY"))
                .flatten()
        })
        .unwrap_or_else(|| "127.0.0.1:0".into());
    let at: std::net::SocketAddr = at
        .parse()
        .ok()
        .filter(|a: &std::net::SocketAddr| a.ip().is_loopback())
        .unwrap_or_else(|| args.fail("--local|--via: a loopback ADDRESS:PORT"));
    if token.is_empty() {
        idn_common::err_line!(
            "idn link: started by the Site Manager or the IDN Node only (IDN_SITE_LINK_TOKEN)"
        );
        idn_common::log::exit(2)
    }
    let start = Instant::now();
    if serve {
        let g = Arc::new(Gateway::serve_local(at, token, s, ff).unwrap_or_else(|e| {
            idn_common::err_line!("idn link: {at}: {e}");
            idn_common::log::exit(4)
        }));
        // Stopped: the remote sites hear so at once (and reconnect when it is back).
        let _closing = {
            let g = g.clone();
            idn_open_protocol::shutdown::register(move || {
                g.close();
                std::thread::sleep(Duration::from_millis(100));
            })
        };
        idn_common::err_line!("site gateway: hand-offs on 127.0.0.1:{}", g.port());
        while start.elapsed() < Duration::from_secs(secs) {
            std::thread::sleep(Duration::from_secs(5));
            let st = g.status();
            if st.is_empty() {
                idn_common::err_line!("no remote links connected");
            }
            show(&st);
            report("gateway", &st, "no remote links connected");
        }
    } else {
        let r = Arc::new(RemoteLink::connect_via(at, token, s, ff));
        let _closing = {
            let r = r.clone();
            idn_open_protocol::shutdown::register(move || {
                r.close();
                std::thread::sleep(Duration::from_millis(100));
            })
        };
        idn_common::err_line!("remote link through the IDN Node ({at})");
        while start.elapsed() < Duration::from_secs(secs) {
            std::thread::sleep(Duration::from_secs(5));
            let st = r.status();
            show(std::slice::from_ref(&st));
            report("remote", &[st], "");
        }
    }
}
