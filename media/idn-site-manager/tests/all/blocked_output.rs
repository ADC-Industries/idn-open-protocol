//! The program with its output going into a pipe that is full and that nobody reads: it
//! starts, serves and stops all the same. (Its main thread printed the start line itself, and
//! stood there before a port was open.)

use idn_common::testing::{TempDir, test_port, wait_for};
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// Ended with the test, whatever becomes of it.
struct Program(Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A pipe that takes no more: its end to read (kept, never read) and the one to write.
fn full_pipe() -> (std::io::PipeReader, std::io::PipeWriter) {
    let (read, write) = std::io::pipe().unwrap();
    let waits = |yes: bool| {
        // SAFETY: flags of a descriptor of this test's own.
        unsafe {
            let flags = libc::fcntl(write.as_raw_fd(), libc::F_GETFL);
            let flags = match yes {
                true => flags & !libc::O_NONBLOCK,
                false => flags | libc::O_NONBLOCK,
            };
            assert_eq!(libc::fcntl(write.as_raw_fd(), libc::F_SETFL, flags), 0);
        }
    };
    waits(false);
    let filled = loop {
        // (By the byte at the end: a page not full yet takes a short line.)
        if let Err(e) = (&write).write(b".") {
            break e;
        }
    };
    assert_eq!(filled.kind(), std::io::ErrorKind::WouldBlock);
    waits(true);
    (read, write)
}

#[test]
fn it_serves_and_stops_while_nobody_reads_its_output() {
    const LONG: Duration = Duration::from_secs(60);
    let dir = TempDir::new("idn-sm-blocked-output");
    let (discovery, api, http) = (test_port(), test_port(), test_port());
    let (_unread, write) = full_pipe();
    let mut program = Program(
        Command::new(env!("CARGO_BIN_EXE_idn-site-manager"))
            .arg("--trust-dir")
            .arg(dir.join("sm"))
            .args(["--port", &discovery.to_string()])
            .args(["--panel-port", &api.to_string()])
            .args(["--http-port", &http.to_string()])
            .args(["--quic-port", "off", "--no-announce"])
            .env("IDN_STATE_DIR", dir.join("state"))
            .env("IDN_NODE", "off")
            .env("IDN_VOICE", "off")
            .env_remove("IDN_STORE")
            .env_remove("IDN_SIDECAR")
            .env_remove("IDN_TENANTS")
            .stdin(Stdio::null())
            .stdout(write.try_clone().unwrap())
            .stderr(write)
            .spawn()
            .unwrap(),
    );
    for (what, port) in [("discovery", discovery), ("the API", api), ("HTTP", http)] {
        wait_for(what, LONG, || {
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
    }
    // SAFETY: a signal to this test's own child, not waited for yet.
    assert_eq!(
        unsafe { libc::kill(program.0.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    wait_for("its end", LONG, || program.0.try_wait().unwrap().is_some());
    assert!(program.0.try_wait().unwrap().unwrap().success());
}
