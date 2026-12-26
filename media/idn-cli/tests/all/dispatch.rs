//! `idn` runs its commands: by subcommand (never by the name it runs under), and says which there are.

use std::process::Command;

fn idn() -> Command {
    Command::new(env!("CARGO_BIN_EXE_idn"))
}

fn text(c: &mut Command) -> (i32, String) {
    let o = c.output().unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr),
    )
}

#[test]
fn commands_by_subcommand_only() {
    let (code, out) = text(idn().arg("help"));
    assert_eq!(code, 0);
    for c in [
        "send", "recv", "find", "mixer", "audio", "node", "switcher", "route",
    ] {
        assert!(out.contains(&format!("  {c} ")), "{c} missing:\n{out}");
    }
    // A command inside: its own usage and version, its arguments after the command.
    let (code, out) = text(idn().args(["find", "--help"]));
    assert_eq!(code, 0);
    assert!(out.contains("--seconds"), "{out}");
    let (_, out) = text(idn().args(["send", "--version"]));
    assert!(out.starts_with("idn send "), "{out}");
    let (code, out) = text(idn().args(["nosuch"]));
    assert_eq!(code, 2);
    assert!(out.contains("no command \"nosuch\""), "{out}");
    // Under another name (the old `idn-doctor`): no command of its own any more, the
    // first argument is the command.
    #[cfg(unix)]
    {
        let dir = idn_common::testing::TempDir::new("idn-cli");
        let link = dir.join("idn-doctor");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_idn"), &link).unwrap();
        let (code, out) = text(Command::new(&link).arg("summary"));
        assert_eq!(code, 2);
        assert!(out.contains("no command \"summary\""), "{out}");
    }
}

/// A program that isn't installed ends with status 5, which whoever keeps `idn` running
/// takes as "can't run here" (any other is a start again every few seconds).
#[test]
fn a_missing_program_is_status_5() {
    let dir = idn_common::testing::TempDir::new("idn-cli-alone");
    let alone = dir.join(idn_common::paths::exe_name("idn"));
    // (Alone in a folder: never a symbolic link, which leads back to where the others are.)
    let built = env!("CARGO_BIN_EXE_idn");
    if std::fs::hard_link(built, &alone).is_err() {
        std::fs::copy(built, &alone).unwrap();
    }
    let (code, out) = text(Command::new(&alone).arg("aoip"));
    assert_eq!(code, 5, "{out}");
    assert!(out.contains("isn't installed on this computer"), "{out}");
}

/// The Site Manager's API key given to the doctor is in nothing it prints, also when the
/// Site Manager doesn't answer.
#[test]
fn the_doctor_never_prints_the_api_key() {
    const KEY: &str = "a-key-nobody-may-read";
    let url = format!("https://127.0.0.1:{}", idn_common::testing::test_port());
    for json in [true, false] {
        let mut c = idn();
        c.args(["doctor", "--no-node", "--only", "off_site"])
            .args(["--site-manager", &url])
            .env("IDN_API_KEY", KEY);
        if json {
            c.arg("--json");
        }
        let (code, out) = text(&mut c);
        assert_eq!(code, 1, "{out}");
        assert!(out.contains("didn't answer"), "{out}");
        assert!(!out.contains(KEY), "{out}");
    }
}

/// IDN Data started before the machine's Node says that it waits and serves nothing
/// meanwhile; with the Node turned off it starts at once.
#[cfg(unix)]
#[test]
fn data_waits_for_the_node() {
    use std::io::BufRead;
    use std::process::{Child, Stdio};
    struct Ends(Child);
    impl Drop for Ends {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = idn_common::testing::TempDir::new("idn-cli-data");
    let start = |node: &std::ffi::OsStr, port: u16| {
        let child = idn()
            .args(["data", "--no-lan", "--port", &port.to_string()])
            // (Any program that takes --version: nothing is fetched.)
            .args(["--yt-dlp", "/bin/true"])
            .arg("--state-dir")
            .arg(dir.join("data"))
            .env("IDN_STATE_DIR", dir.join("state"))
            .env("IDN_NODE", node)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Ends(child)
    };
    let port = idn_common::testing::test_port();
    let mut waits = start(dir.join("no-node.sock").as_os_str(), port);
    let lines = std::io::BufReader::new(waits.0.stderr.take().unwrap()).lines();
    let said = lines
        .map_while(Result::ok)
        .find(|l| l.contains("waiting for the IDN Node"));
    assert!(said.is_some(), "it ended without waiting");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(waits.0.try_wait().unwrap().is_none(), "it still waits");
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    drop(waits);

    let port = idn_common::testing::test_port();
    let _runs = start("off".as_ref(), port);
    super::common::connect_when_up(port);
}
