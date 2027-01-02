//! `idn-codec ingest`: a stream (SRT, RTMP, HLS) taken in as a source. Its address comes
//! from the environment (`IDN_CODEC_INGEST_URL`), never the command line, which every
//! user of the machine can read: it often holds a password or a stream key.

use super::*;

pub(super) fn ingest(mut args: idn_open_protocol::cli::Args) {
    use idn_ffmpeg::ingest::{Ingest, IngestConfig, MAX_CHANNELS};
    let (mut name, mut port, mut secs, mut mdns, mut no_node) =
        (None::<String>, 0u16, u64::MAX, None, false);
    let mut status = false;
    let mut cfg = IngestConfig::default();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--name" => name = Some(args.value("--name")),
            "--port" => port = args.value("--port"),
            "--no-pass-through" => cfg.pass_through = false,
            "--8-bit" => cfg.ten_bit = false,
            "--timeout" => cfg.timeout = Duration::from_secs(args.value::<u64>("--timeout").max(1)),
            "--channels" => {
                cfg.channels = args.value("--channels");
                if !(1..=MAX_CHANNELS).contains(&cfg.channels) {
                    args.fail(&format!("--channels: 1 to {MAX_CHANNELS}"));
                }
            }
            "--seconds" => secs = args.value("--seconds"),
            "--no-mdns" => mdns = Some(false),
            "--no-node" => no_node = true,
            // For the program that started it (the switcher's stream inputs, §S.22).
            "--status" => status = true,
            "--parent-pipe" => {
                std::thread::spawn(|| {
                    let mut buf = [0u8; 64];
                    let mut stdin = std::io::stdin();
                    while std::io::Read::read(&mut stdin, &mut buf).is_ok_and(|n| n > 0) {}
                    idn_common::log::exit(0);
                });
            }
            // (Not repeated in the message: it may hold a key.)
            s if s.contains("://") => args
                .fail("the stream's address goes in IDN_CODEC_INGEST_URL, not on the command line"),
            _ => args.help(),
        }
    }
    let url = idn_common::switches::value("IDN_CODEC_INGEST_URL")
        .filter(|u| u.contains("://"))
        .unwrap_or_else(|| {
            args.fail(
                "IDN_CODEC_INGEST_URL: a stream's address, e.g. srt://0.0.0.0:9000?mode=listener&passphrase=…",
            )
        });
    // All that is ever shown of it: its scheme and host.
    let shown = idn_common::text::url_host_only(&url);
    // Named after where it comes from unless --name says.
    let name = name.unwrap_or_else(|| {
        let (scheme, rest) = shown.split_once("://").unwrap_or(("stream", ""));
        let host = rest.split('/').next().unwrap_or("");
        format!("{} {host}", scheme.to_uppercase())
            .trim()
            .to_owned()
    });
    let node = (!no_node)
        .then(|| {
            // (For the program that started it, as its other states.)
            let said = |why: &str| {
                idn_common::err_line!(
                    "{}",
                    idn_open_protocol::cli::waiting_for_node("idn ingest", why)
                );
                if status {
                    let state = format!("waiting: the IDN Node doesn't answer ({why})");
                    idn_common::err_line!("status {}", serde_json::json!({ "state": state }));
                }
            };
            idn_open_protocol::cli::node_to_send_with("idn ingest", said, || false)
        })
        .flatten();
    let ff = Arc::new(Ffmpeg::probe());
    let p = Publisher::new(PublisherConfig {
        mdns,
        secure: node.as_ref().map(|n| n.secure_config()),
        ..Default::default()
    })
    .unwrap_or_else(|e| args.fail(&format!("publisher: {e}")));
    let i = Ingest::start(
        &p,
        OutputConfig {
            port,
            ..OutputConfig::new(&name)
        },
        &url,
        ff,
        cfg,
    )
    .unwrap_or_else(|e| args.fail(&e.to_string()));
    idn_common::err_line!(
        "taking in {shown} as \"{}\" on port {}",
        i.output().name(),
        i.output().port()
    );
    let start = Instant::now();
    let (mut said, mut said_at) = (String::new(), Instant::now());
    while start.elapsed() < Duration::from_secs(secs) {
        std::thread::sleep(Duration::from_secs(1));
        let st = i.status();
        if status {
            idn_common::err_line!(
                "status {}",
                serde_json::json!({
                    "state": st.state, "video": st.video, "pictures": st.pictures,
                    "reconnects": st.reconnects, "refused": st.refused,
                    "receivers": i.output().receivers(),
                    "port": i.output().port(), "name": i.output().name(),
                    "source_channels": st.source_channels, "sent_channels": st.sent_channels,
                    "layout": st.layout,
                })
            );
            continue;
        }
        // On a change of state, else every 10 s.
        if st.state == said && said_at.elapsed() < Duration::from_secs(10) {
            continue;
        }
        (said, said_at) = (st.state.clone(), Instant::now());
        let line = format!(
            "{} | {} | pass-through: {} | sound: {} | {} pictures, {} receiver(s), {} reconnect(s)",
            st.state,
            st.video.as_deref().unwrap_or("-"),
            match &st.pass_through {
                Some(Ok(c)) => c.name().to_owned(),
                Some(Err(e)) => format!("no ({e})"),
                None => "-".into(),
            },
            match (st.source_channels, st.sent_channels) {
                (Some(has), Some(sent)) => format!("{has} channel(s), sent as {sent}"),
                _ => "-".into(),
            },
            st.pictures,
            i.output().receivers(),
            st.reconnects
        );
        idn_common::err_line!("{line}");
    }
}
