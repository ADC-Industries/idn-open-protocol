//! A media library served on plain TCP with every setting the environment gives it, and
//! any request of it: for trying the archive tier, a recording played in a browser and
//! transcripts from outside.
//!
//! ```text
//! library_lab host FOLDER ADDR:PORT [--links ADDR:PORT] [--models DIR] [--in-process]
//!                   [--programs DIR] [--state DIR] [--location JSON]
//! library_lab ask ADDR:PORT KIND [JSON]
//! library_lab thumb ADDR:PORT ITEM-ID TO
//! library_lab fetch ADDR:PORT ITEM-ID TO
//! library_lab recording FOLDER NAME RATE TRACK.wav...
//! ```
//!
//! `host` serves FOLDER: its archive tier as `IDN_LIBRARY_ARCHIVE_…` says, in one of the
//! storage locations kept in `--state DIR` (default `library-lab-state` in the working
//! folder; `--location JSON` puts one there first: `{"id", "name", "remote", "limit"?}`),
//! playing as `IDN_LIBRARY_PLAY_…` says, the listened-to log on,
//! play links on `--links`, and whisper as its transcriber with the models in DIR
//! (`ggml-NAME.bin`; in a worker program at the lowest priority, or in this process with
//! `--in-process`), and thumbnails made by the media worker `--programs DIR` has
//! (its `idn-codec`, else the `IDN_MEDIA_WORKER` switch's program). `thumb` writes an item's
//! thumbnail (a JPEG) to TO. `fetch` fetches an item to TO as a program opens one, printing
//! each refusal while it tries again. `ask` sends one request (`idn.library.KIND`, or a
//! full kind) with JSON (default `{}`) and prints the answer. `recording` makes a finished recording NAME in the
//! library at FOLDER out of WAV files of one length at RATE (each a track, named as its
//! file), as the desk leaves one: a served library finds it at its next scan.
//!
//! For a test network only: anyone who reaches the port is served.

use idn_library::Library;
use idn_library::server::LibraryServer;
use idn_library::stream::LibraryStream;
use idn_open_protocol::channel::Peer;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn main() {
    // Started as whisper's worker: served, and nothing else.
    idn_captions::worker::serve_if_asked();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("host") if args.len() >= 3 => host(&args[1..]),
        Some("ask") if args.len() >= 3 => ask(&args[1], &args[2], args.get(3)),
        Some("recording") if args.len() >= 5 => recording(&args[1..]),
        Some("thumb") if args.len() == 4 => thumb(&args[1], &args[2], Path::new(&args[3])),
        Some("fetch") if args.len() == 4 => fetch(&args[1], &args[2], Path::new(&args[3])),
        _ => {
            eprintln!(
                "usage: library_lab host FOLDER ADDR:PORT [--links ADDR:PORT] [--models DIR] \
                 [--in-process] [--programs DIR] [--state DIR] [--location JSON]\n       library_lab ask ADDR:PORT KIND [JSON]\n       \
                 library_lab thumb ADDR:PORT ITEM-ID TO\n       \
                 library_lab fetch ADDR:PORT ITEM-ID TO\n       \
                 library_lab recording FOLDER NAME RATE TRACK.wav..."
            );
            std::process::exit(2);
        }
    };
    if let Err(e) = r {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

/// The value after the option `name`, when given.
fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).map(String::as_str)
}

fn host(args: &[String]) -> io::Result<()> {
    if let Some(dir) = option(args, "--programs") {
        idn_common::paths::set_programs_dir(PathBuf::from(dir));
    }
    let lib = LibraryServer::open(Path::new(&args[0]), "LabLibrary").map_err(io::Error::other)?;
    match lib.make_thumbnails(true) {
        Ok(()) => println!("thumbnails: on"),
        Err(e) => println!("thumbnails: waiting ({e})"),
    }
    let state = option(args, "--state").unwrap_or("library-lab-state");
    std::fs::create_dir_all(state)?;
    let storage = idn_storage::Storage::at(Path::new(state));
    if let Some(l) = option(args, "--location") {
        let l: serde_json::Value = serde_json::from_str(l)?;
        let l = idn_storage::Location::from_call(&l, idn_storage::THIS_MACHINE)
            .map_err(io::Error::other)?;
        println!("location: {}", l.id);
        storage.locations().put(l)?;
    }
    match idn_library::ArchiveSettings::from_env() {
        Ok(Some(s)) => match lib.set_archive(s, &storage) {
            Ok(()) => println!("archive tier: on"),
            Err(e) => println!("archive tier: refused ({e})"),
        },
        Ok(None) => println!("archive tier: off (no location in the environment)"),
        Err(e) => println!("archive tier: refused ({e})"),
    }
    if let Err(e) = idn_library::PlaySettings::from_env().and_then(|s| lib.set_play_settings(s)) {
        println!("play settings: refused ({e})");
    }
    if let Err(e) = lib.set_listened(true, 30) {
        println!("listened-to log: off ({e})");
    }
    if let Some(dir) = option(args, "--models") {
        let mut cfg = idn_captions::TranscribeConfig::new(PathBuf::from(dir));
        if args.iter().any(|a| a == "--in-process") {
            cfg.engine.priority = idn_captions::Priority::Normal;
        } else {
            cfg.engine.worker = std::env::current_exe().ok();
        }
        match idn_captions::Transcriber::start(cfg) {
            Ok(t) => {
                lib.set_transcriber(Some(std::sync::Arc::new(t)));
                println!("transcripts: on (models in {dir})");
            }
            Err(e) => println!("transcripts: off ({e})"),
        }
    }
    if let Some(at) = option(args, "--links") {
        let l = TcpListener::bind(at)?;
        let addr = l.local_addr()?;
        lib.serve_links(l, &format!("http://{addr}"))?;
        println!("play links on http://{addr}");
    }
    let listener = TcpListener::bind(&args[1])?;
    println!("serving {} on {}", args[0], listener.local_addr()?);
    for s in listener.incoming() {
        let Ok(mut s) = s else { continue };
        let lib = lib.clone();
        std::thread::spawn(move || {
            let from = Peer {
                fingerprint: "00".repeat(32),
                name: s.peer_addr().map(|a| a.to_string()).unwrap_or_default(),
                kind: "app".into(),
            };
            let _ = lib.serve_stream(&from, &mut s);
        });
    }
    Ok(())
}

fn client(addr: &str) -> io::Result<Library> {
    let addr = addr.to_owned();
    let dial = move |_bulk: bool| -> io::Result<Box<dyn LibraryStream>> {
        Ok(Box::new(TcpStream::connect(&addr)?))
    };
    Library::over(dial, Duration::from_secs(5))
}

fn thumb(addr: &str, id: &str, to: &Path) -> io::Result<()> {
    let jpeg = client(addr)?.thumbnail(id)?;
    std::fs::write(to, &jpeg)?;
    println!("done: {} ({} bytes)", to.display(), jpeg.len());
    Ok(())
}

/// The item fetched to `to`, as a program opens one: a refusal (an archived item being
/// brought back says how far it is) is printed and the fetch tried again each second,
/// for ten minutes at most.
fn fetch(addr: &str, id: &str, to: &Path) -> io::Result<()> {
    let lib = client(addr)?;
    let mut last = String::new();
    for _ in 0..600 {
        let mut said = 0u64;
        let r = lib.fetch(id, to, &mut |done, total| {
            // (A line each 10 % or so, and the end.)
            if total > 0 && (done == total || done * 10 / total > said) {
                said = done * 10 / total;
                println!("fetched: {done} of {total}");
            }
        });
        match r {
            Ok(()) => {
                let size = std::fs::metadata(to)?.len();
                println!("done: {} ({size} bytes)", to.display());
                return Ok(());
            }
            Err(e) => {
                let why = e.to_string();
                if why != last {
                    println!("refused: {why}");
                    let _ = io::Write::flush(&mut io::stdout());
                    last = why;
                }
                // (Too large to be brought back by itself: asking again changes nothing.)
                if last.starts_with("archived:") {
                    return Err(io::Error::other("not fetched: restore it first"));
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    Err(io::Error::other(format!(
        "gave up after ten minutes: {last}"
    )))
}

fn ask(addr: &str, kind: &str, json: Option<&String>) -> io::Result<()> {
    let lib = client(addr)?;
    let kind = if kind.contains('.') {
        kind.to_owned()
    } else {
        format!("idn.library.{kind}")
    };
    let ask: serde_json::Value = match json {
        Some(j) => serde_json::from_str(j).map_err(io::Error::other)?,
        None => serde_json::json!({}),
    };
    let answer = lib.request(&kind, &ask)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&answer).map_err(io::Error::other)?
    );
    Ok(())
}

fn recording(args: &[String]) -> io::Result<()> {
    let rate: u32 = args[2]
        .parse()
        .map_err(|_| io::Error::other("RATE: the tracks' sample rate, as 48000"))?;
    let dir = Path::new(&args[0])
        .join(idn_library::recording::FOLDER)
        .join(&args[1]);
    std::fs::create_dir_all(&dir)?;
    let mut tracks = Vec::new();
    for (i, from) in args[3..].iter().enumerate() {
        let name = Path::new(from)
            .file_stem()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file = format!("{:02} {name}.wav", i + 1);
        std::fs::copy(from, dir.join(&file))?;
        tracks.push(serde_json::json!({
            "channel": i + 1, "name": name, "input": i + 1, "file": file,
        }));
    }
    let session = serde_json::json!({"rate": rate, "started": "lab", "tracks": tracks});
    std::fs::write(
        dir.join(idn_library::recording::SESSION),
        session.to_string(),
    )?;
    println!("{}", dir.display());
    Ok(())
}
