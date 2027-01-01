//! A fake plant machine for an application's tests (idn-site-manager-sidecar.md §SC.9): a
//! real Node link to a Site Manager on a folder of its own, with no modules and no hardware,
//! driven by JSON lines on stdin and saying what happens as JSON lines on stdout. Made for
//! `node:test` (start it as a child process, write lines, read lines); it starts in well
//! under a second.
//!
//!   idn-fake-machine --state DIR [--token IDNJ1-…] [--name NAME] [--echo]
//!
//! `--token` joins the site (once: the folder then holds the machine's key and
//! certificate, and later starts link at once). `--echo` answers every command with its
//! own payload, ok.
//!
//! In, one JSON object a line:
//!
//! - `{"send": {"type": "scada.silos", "payload": {…}}}`: a message (a string payload is
//!   sent as its text, anything else as JSON)
//! - `{"values": [{"name": "silo1/level", "value": 41.5}]}`
//! - `{"file": {"name": "loads.csv", "text": "…"}}`
//! - `{"answer": {"id": "<the command's id>", "ok": true, "payload": {…}}}`
//! - `{"status": true}`, `{"stop": true}` (or the end of stdin)
//!
//! Out: `{"event": "ready", …status}`, `{"event": "sent", "id"}` (the item's id, as the
//! stream shows it), `{"event": "command", "id", "type", "payload"}`, `{"event": "status",
//! …}`, `{"event": "error", "error"}`.

use idn_common::sync::LockOk as _;
use idn_node::link::client::{Command, LinkClient, LinkConfig, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct Args {
    state: PathBuf,
    token: Option<String>,
    name: String,
    echo: bool,
}

fn args() -> Result<Args, String> {
    let mut a = Args {
        state: PathBuf::new(),
        token: None,
        name: "fake-machine".into(),
        echo: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        match k.as_str() {
            "--state" => a.state = it.next().ok_or("--state DIR")?.into(),
            "--token" => a.token = Some(it.next().ok_or("--token TOKEN")?),
            "--name" => a.name = it.next().ok_or("--name NAME")?,
            "--echo" => a.echo = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if a.state.as_os_str().is_empty() {
        return Err("--state DIR is needed (a folder of the fake machine's own)".into());
    }
    Ok(a)
}

/// One line out.
fn out(v: serde_json::Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

fn error(e: impl std::fmt::Display) {
    out(serde_json::json!({ "event": "error", "error": e.to_string() }));
}

fn status(n: &LinkClient, event: &str) {
    let mut v = serde_json::to_value(n.status()).unwrap_or_default();
    v["event"] = event.into();
    v["tags"] = serde_json::to_value(n.tags()).unwrap_or_default();
    out(v);
}

fn main() {
    // The link's own lines to stderr (stdout is the test's).
    idn_open_protocol::log::set_logger(idn_open_protocol::log::eprint_logger);
    let a = match args() {
        Ok(a) => a,
        Err(e) => {
            idn_common::err_line!("idn-fake-machine: {e}");
            idn_common::log::exit(2);
        }
    };
    let node = match LinkClient::start(LinkConfig {
        state_dir: a.state.clone(),
        name: a.name.clone(),
        version: env!("CARGO_PKG_VERSION").into(),
        sites: None,
        settings: None,
        carrier: None,
    }) {
        Ok(n) => n,
        Err(e) => {
            idn_common::err_line!("idn-fake-machine: {e}");
            idn_common::log::exit(1);
        }
    };
    if let Some(t) = &a.token
        && !node.status().enrolled
        && let Err(e) = node.enrol(t)
    {
        error(format_args!("joining: {e}"));
        idn_common::log::exit(1);
    }
    // Commands from the application: told on stdout, answered from stdin (or at once).
    let waiting: Arc<Mutex<HashMap<String, Command>>> = Arc::default();
    if let Some(mut rx) = node.commands() {
        let waiting = waiting.clone();
        let echo = a.echo;
        std::thread::spawn(move || {
            while let Some(c) = rx.blocking_recv() {
                let payload = serde_json::from_slice::<serde_json::Value>(&c.payload)
                    .unwrap_or_else(|_| String::from_utf8_lossy(&c.payload).into_owned().into());
                out(
                    serde_json::json!({ "event": "command", "id": c.id, "type": c.kind,
                    "payload": payload }),
                );
                if echo {
                    let p = c.payload.clone();
                    c.answer(true, p);
                } else {
                    waiting.lock_ok().insert(c.id.clone(), c);
                }
            }
        });
    }
    status(&node, "ready");
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                error(format_args!("not JSON: {e}"));
                continue;
            }
        };
        if v.get("stop").is_some() {
            break;
        }
        if v.get("status").is_some() {
            status(&node, "status");
            continue;
        }
        let r = if let Some(s) = v.get("send") {
            let kind = s
                .get("type")
                .and_then(|t| t.as_str())
                .unwrap_or("test.message");
            node.send(kind, bytes_of(s.get("payload")))
        } else if let Some(vals) = v.get("values") {
            match serde_json::from_value::<Vec<Value>>(vals.clone()) {
                Ok(vals) => node.send_values(&vals),
                Err(e) => Err(idn_common::err::invalid_input(e)),
            }
        } else if let Some(f) = v.get("file") {
            let name = f.get("name").and_then(|n| n.as_str()).unwrap_or("file.txt");
            let text = f.get("text").and_then(|t| t.as_str()).unwrap_or("");
            node.send_file(name, text.as_bytes().to_vec())
        } else if let Some(ans) = v.get("answer") {
            let id = ans.get("id").and_then(|i| i.as_str()).unwrap_or("");
            match waiting.lock_ok().remove(id) {
                Some(c) => {
                    let ok = ans.get("ok").and_then(|o| o.as_bool()).unwrap_or(true);
                    c.answer(ok, bytes_of(ans.get("payload")));
                    Ok(id.to_owned())
                }
                None => Err(idn_common::err::invalid_input(format!(
                    "no command {id:?} waiting"
                ))),
            }
        } else {
            Err(idn_common::err::invalid_input(
                "one of send, values, file, answer, status, stop",
            ))
        };
        match r {
            Ok(id) if v.get("answer").is_some() => {
                out(serde_json::json!({ "event": "answered", "id": id }))
            }
            Ok(id) => out(serde_json::json!({ "event": "sent", "id": id })),
            Err(e) => error(e),
        }
    }
    node.stop();
}

/// A payload as sent: a string as its text, anything else as JSON (none: `{}`).
fn bytes_of(v: Option<&serde_json::Value>) -> Vec<u8> {
    match v {
        Some(serde_json::Value::String(s)) => s.as_bytes().to_vec(),
        Some(v) => v.to_string().into_bytes(),
        None => b"{}".to_vec(),
    }
}
