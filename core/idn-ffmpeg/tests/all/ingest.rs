//! Streams in (R.12; the switcher's stream inputs, idn-switcher.md §S.22): an RTMP server
//! that a sender pushes to, and an HLS stream paced by its own times rather than handed
//! on a segment at a time. Uses the `ffmpeg` command to make the streams.

use crate::common;
use common::free_port;

use idn_common::sync::LockOk as _;
use idn_ffmpeg::Ffmpeg;
use idn_ffmpeg::ingest::{Ingest, IngestConfig};
use idn_open_protocol::api::{OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::input::{Input, InputConfig, InputEvent};
use idn_open_protocol::link::LinkConfig;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn publisher() -> Publisher {
    Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap()
}

fn input(port: u16) -> Input {
    Input::open(InputConfig {
        link: Some(LinkConfig::ephemeral()),
        ..InputConfig::new(&format!("127.0.0.1:{port}"))
    })
    .unwrap()
}

/// When each picture came, over `secs` from the first; the first may take up to `wait`.
fn arrivals(rx: &Input, wait: Duration, secs: f64) -> Vec<f64> {
    let end = Instant::now() + wait;
    let mut first: Option<Instant> = None;
    let mut out = Vec::new();
    while first.map_or(Instant::now() < end, |t0| {
        t0.elapsed().as_secs_f64() <= secs
    }) {
        if let Some(InputEvent::Video(_)) = rx.recv(Duration::from_millis(20)) {
            let t0 = *first.get_or_insert_with(Instant::now);
            let t = t0.elapsed().as_secs_f64();
            if t > secs {
                break;
            }
            out.push(t);
        }
    }
    out
}

/// A child process stopped when the test ends.
struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// OBS's part: ffmpeg pushing a test picture to `rtmp://127.0.0.1:{port}/live/test` for
/// 15 s. Started again while nothing listens there yet (refused, ffmpeg gives up at once):
/// on a busy machine the server starts later than a fixed wait allows.
fn push(port: u16) -> Child {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let mut c = Child(
            std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-re",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=s=320x180:r=25",
                    "-t",
                    "15",
                ])
                .args(["-c:v", "libx264", "-g", "25", "-bf", "0", "-f", "flv"])
                .arg(format!("rtmp://127.0.0.1:{port}/live/test"))
                .spawn()
                .expect("ffmpeg"),
        );
        std::thread::sleep(Duration::from_millis(1000));
        if !matches!(c.0.try_wait(), Ok(Some(_))) || Instant::now() > end {
            return c;
        }
    }
}

#[test]
fn an_rtmp_server_takes_a_push() {
    let ff = Arc::new(Ffmpeg::probe());
    let port = free_port();
    let p = publisher();
    let ingest = Ingest::start(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Pushed")
        },
        &format!("rtmp://127.0.0.1:{port}/live/test?listen=1"),
        ff,
        IngestConfig::default(),
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let _push = push(port);
    let rx = input(ingest.output().port());
    let got = arrivals(&rx, Duration::from_secs(8), 2.0);
    assert!(
        got.len() >= 30,
        "{} pictures in 2 s; {:?}",
        got.len(),
        ingest.status()
    );
    assert_eq!(ingest.status().state, "receiving");
}

/// A pusher that goes silent with its connection left open (a laptop asleep; here the
/// ffmpeg process stopped) is given up after the ingest's timeout, and the server listens
/// again: the next push comes through (it waited on the silent one for good).
#[cfg(unix)]
#[test]
fn an_rtmp_server_listens_again_after_a_silent_pusher() {
    let ff = Arc::new(Ffmpeg::probe());
    let port = free_port();
    let p = publisher();
    let ingest = Ingest::start(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("Pushed")
        },
        &format!("rtmp://127.0.0.1:{port}/live/test?listen=1"),
        ff,
        IngestConfig {
            timeout: Duration::from_secs(2),
            ..Default::default()
        },
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let first = push(port);
    let rx = input(ingest.output().port());
    let got = arrivals(&rx, Duration::from_secs(8), 1.0);
    assert!(got.len() >= 15, "{} pictures in 1 s", got.len());
    let stopped = std::process::Command::new("kill")
        .args(["-STOP", &first.0.id().to_string()])
        .status()
        .is_ok_and(|s| s.success());
    assert!(stopped, "the pusher stopped");
    idn_common::testing::wait_for(
        "the silent pusher given up",
        Duration::from_secs(10),
        || ingest.status().reconnects >= 1,
    );
    let _second = push(port);
    let mut got = arrivals(&rx, Duration::from_secs(10), 1.0);
    if got.len() < 15 {
        // (A picture left of the first push opened that second before the next one's
        // came: counted again from the next picture.)
        got = arrivals(&rx, Duration::from_secs(10), 1.0);
    }
    assert!(
        got.len() >= 15,
        "{} pictures in 1 s from the next push; {:?}",
        got.len(),
        ingest.status()
    );
}

/// The files of `dir` over HTTP until the program ends: the port, open already.
fn serve_files(dir: &std::path::Path) -> u16 {
    use std::io::{BufRead, BufReader, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let dir = dir.to_owned();
    std::thread::spawn(move || {
        for s in l.incoming().map_while(Result::ok) {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let mut r = BufReader::new(s);
                let mut ask = String::new();
                let mut line = String::new();
                while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                    if ask.is_empty() {
                        ask = line.clone();
                    }
                    line.clear();
                }
                let name = ask.split(' ').nth(1).unwrap_or("/").trim_start_matches('/');
                let (status, body) = match std::fs::read(dir.join(name)) {
                    Ok(b) => ("200 OK", b),
                    Err(_) => ("404 Not Found", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.0 {status}\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let mut s = r.into_inner();
                let _ = s
                    .write_all(head.as_bytes())
                    .and_then(|()| s.write_all(&body));
            });
        }
    });
    port
}

#[test]
fn hls_is_paced_by_its_own_times() {
    let ff = Arc::new(Ffmpeg::probe());
    let dir = idn_common::testing::TempDir::new("hls");
    // Eight seconds in 2 s segments.
    let ok = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=25",
            "-t",
            "8",
        ])
        .args([
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-bf",
            "0",
            "-hls_time",
            "2",
            "-hls_list_size",
            "0",
        ])
        .arg(dir.join("index.m3u8"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ok, "ffmpeg made the HLS stream");
    let port = serve_files(&dir);
    let p = publisher();
    let ingest = Ingest::start(
        &p,
        OutputConfig {
            port: free_port(),
            ..OutputConfig::new("HLS")
        },
        &format!("http://127.0.0.1:{port}/index.m3u8"),
        ff,
        IngestConfig::default(),
    )
    .unwrap();
    let rx = input(ingest.output().port());
    let got = arrivals(&rx, Duration::from_secs(10), 4.0);
    // About 25 a second, evenly: not a segment's 50 at once.
    assert!(
        (80..=115).contains(&got.len()),
        "{} pictures in 4 s",
        got.len()
    );
    let most = (0..16)
        .map(|k| {
            got.iter()
                .filter(|t| **t >= k as f64 * 0.25 && **t < (k + 1) as f64 * 0.25)
                .count()
        })
        .max()
        .unwrap();
    assert!(most <= 12, "{most} pictures in a quarter second");
}

/// A 10-bit stream reaches a receiver that asks for more than 8 bits with a level between
/// two 8-bit ones, and says 10 bits; with the setting off, 8 bits.
#[test]
fn a_10_bit_stream_comes_in_10_bits() {
    let dir = idn_common::testing::TempDir::new("hls-10-bit");
    // 402 of 1023: halfway between the 8-bit levels 100 and 101.
    let ok = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(
            "color=black:s=320x176:r=25:d=8,format=yuv420p10le,\
             geq=lum=402:cb=512:cr=512",
        )
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p10le", "-crf", "1"])
        .args(["-g", "25", "-bf", "0", "-hls_time", "2"])
        .args(["-hls_list_size", "0"])
        .arg(dir.join("index.m3u8"))
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        idn_common::testing::skip("ffmpeg", "no ffmpeg with a 10-bit libx264 here");
        return;
    }
    let port = serve_files(&dir);
    let ff = Arc::new(Ffmpeg::probe());
    let p = publisher();
    for ten_bit in [true, false] {
        let ingest = Ingest::start(
            &p,
            OutputConfig {
                port: free_port(),
                ..OutputConfig::new("10 bits")
            },
            &format!("http://127.0.0.1:{port}/index.m3u8"),
            ff.clone(),
            IngestConfig {
                ten_bit,
                ..Default::default()
            },
        )
        .unwrap();
        let rx = Input::open(InputConfig {
            machine: false,
            link: Some(LinkConfig::ephemeral()),
            precise: true,
            ..InputConfig::new(&format!("127.0.0.1:{}", ingest.output().port()))
        })
        .unwrap();
        let end = Instant::now() + Duration::from_secs(15);
        let mut got = None;
        while got.is_none() && Instant::now() < end {
            if let Some(InputEvent::Video(v)) = rx.recv(Duration::from_millis(50)) {
                got = Some(v);
            }
        }
        let v = got.unwrap_or_else(|| panic!("a picture; {:?}", ingest.status()));
        let bits = if ten_bit { 10 } else { 8 };
        assert_eq!(ingest.output().color_info().bits, bits);
        assert_eq!(v.picture.high_precision, ten_bit);
        if ten_bit {
            let y = &v.picture.precise.as_ref().expect("precise planes")[0];
            let middle = y.data[88 * y.width + 160];
            assert!(middle.abs_diff(402 << 6) <= 64, "{middle}");
        }
    }
}

/// The program as the switcher runs it (§S.22): `idn-codec ingest … --status
/// --parent-pipe` takes a push in as a source on its port, says how it is doing on
/// standard error, and stops when its standard input closes.
#[test]
fn the_program_as_the_switcher_runs_it() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let (rtmp, port) = (free_port(), free_port());
    let mut prog = Child(
        Command::new(env!("CARGO_BIN_EXE_idn-codec"))
            .arg("ingest")
            .env(
                "IDN_CODEC_INGEST_URL",
                format!("rtmp://127.0.0.1:{rtmp}/live/test?listen=1"),
            )
            .args(["--name", "Pushed", "--port", &port.to_string()])
            .args(["--status", "--parent-pipe", "--no-node", "--no-mdns"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("idn-codec"),
    );
    let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let lines = lines.clone();
        let err = prog.0.stderr.take().unwrap();
        std::thread::spawn(move || {
            for l in BufReader::new(err).lines().map_while(Result::ok) {
                lines.lock_ok().push(l);
            }
        });
    }
    std::thread::sleep(Duration::from_millis(800));
    let _push = push(rtmp);
    let rx = input(port);
    let got = arrivals(&rx, Duration::from_secs(8), 2.0);
    assert!(got.len() >= 30, "{} pictures in 2 s", got.len());
    std::thread::sleep(Duration::from_millis(1500));
    let status: Vec<serde_json::Value> = lines
        .lock_ok()
        .iter()
        .filter_map(|l| serde_json::from_str(l.strip_prefix("status ")?).ok())
        .collect();
    let last = status.last().expect("status lines");
    assert_eq!(last["state"], "receiving", "{last}");
    assert_eq!(last["port"], port);
    assert!(last["pictures"].as_u64().unwrap() > 0, "{last}");
    // The switcher ends: its end of the pipe closes, and so does the program.
    drop(prog.0.stdin.take());
    idn_common::testing::wait_for("the program's end", Duration::from_secs(5), || {
        prog.0.try_wait().unwrap().is_some()
    });
}

/// The stream's address comes from the environment alone, and what the program says of it
/// (its lines, the name it gives the source) has no login, path or key in it.
#[test]
fn the_program_never_shows_the_streams_secrets() {
    use std::process::{Command, Stdio};
    let run = |address: Option<&str>, args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_idn-codec"));
        c.arg("ingest").args(args).stdin(Stdio::null());
        c.env_remove("IDN_CODEC_INGEST_URL");
        if let Some(a) = address {
            c.env("IDN_CODEC_INGEST_URL", a);
        }
        let o = c.output().expect("idn-codec");
        let said = [o.stdout, o.stderr].concat();
        (o.status.code(), String::from_utf8_lossy(&said).into_owned())
    };
    let quiet = ["--no-node", "--no-mdns", "--seconds", "2"];
    // (Nothing listens there: it says so and tries again.)
    let port = free_port();
    let url = format!("rtsp://someone:hidden1@127.0.0.1:{port}/hidden2?key=hidden3");
    let (_, said) = run(Some(&url), &quiet);
    assert!(
        said.contains(&format!("taking in rtsp://127.0.0.1:{port}/… as")),
        "{said}"
    );
    assert!(said.contains(&format!("RTSP 127.0.0.1:{port}")), "{said}");
    // (Why it waits is in there too, with the address again.)
    assert!(said.contains("waiting: "), "{said}");
    for secret in ["someone", "hidden1", "hidden2", "hidden3"] {
        assert!(!said.contains(secret), "{secret} in: {said}");
    }
    let (_, said) = run(
        Some(&format!("rtmp://127.0.0.1:{port}/app/hidden4")),
        &quiet,
    );
    assert!(said.contains("waiting: "), "{said}");
    assert!(!said.contains("hidden4"), "{said}");
    // On the command line it is refused, and not repeated.
    let (code, said) = run(None, &[&url[..], "--no-node", "--no-mdns"]);
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("IDN_CODEC_INGEST_URL"), "{said}");
    assert!(!said.contains("hidden"), "{said}");
    // None given: said, not waited for.
    assert_eq!(run(None, &quiet).0, Some(2));
}
