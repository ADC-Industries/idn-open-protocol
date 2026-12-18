//! `idn-session`: the IDN Node's per-user helper (idn-node.md §N.12.2), with no window and
//! no icon (`idn_node::session_program`).

// No console window on Windows (started by the service, or at log-on).
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    idn_node::session_program::main()
}
