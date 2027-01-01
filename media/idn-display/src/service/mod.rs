//! The display service on a desktop (idn-display.md §D.8): the shared engine
//! (`idn-display-service`) with each screen an `idn-display --commands` process, run by
//! the IDN Node in the desktop session (`apps.display`).

mod child;
mod node;

pub use idn_display_service::*;
use std::path::PathBuf;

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
  --no-lan keeps it closed. A Node not running yet is looked for until it answers.
  Each screen given a feed runs an idn-display --commands.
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
                idn_common::err_line!("idn-display: unknown argument {other:?}\n{USAGE}");
                idn_common::log::exit(2)
            }
        }
    }
    // (Turned off with `IDN_NODE=off`: none to look for.)
    let off =
        idn_common::switches::value("IDN_NODE").is_some_and(|v| idn_common::switches::says_off(&v));
    let node = (use_node && !off).then(node::TheNode::default);
    let dir = dir.unwrap_or_else(default_state_dir);
    let svc = Service::new(
        &dir,
        None,
        Box::new(child::Programs::next_to_me()),
        node.as_ref().map(|n| n.tokens()),
    );
    // (Before the screens: their logos may be in its media folder.)
    if let Some(n) = &node {
        n.find(&svc);
    }
    let _tender = svc.start();
    // The screens' settings copied once a day, 14 days kept (idn-node.md §N.42).
    idn_common::fsutil::keep_daily_settings_copies(dir.clone());
    if let Err(e) = api::serve(&svc, Some(port), (!no_lan).then_some(lan_port)) {
        idn_common::err_line!("idn-display: port {port}: {e}");
        idn_common::log::exit(1);
    }
    idn_common::out_line!(
        "idn-display: the display service's API on http://127.0.0.1:{port}/api/v1/"
    );
    idn_open_protocol::shutdown::install();
    loop {
        std::thread::park();
    }
}
