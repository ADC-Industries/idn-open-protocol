//! Lab tool (LAB-TESTS 605): checks site tokens the way a program on this machine would,
//! with the machine's membership from the local IDN Node.
//!   token_check [--engine ENGINE] [--any] TOKEN...
//! ENGINE defaults to `app:test`; `--any` also takes tokens for any machine of the site
//! (without it the check is pinned: `TokenCheck::pinned`). Prints one line a token:
//! `ok sub=… machine=…` or `refused: <why>`.

use idn_open_protocol::node::Node;
use idn_web::TokenCheck;

fn main() {
    let mut engine = "app:test".to_owned();
    let mut any = false;
    let mut tokens = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--engine" => engine = args.next().expect("--engine ENGINE"),
            "--any" => any = true,
            _ => tokens.push(a),
        }
    }
    if tokens.is_empty() {
        eprintln!("usage: token_check [--engine ENGINE] [--any] TOKEN...");
        std::process::exit(2);
    }
    let node = Node::connect("token-check").unwrap_or_else(|e| {
        eprintln!("token_check: no IDN Node: {e}");
        std::process::exit(1)
    });
    let e = node.enrollment().clone();
    let check = TokenCheck::builder(&engine).membership(move || Some(e.clone()));
    let check = if any { check } else { check.pinned() }.build();
    if !check.available() {
        eprintln!("token_check: this machine is in no site");
        std::process::exit(1);
    }
    let mut refused = false;
    for t in &tokens {
        match check.check(t) {
            Ok(c) => println!("ok sub={} machine={}", c.sub, c.machine),
            Err(e) => {
                refused = true;
                println!("refused: {e}");
            }
        }
    }
    std::process::exit(if refused { 3 } else { 0 });
}
