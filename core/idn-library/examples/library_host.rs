//! A library served by a program of its own, and a client of it, over plain TCP: for
//! trying preview copies and thumbnails made by the library itself, its play links, and
//! fetches from another machine.
//!
//! ```text
//! library_host host FOLDER ADDR:PORT [--programs DIR] [--no-previews] [--no-thumbnails]
//!                   [--links ADDR:PORT]
//! library_host list ADDR:PORT
//! library_host catalog ADDR:PORT
//! library_host fetch ADDR:PORT ITEM-ID TO [--stop-after BYTES]
//! library_host item ADDR:PORT ITEM-ID TO
//! library_host thumb ADDR:PORT ITEM-ID TO
//! library_host links ADDR:PORT ITEM-ID
//! ```
//!
//! `host` serves FOLDER and makes preview copies and thumbnails (with the media worker
//! `--programs DIR` has, its `idn-codec`, else the `IDN_MEDIA_WORKER` switch's program),
//! printing their state every 5 s; with `--links`, play links
//! too, on that address (`LibraryServer::serve_links`). `list` prints each item with its
//! preview copy's state, `catalog` the whole catalog as JSON. `fetch` gets an item's
//! preview copy (`Library::proxy_fetch`), `item` the item itself; `--stop-after` ends the
//! program once that many bytes came, so the same command again shows the fetch resumed.
//! `thumb` writes an item's thumbnail (`Library::thumbnail`), `links` prints its play link
//! and its preview copy's (`Library::link`, `Library::proxy_link`).
//!
//! For a test network only: anyone who reaches the port is served. A real host serves
//! on the site's channel (`LibraryServer::serve`) or on streams it has authenticated.

use idn_library::Library;
use idn_library::server::{LibraryServer, NO_LINKS};
use idn_library::stream::LibraryStream;
use idn_open_protocol::channel::Peer;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("host") if args.len() >= 3 => host(&args[1..]),
        Some("list") if args.len() == 2 => list(&args[1]),
        Some("catalog") if args.len() == 2 => catalog(&args[1]),
        Some("fetch" | "item") if args.len() >= 4 => fetch(&args),
        Some("thumb") if args.len() == 4 => thumb(&args[1], &args[2], Path::new(&args[3])),
        Some("links") if args.len() == 3 => links(&args[1], &args[2]),
        _ => {
            eprintln!(
                "usage: library_host host FOLDER ADDR:PORT [--programs DIR] [--no-previews] \
                 [--no-thumbnails] [--links ADDR:PORT]\n       \
                 library_host list|catalog ADDR:PORT\n       \
                 library_host fetch|item ADDR:PORT ITEM-ID TO [--stop-after BYTES]\n       \
                 library_host thumb ADDR:PORT ITEM-ID TO\n       \
                 library_host links ADDR:PORT ITEM-ID"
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
    let lib =
        LibraryServer::open(Path::new(&args[0]), "ExampleLibrary").map_err(io::Error::other)?;
    if !args.iter().any(|a| a == "--no-previews") {
        match lib.make_previews(true) {
            Ok(()) => println!("preview copies: on"),
            Err(e) => println!("preview copies: waiting ({e})"),
        }
    }
    if !args.iter().any(|a| a == "--no-thumbnails") {
        match lib.make_thumbnails(true) {
            Ok(()) => println!("thumbnails: on"),
            Err(e) => println!("thumbnails: waiting ({e})"),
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
    {
        let lib = lib.clone();
        std::thread::spawn(move || {
            loop {
                let space = lib.space();
                println!(
                    "previews: {}  thumbnails: {}",
                    space["previews"], space["thumbnails"]
                );
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    }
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

fn list(addr: &str) -> io::Result<()> {
    let lib = client(addr)?;
    for it in lib.catalog()?.items {
        let proxy = it.proxy.as_ref().map_or("-".to_owned(), |p| {
            format!("{} {} bytes", p.state, p.size.unwrap_or(0))
        });
        println!("{}  {}  {}  preview: {proxy}", it.id, it.kind, it.path);
    }
    Ok(())
}

fn catalog(addr: &str) -> io::Result<()> {
    let v = client(addr)?.catalog()?.to_json();
    println!(
        "{}",
        serde_json::to_string_pretty(&v).map_err(io::Error::other)?
    );
    Ok(())
}

fn fetch(args: &[String]) -> io::Result<()> {
    let lib = client(&args[1])?;
    let stop: Option<u64> = option(args, "--stop-after").and_then(|n| n.parse().ok());
    let to = Path::new(&args[3]);
    let mut first = None;
    let mut progress = |n: u64, total: u64| {
        if first.is_none() {
            first = Some(n);
            println!("starts at {n} of {total} bytes");
        }
        if stop.is_some_and(|s| n >= s && n < total) {
            println!("stopped at {n} of {total} bytes");
            std::process::exit(0);
        }
    };
    if args[0] == "fetch" {
        lib.proxy_fetch(&args[2], to, &mut progress)?;
    } else {
        lib.fetch(&args[2], to, &mut progress)?;
    }
    println!(
        "done: {} ({} bytes)",
        to.display(),
        std::fs::metadata(to)?.len()
    );
    Ok(())
}

fn thumb(addr: &str, id: &str, to: &Path) -> io::Result<()> {
    let jpeg = client(addr)?.thumbnail(id)?;
    std::fs::write(to, &jpeg)?;
    println!("done: {} ({} bytes)", to.display(), jpeg.len());
    Ok(())
}

fn links(addr: &str, id: &str) -> io::Result<()> {
    let lib = client(addr)?;
    // (A host started without `--links` refuses them as such.)
    let said = |e: io::Error| {
        if e.to_string() == NO_LINKS {
            "that library serves no play links (start the host with --links)".to_owned()
        } else {
            e.to_string()
        }
    };
    match lib.link(id) {
        Ok(u) => println!("item: {u}"),
        Err(e) => return Err(io::Error::other(said(e))),
    }
    match lib.proxy_link(id) {
        Ok(u) => println!("preview copy: {u}"),
        Err(e) => println!("preview copy: {}", said(e)),
    }
    Ok(())
}
