//! The display service on a desktop (idn-display.md §D.8): the shared engine
//! (`idn-display-service`) with each screen an `idn-display --commands` process, run by
//! the IDN Node in the desktop session (`apps.display`).

mod child;

pub use idn_display_service::*;
use idn_open_protocol::node::folders::OwnFolder;
use std::path::PathBuf;
use std::sync::Arc;

/// Where the service keeps its state: `display` in IDN's state folder.
fn default_state_dir() -> PathBuf {
    idn_common::paths::state_dir_or_temp().join("display")
}

const USAGE: &str = "\
usage: idn-display --service [--port N] [--lan-port N] [--no-lan] [--state-dir DIR] [--no-node]

  The display service (idn-display.md §D.8): this computer's screens, each showing a feed
  (a source, or a routing source to follow) set through its API on
  http://127.0.0.1:PORT/api/v1/ (default 29222; no UI of its own: the UI is the
  client's). With the machine's IDN Node in a site, the API is also on the network over
  HTTPS (--lan-port, default 29223) for the Site Manager's tokens (engine display) only;
  --no-lan keeps it closed. Each screen given a feed runs an idn-display --commands.
  The screens' feeds and settings are kept in screens.json in the state directory, and
  every change in audit.jsonl (GET /api/v1/audit).";

/// `idn-display --service`, with the program's arguments (`--service` first).
pub fn main(args: Vec<String>) {
    let (mut port, mut lan_port, mut no_lan, mut use_node) = (
        idn_common::ports::DISPLAY,
        idn_common::ports::DISPLAY_LAN,
        false,
        true,
    );
    let mut dir = None::<PathBuf>;
    let mut it = crate::Args::new(args, USAGE);
    let _ = it.next(); // --service
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => port = it.value(&a),
            "--lan-port" => lan_port = it.value(&a),
            "--no-lan" => no_lan = true,
            "--state-dir" => dir = Some(it.value::<String>(&a).into()),
            "--no-node" => use_node = false,
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            other => {
                eprintln!("idn-display: unknown argument {other:?}\n{USAGE}");
                std::process::exit(2)
            }
        }
    }
    let node = use_node
        .then(|| match idn_open_protocol::node::Node::connect("idn-display-service") {
            Ok(n) => Some(n),
            Err(e) => {
                eprintln!("idn-display: no IDN Node ({e}): no site tokens, the API on this machine only");
                None
            }
        })
        .flatten();
    let media = node.as_ref().and_then(|n| {
        let r = n
            .request(idn_open_protocol::xml::Element::new("media"))
            .ok()?;
        Some(PathBuf::from(r.attr("dir").filter(|d| !d.is_empty())?))
    });
    let tokens = node.as_ref().map(|n| {
        let e = n.enrollment().clone();
        idn_web::TokenCheck::builder("display")
            .membership(move || Some(e.clone()))
            .build()
    });
    let dir = dir.unwrap_or_else(default_state_dir);
    let svc = Service::new(
        &dir,
        media,
        Box::new(child::Programs::next_to_me()),
        tokens.clone(),
    );
    // Failure events to the Site Manager's log through the Node (§N.41).
    if let Some(n) = node {
        let n = Arc::new(n);
        // (And what it has for the machine's cloud backup.)
        n.keep_telling_folders(vec![OwnFolder::settings("display", &dir)]);
        svc.log.to_node(n);
    }
    let _tender = svc.start();
    // The screens' settings copied once a day, 14 days kept (idn-node.md §N.42).
    idn_common::fsutil::keep_daily_settings_copies(dir.clone());
    if let Err(e) = api::serve(&svc, Some(port), (!no_lan).then_some(lan_port)) {
        eprintln!("idn-display: port {port}: {e}");
        std::process::exit(1);
    }
    println!("idn-display: the display service's API on http://127.0.0.1:{port}/api/v1/");
    idn_open_protocol::shutdown::install();
    loop {
        std::thread::park();
    }
}
