//! A viewer off-site of one of the site's sources over this machine's link to its Site
//! Manager (`site.media`, idn-link.md §L.4.7), for checking the size and rate asked of the
//! site (`want`, answered by `serving`) by hand and in the lab. Nothing is decoded: it
//! counts what comes.
//!
//!   cargo run -p idn-link --example site_viewer -- --state DIR [--token IDNJ1-…] SOURCE
//!       [--size WxH] [--every N] [--seconds S] [--then WxH[/N] --after S]
//!
//! The first run joins the site with an enrolment token (`--token`; `--url` puts another
//! address of the Site Manager in its place); later runs with the same state folder are in
//! that site already. It waits for the link, opens the site's media, prints the site's
//! catalogue, asks for SOURCE (`HOST (name)`) no larger than `--size` and with one picture
//! in `--every`, then prints each `serving` and `refused` and once a second a line: the
//! pictures that came in that second, their size, the frame rate they say, the codec,
//! keyframes and bytes. `--then` asks again after `--after` seconds, on the same link.
//! After `--seconds` (20) it lets the source go and ends: 0 when pictures came, 1 when the
//! link closed or no picture came, 2 for a mistake in the arguments.

use idn_link::machine::client::{LinkClient, LinkConfig, runtime};
use idn_link::stream::Class;
use idn_open_protocol::link::site_media::{Viewer, ViewerEvent};
use idn_open_protocol::link::{SITE_MEDIA, SiteConn};
use std::net::{Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// What `--help` prints.
const USAGE: &str = "\
usage: site_viewer --state DIR [--token IDNJ1-… [--url URL]] [--name NAME] SOURCE
                   [--size WxH] [--every N] [--seconds S] [--then WxH[/N] --after S]

  Receives SOURCE (`HOST (name)`) from the site's media over this machine's link to its
  Site Manager and prints, once a second, what came.

  --state DIR    this machine's link state (its key and its site; made if missing)
  --token T      join the site with this enrolment token first (once per state folder)
  --url URL      with --token: the Site Manager's address to use in place of the token's
                 (wss://HOST:PORT/idn/link or idn://HOST:PORT)
  --name NAME    this machine's name at the site (default: the computer's)
  --size WxH     ask for pictures no larger than this (`full`: as they are)
  --every N      ask for one picture in N (2-600; default: every picture)
  --seconds S    how long to receive (default 20)
  --then WxH[/N] ask again, after --after seconds (`full`, `WxH`, `WxH/N` or `/N`)
  --after S      when to ask again (default: half of --seconds)";

/// The bandwidth this end takes, Mbit/s.
const LIMIT_MBPS: f64 = 40.0;
/// How long to wait for the link to come up (an administrator may have to admit the
/// machine first).
const LINK_WAIT: Duration = Duration::from_secs(120);
/// How long to wait for the site's catalogue.
const CATALOGUE_WAIT: Duration = Duration::from_secs(15);

/// A size and a rate to ask for: the largest picture, one picture in N.
type Ask = (Option<(u32, u32)>, Option<u32>);

struct Options {
    state: std::path::PathBuf,
    token: Option<String>,
    url: Option<String>,
    name: Option<String>,
    source: String,
    ask: Ask,
    seconds: u64,
    then: Option<Ask>,
    after: Option<u64>,
}

/// `WxH` as (width, height); `full` or `none` as none.
fn size(s: &str) -> Result<Option<(u32, u32)>, String> {
    if matches!(s, "full" | "none") {
        return Ok(None);
    }
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("not a size (WxH): {s}"))?;
    match (w.parse(), h.parse()) {
        (Ok(w), Ok(h)) => Ok(Some((w, h))),
        _ => Err(format!("not a size (WxH): {s}")),
    }
}

/// `full`, `WxH`, `WxH/N` or `/N`.
fn ask(s: &str) -> Result<Ask, String> {
    let (sz, every) = match s.split_once('/') {
        Some((sz, n)) => (
            sz,
            Some(
                n.parse()
                    .map_err(|_| format!("not a number of pictures: {n}"))?,
            ),
        ),
        None => (s, None),
    };
    let sz = if sz.is_empty() { None } else { size(sz)? };
    Ok((sz, every))
}

/// The options, or `Err(None)` for `--help`.
fn parse(args: impl Iterator<Item = String>) -> Result<Options, Option<String>> {
    let mut o = Options {
        state: Default::default(),
        token: None,
        url: None,
        name: None,
        source: String::new(),
        ask: (None, None),
        seconds: 20,
        then: None,
        after: None,
    };
    let mut state = None;
    let mut source = None;
    let mut args = args;
    while let Some(a) = args.next() {
        if matches!(a.as_str(), "-h" | "--help") {
            return Err(None);
        }
        if !a.starts_with("--") {
            if source.replace(a.clone()).is_some() {
                return Err(Some(format!("one source only: {a}")));
            }
            continue;
        }
        let v = args
            .next()
            .ok_or_else(|| Some(format!("missing value for {a}")))?;
        let number = |v: &str| {
            v.parse::<u64>()
                .map_err(|_| Some(format!("not a number for {a}: {v}")))
        };
        match a.as_str() {
            "--state" => state = Some(v),
            "--token" => o.token = Some(v),
            "--url" => o.url = Some(v),
            "--name" => o.name = Some(v),
            "--size" => o.ask.0 = size(&v).map_err(Some)?,
            "--every" => o.ask.1 = Some(number(&v)? as u32),
            "--seconds" => o.seconds = number(&v)?,
            "--then" => o.then = Some(ask(&v).map_err(Some)?),
            "--after" => o.after = Some(number(&v)?),
            _ => return Err(Some(format!("unknown option {a}"))),
        }
    }
    o.state = state
        .ok_or_else(|| Some("--state DIR is needed".to_owned()))?
        .into();
    o.source = source.ok_or_else(|| Some("which source? (HOST (name))".to_owned()))?;
    if o.url.is_some() && o.token.is_none() {
        return Err(Some("--url goes with --token".into()));
    }
    Ok(o)
}

/// An ask as words.
fn said(size: Option<(u32, u32)>, every: Option<u32>) -> String {
    let size = size.map_or("full size".to_owned(), |(w, h)| format!("at most {w}x{h}"));
    let every = every.map_or("every picture".to_owned(), |n| {
        format!("one picture in {n}")
    });
    format!("{size}, {every}")
}

/// What came in one second.
/// A picture's size, frame rate and codec.
type Shape = ((u32, u32), (u32, u32), &'static str);

#[derive(Default)]
struct Second {
    pictures: u32,
    keyframes: u32,
    bytes: usize,
    sound_blocks: u32,
    /// The last picture's size, frame rate and codec.
    last: Option<Shape>,
}

fn main() -> ExitCode {
    let o = match parse(std::env::args().skip(1)) {
        Ok(o) => o,
        Err(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(Some(e)) => {
            eprintln!("{e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // The link's own lines (joining, connecting) on stderr.
    idn_open_protocol::log::set_logger(|m| eprintln!("  {m}"));
    let link = match LinkClient::start(LinkConfig {
        state_dir: o.state.clone(),
        name: o
            .name
            .clone()
            .unwrap_or_else(idn_open_protocol::discovery::hostname),
        version: env!("CARGO_PKG_VERSION").into(),
        sites: None,
        settings: None,
        carrier: None,
    }) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("the link didn't start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = run(&o, &link);
    link.stop();
    code
}

fn run(o: &Options, link: &LinkClient) -> ExitCode {
    // The Site Manager's commands: none handled here.
    if let Some(mut rx) = link.commands() {
        let _ = std::thread::Builder::new()
            .name("site-viewer-commands".into())
            .spawn(move || {
                while let Some(c) = rx.blocking_recv() {
                    c.unknown();
                }
            });
    }
    if let Some(t) = &o.token {
        let mut text = t.clone();
        if let Some(url) = &o.url {
            match idn_link::token::Token::decode(t) {
                Ok(mut tok) => {
                    tok.urls = vec![url.clone()];
                    text = tok.encode();
                }
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::from(2);
                }
            }
        }
        match link.enrol(&text) {
            Ok(s) if s.waiting.is_some() => {
                println!(
                    "asked to join: waiting for an administrator of the site to admit this machine"
                )
            }
            Ok(_) => println!("joined the site"),
            Err(e) => {
                eprintln!("joining didn't work: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else if !link.status().enrolled {
        eprintln!("this state folder holds no site: join one first with --token IDNJ1-…");
        return ExitCode::from(2);
    }
    // The link up.
    let until = Instant::now() + LINK_WAIT;
    let mut last_error = None;
    loop {
        let s = link.status();
        if s.connected {
            println!(
                "link up: {} over {}",
                s.address.unwrap_or_default(),
                s.transport.unwrap_or("?")
            );
            break;
        }
        if let Some(e) = s.waiting_error {
            eprintln!("the site didn't admit this machine: {e}");
            return ExitCode::FAILURE;
        }
        if s.last_error.is_some() && s.last_error != last_error {
            eprintln!("link: {}", s.last_error.as_deref().unwrap_or_default());
            last_error = s.last_error;
        }
        if Instant::now() >= until {
            eprintln!("the link didn't come up in {} s", LINK_WAIT.as_secs());
            return ExitCode::FAILURE;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    // The site's media: one stream of the link, the site's media inside it.
    let mut tries = 0;
    let stream = loop {
        match runtime().block_on(link.open_stream(SITE_MEDIA, Class::Normal)) {
            Ok(s) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("the site's media isn't on at the Site Manager");
                return ExitCode::FAILURE;
            }
            // (The link may have dropped a moment: tried again.)
            Err(e) if tries < 5 => {
                eprintln!("site media: {e}: trying again");
                tries += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(e) => {
                eprintln!("site media: {e}");
                return ExitCode::FAILURE;
            }
        }
    };
    // (The link vouches for the far end: the Site Manager, which hands it to its gateway.)
    let conn = SiteConn::over(
        stream,
        true,
        "the site".into(),
        String::new(),
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
    );
    let v = match Viewer::start(conn, LIMIT_MBPS) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("site media: {e}");
            return ExitCode::FAILURE;
        }
    };
    // The catalogue, once.
    let until = Instant::now() + CATALOGUE_WAIT;
    let catalogue = loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            eprintln!(
                "no catalogue from the site in {} s",
                CATALOGUE_WAIT.as_secs()
            );
            return ExitCode::FAILURE;
        }
        match v.next(left) {
            Some(ViewerEvent::Catalogue(c)) => break c,
            Some(ViewerEvent::Closed(why)) => {
                eprintln!("the site's media closed: {why}");
                return ExitCode::FAILURE;
            }
            _ => {}
        }
    };
    println!("the site offers {} source(s):", catalogue.len());
    for e in &catalogue {
        if e.groups.is_empty() {
            println!("  {}", e.name);
        } else {
            println!("  {}  [{}]", e.name, e.groups.join(", "));
        }
    }
    if !catalogue.iter().any(|e| e.name == o.source) {
        println!("{} isn't in the catalogue: asked for once it is", o.source);
    }
    // What it is asked as, then the source.
    v.ask(o.ask.0, o.ask.1);
    v.want(Some(o.source.as_str()));
    println!(
        "wanted {}: {}; the site answers asks: {}",
        o.source,
        said(o.ask.0, o.ask.1),
        if v.asks() {
            "yes"
        } else {
            "no (pictures come as they are)"
        }
    );
    let started = Instant::now();
    let end = started + Duration::from_secs(o.seconds);
    let then_at = o
        .then
        .map(|_| started + Duration::from_secs(o.after.unwrap_or(o.seconds / 2)));
    let mut asked_again = false;
    let mut second = Second::default();
    let mut next_line = started + Duration::from_secs(1);
    let mut pictures_total: u64 = 0;
    let mut closed = None;
    while Instant::now() < end {
        if let (Some(at), Some((size, every))) = (then_at, o.then)
            && !asked_again
            && Instant::now() >= at
        {
            asked_again = true;
            v.ask(size, every);
            println!(
                "{:>4}s  asked again: {}",
                started.elapsed().as_secs(),
                said(size, every)
            );
        }
        let wait = next_line
            .min(end)
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100));
        match v.next(wait) {
            Some(ViewerEvent::Video(p)) => {
                second.pictures += 1;
                second.keyframes += u32::from(p.keyframe);
                second.bytes += p.data.len();
                second.last = Some(((p.width, p.height), p.fps, p.codec.name()));
            }
            Some(ViewerEvent::Audio { .. }) => second.sound_blocks += 1,
            Some(ViewerEvent::Serving {
                source,
                size,
                every,
                fixed,
            }) => {
                if fixed {
                    println!(
                        "{:>4}s  serving {source}: as it came (it can't be asked for less)",
                        started.elapsed().as_secs()
                    );
                } else {
                    println!(
                        "{:>4}s  serving {source}: {}",
                        started.elapsed().as_secs(),
                        said(size, every)
                    );
                }
            }
            Some(ViewerEvent::Refused { source, why }) => println!(
                "{:>4}s  refused {source}: {why}",
                started.elapsed().as_secs()
            ),
            Some(ViewerEvent::Catalogue(_)) | Some(ViewerEvent::Meta { .. }) => {}
            Some(ViewerEvent::Closed(why)) => {
                closed = Some(why);
                break;
            }
            None => {}
        }
        if Instant::now() >= next_line {
            next_line += Duration::from_secs(1);
            let s = std::mem::take(&mut second);
            pictures_total += u64::from(s.pictures);
            let t = started.elapsed().as_secs();
            match s.last {
                Some(((w, h), (num, den), codec)) => println!(
                    "{t:>4}s  pictures {:>3}  {w}x{h}  {num}/{den} fps ({:.2})  {codec}  keyframes {}  bytes {} ({:.2} Mbit/s)  sound blocks {}",
                    s.pictures,
                    f64::from(num) / f64::from(den.max(1)),
                    s.keyframes,
                    s.bytes,
                    s.bytes as f64 * 8.0 / 1e6,
                    s.sound_blocks
                ),
                None => println!("{t:>4}s  pictures   0  sound blocks {}", s.sound_blocks),
            }
        }
    }
    pictures_total += u64::from(second.pictures);
    if let Some(why) = closed {
        eprintln!("the site's media closed: {why}");
        return ExitCode::FAILURE;
    }
    // Let the source go, and give the far side a moment to hear it before the close.
    v.want(None);
    std::thread::sleep(Duration::from_millis(300));
    v.close("the viewer is done");
    if pictures_total == 0 {
        eprintln!("no picture came from {}", o.source);
        return ExitCode::FAILURE;
    }
    println!("{pictures_total} pictures in {} s", o.seconds);
    ExitCode::SUCCESS
}
