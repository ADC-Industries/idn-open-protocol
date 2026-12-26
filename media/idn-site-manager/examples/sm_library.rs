//! A Site Manager hosted in a program that also serves a media library, as an
//! application embedding both does: for trying what needs the two together from outside
//! (the library's copy to the cloud and its restore, the library over the link).
//!
//! ```text
//! sm_library LIBRARY
//! ```
//!
//! Starts the Site Manager in its folder (`IDN_DATA`, else the service's) with the
//! settings the `idn-site-manager` program takes (the environment and the folder's
//! `settings.env`), opens the library at LIBRARY and
//! serves it. Runs until its input ends or a line `stop` is typed.
//!
//! For a test network only.

use idn_library::server::LibraryServer;
use idn_site_manager::config::{self, SmConfig};
use std::io::{self, BufRead as _};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [library] = args.as_slice() else {
        eprintln!("usage: sm_library LIBRARY");
        std::process::exit(2);
    };
    let folder = idn_site_manager::link::default_data_dir();
    if let Err(e) = run(&folder, &PathBuf::from(library)) {
        eprintln!("sm_library: {e}");
        std::process::exit(1);
    }
}

fn run(folder: &std::path::Path, library: &std::path::Path) -> io::Result<()> {
    // SAFETY: at the start, before any other thread runs.
    unsafe { config::load_settings_file(folder) };
    let cfg = SmConfig::load(folder, &config::CommandLine::default(), false)?;
    println!("{}", cfg.describe());
    let link = Some(cfg.link_component()?);
    let site = idn_site_manager::host::start(cfg.host_config(link), |line| println!("{line}"))?;
    std::fs::create_dir_all(library)?;
    let served = LibraryServer::open(library, "Library")?;
    match site.link() {
        Some(sm) => sm.serve_library(&served)?,
        None => {
            let why = site.link_error().unwrap_or("no link component").to_owned();
            site.stop();
            return Err(io::Error::other(why));
        }
    }
    println!("serving the library at {}", library.display());
    for line in io::stdin().lock().lines() {
        if line.is_ok_and(|l| l.trim() == "stop") {
            break;
        }
    }
    // (Its long requests end first, so the site's end doesn't wait for them.)
    served.stop();
    site.stop();
    served.close()
}
