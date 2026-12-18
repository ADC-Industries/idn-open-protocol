//! Registering the Node as the machine's service (spec/extensions/idn-node.md §N.2):
//! a systemd unit on Linux, a service on Windows.

use std::io;
use std::path::PathBuf;

/// The service's state directory (§N.2).
pub fn system_state_dir() -> PathBuf {
    if cfg!(windows) {
        idn_common::service::program_data("IDN Node")
    } else if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/IDN Node")
    } else {
        // systemd's StateDirectory=idn-node.
        std::env::var_os("STATE_DIRECTORY")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/lib/idn-node"))
    }
}

// ---------------------------------------------------------------------------------------
// Linux

#[cfg(target_os = "linux")]
const UNIT: &str = "/etc/systemd/system/idn-node.service";
/// Virtual screens from the panel (§N.36): the service leaves a request, this path unit
/// starts the root helper that makes it.
#[cfg(target_os = "linux")]
const VSCREEN_PATH: &str = "/etc/systemd/system/idn-vscreen.path";
#[cfg(target_os = "linux")]
const VSCREEN_SERVICE: &str = "/etc/systemd/system/idn-vscreen.service";
#[cfg(target_os = "linux")]
const LIMITS: &str = "/etc/security/limits.d/95-idn.conf";
/// Remote control (R.25): the logged-in user may use `/dev/uinput` (a screen's keyboard
/// and mouse from the site's receivers), as Steam's and Sunshine's rules allow; the module
/// is loaded at boot.
#[cfg(target_os = "linux")]
const UINPUT_RULE: &str = "/etc/udev/rules.d/70-idn-uinput.rules";
#[cfg(target_os = "linux")]
const UINPUT_MODULE: &str = "/etc/modules-load.d/idn-uinput.conf";
/// The actions a command may run as the service's user (idn-node.md §N.47.4): root's
/// file alone, named to the service by `IDN_ACTIONS`.
#[cfg(target_os = "linux")]
const ACTIONS_DIR: &str = "/etc/idn-node";
/// The polkit rule (§N.47.4): the service's user may reboot, and restart a service, only
/// when root's actions file has an action for it (`idn-node polkit-check` answers).
#[cfg(target_os = "linux")]
const POLKIT_RULE: &str = "/usr/share/polkit-1/rules.d/50-idn-node.rules";

/// One argument as a JavaScript string, quoted.
#[cfg(target_os = "linux")]
fn js_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// One word of a systemd unit's `ExecStart=`, quoted: systemd splits the line at spaces
/// and expands `%` specifiers and `$` variables there.
#[cfg(target_os = "linux")]
fn exec_word(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$")
    )
}

/// The Node's program (`node`, [`crate::program::node_program`]) with `args` as a systemd
/// `ExecStart=` line: the program and the arguments before its own, each quoted.
#[cfg(target_os = "linux")]
fn exec_line(node: &idn_common::paths::Helper, args: &str) -> String {
    let mut line = exec_word(&node.program.to_string_lossy());
    for a in &node.before {
        line.push(' ');
        line.push_str(&exec_word(a));
    }
    format!("{line} {args}")
}

/// The polkit rule's text, asking the Node's program (`node`) `polkit-check`: the program
/// and the arguments before its own, each a JavaScript string.
#[cfg(target_os = "linux")]
fn polkit_rule(node: &idn_common::paths::Helper) -> String {
    let argv = std::iter::once(node.program.to_string_lossy().into_owned())
        .chain(node.before.iter().cloned())
        .chain(["polkit-check".to_owned()])
        .map(|a| js_string(&a))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"// IDN Node (idn-node.md §N.47.4; written by `idn-node service install`): its service
// runs as the user idn-node, which may reboot the machine and restart a service only when
// root's /etc/idn-node/actions.toml has an action for it (`idn-node polkit-check`
// answers, reading only that file). Nothing else.
polkit.addRule(function (action, subject) {{
    if (subject.user != "idn-node") {{
        return polkit.Result.NOT_HANDLED;
    }}
    var check = function (args) {{
        try {{
            polkit.spawn([{argv}].concat(args));
            return true;
        }} catch (e) {{
            return false;
        }}
    }};
    // (Also past an inhibitor, e.g. an update in progress: root's reboot action means
    // the reboot.)
    if (action.id == "org.freedesktop.login1.reboot" ||
        action.id == "org.freedesktop.login1.reboot-multiple-sessions" ||
        action.id == "org.freedesktop.login1.reboot-ignore-inhibit") {{
        return check(["reboot"]) ? polkit.Result.YES : polkit.Result.NOT_HANDLED;
    }}
    if (action.id == "org.freedesktop.systemd1.manage-units" &&
        action.lookup("verb") == "restart") {{
        var unit = action.lookup("unit");
        return unit && check(["restart", unit]) ? polkit.Result.YES : polkit.Result.NOT_HANDLED;
    }}
    return polkit.Result.NOT_HANDLED;
}});
"#
    )
}

/// A system file written, its folder made if the system has none (a lab round: a
/// machine without udev had no /etc/udev/rules.d), an error naming the file.
#[cfg(target_os = "linux")]
fn write_conf(path: &str, text: &str) -> io::Result<()> {
    let p = std::path::Path::new(path);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
    }
    std::fs::write(p, text).map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))
}

#[cfg(target_os = "linux")]
fn sh(cmd: &str, args: &[&str]) -> io::Result<bool> {
    use idn_common::cmd::RunWithin as _;
    Ok(std::process::Command::new(cmd)
        .args(args)
        .status_within(std::time::Duration::from_secs(120))?
        .success())
}

#[cfg(target_os = "linux")]
pub fn install() -> io::Result<()> {
    // SAFETY: no arguments.
    if unsafe { libc::geteuid() } != 0 {
        return Err(io::Error::other("run `sudo idn-node service install`"));
    }
    // This program, or the host program that carries it (its path as it is).
    let node = crate::program::node_program();
    write_conf(POLKIT_RULE, &polkit_rule(&node))?;
    std::fs::create_dir_all(ACTIONS_DIR)
        .map_err(|e| io::Error::new(e.kind(), format!("{ACTIONS_DIR}: {e}")))?;
    // The group whose members' programs may use the Node (§N.3), and the service's account.
    sh("groupadd", &["-f", "--system", "idn"])?;
    // Real-time audio for the group's programs where RealtimeKit isn't there (a machine
    // without a desktop): the mixer's 2 ms clock and the plugin host's threads ask for it
    // (idn-mixer.md, priorities); members may ask, nothing gets it unasked. From their next
    // login.
    write_conf(
        LIMITS,
        "# IDN: real-time scheduling for the mixer's clock and plugin threads (idn-node service install).\n\
         @idn - rtprio 60\n",
    )?;
    write_conf(
        UINPUT_RULE,
        "# IDN: a screen's keyboard and mouse used by the site's receivers (idn-node service install).\n\
         KERNEL==\"uinput\", SUBSYSTEM==\"misc\", TAG+=\"uaccess\", OPTIONS+=\"static_node=uinput\"\n",
    )?;
    write_conf(UINPUT_MODULE, "uinput\n")?;
    // The unit's extra groups (SupplementaryGroups= below) made where a minimal system has
    // none (a lab round: the service didn't start without them).
    for g in ["render", "video", "audio", "dialout"] {
        let _ = sh("groupadd", &["-f", "--system", g]);
    }
    let _ = sh("modprobe", &["uinput"]);
    let _ = sh("udevadm", &["control", "--reload"]);
    let _ = sh("udevadm", &["trigger", "--name-match=uinput"]);
    // Asked quietly (a lab round: "id: 'idn-node': no such user" printed before it
    // was made).
    let has_user = {
        use idn_common::cmd::RunWithin as _;
        std::process::Command::new("id")
            .args(["-u", "idn-node"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status_within(std::time::Duration::from_secs(120))?
            .success()
    };
    if !has_user {
        sh(
            "useradd",
            &[
                "--system",
                "--no-create-home",
                "--home-dir",
                "/var/lib/idn-node",
                "--gid",
                "idn",
                "--shell",
                "/usr/sbin/nologin",
                "idn-node",
            ],
        )?;
    }
    // Made now (as root, group `idn`), so the service can write in it.
    if let Err(e) = crate::media::make_dir(&crate::media::media_dir(std::path::Path::new(""), true))
    {
        eprintln!("idn-node: the media folder: {e}");
    }
    std::fs::write(UNIT, unit_text(&node))?;
    std::fs::write(
        VSCREEN_PATH,
        "[Unit]\nDescription=IDN Node virtual screens (the panel asks; idn-vscreen.service makes them)\n\n\
         [Path]\nPathExists=/var/lib/idn-node/vscreen/apply\nUnit=idn-vscreen.service\n\n\
         [Install]\nWantedBy=multi-user.target\n",
    )?;
    std::fs::write(VSCREEN_SERVICE, vscreen_text(&node))?;
    sh("systemctl", &["daemon-reload"])?;
    if !sh("systemctl", &["enable", "--now", "idn-vscreen.path"])? {
        eprintln!(
            "idn-node: systemctl could not start idn-vscreen.path: the panel can't make virtual screens"
        );
    }
    if !sh("systemctl", &["enable", "--now", "idn-node.service"])? {
        return Err(io::Error::other(
            "systemctl could not start idn-node.service",
        ));
    }
    println!("IDN Node installed and started (systemctl status idn-node).");
    // The user who ran sudo can use it after logging in again.
    if let Ok(u) = std::env::var("SUDO_USER")
        && !u.is_empty()
        && u != "root"
        && sh("usermod", &["-aG", "idn", &u])?
    {
        println!("Added {u} to group idn: log out and in again for programs to reach the Node.");
    }
    println!("Other accounts (a presentation server's service user): usermod -aG idn ACCOUNT");
    Ok(())
}

/// The root helper's unit that makes the virtual screens the panel asks for, run by the
/// Node's program `node`.
#[cfg(target_os = "linux")]
fn vscreen_text(node: &idn_common::paths::Helper) -> String {
    format!(
        "[Unit]\nDescription=IDN Node virtual screen helper\n\n[Service]\nType=oneshot\n\
         ExecStart={}\nTimeoutStartSec=15min\n",
        exec_line(node, "virtual-screen apply /var/lib/idn-node/vscreen")
    )
}

/// The service's unit, running the Node's program `node`. A host program that carries the
/// Node gets its helper switches set here too, so the helpers the service starts are
/// found the same way.
#[cfg(target_os = "linux")]
fn unit_text(node: &idn_common::paths::Helper) -> String {
    let exec = exec_line(node, "run");
    // (Quoted for systemd as `ExecStart=`'s words are; `$` is no variable here.)
    let env: String = node
        .env
        .iter()
        .map(|(k, v)| {
            let kv = format!("{k}={v}")
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%");
            format!("Environment=\"{kv}\"\n")
        })
        .collect();
    format!(
        "[Unit]
Description=IDN Node (the machine's IDN site identity and its API)
After=network-online.target
Wants=network-online.target

[Service]
ExecStart={exec}
{env}User=idn-node
Group=idn
# The GPU (VA-API) for the site link's encoders (idn-remote.md X.12.1); the screens and
# sound cards for the display service with no desktop (apps.display_boot, §D.8.9).
SupplementaryGroups=render video audio dialout
# Its actions (the modules', §N.47.4) only from root's file; reboot and restarts through
# the polkit rule (50-idn-node.rules), nothing else as root.
Environment=IDN_ACTIONS=/etc/idn-node/actions.toml
RuntimeDirectory=idn-node
RuntimeDirectoryMode=0750
StateDirectory=idn-node
StateDirectoryMode=0700
UMask=0007
# The site clock's PTP ports 319 and 320 (below 1024): without this the service always
# fell back to 10319/10320, which AES67 equipment doesn't hear.
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
# Real-time scheduling for the programs it starts (the desk in a network device's rings):
# limits.d applies at a log-on, not to services (the headless desk ran without it).
LimitRTPRIO=60
Restart=on-failure
RestartSec=2
NoNewPrivileges=true
ProtectSystem=strict
# The media folder every user reads (read-only under strict, so
# media sent to the machine was refused); `-`: no failure if it is missing.
ReadWritePaths=-/var/lib/idn-media
# Read-only, not hidden: users' programs keep their logs in their homes
# (~/.local/state/…/logs), which the Site Manager's log snapshots read (§N.16; hidden,
# every one failed on Linux).
ProtectHome=read-only
PrivateTmp=true

[Install]
WantedBy=multi-user.target
"
    )
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> io::Result<()> {
    // SAFETY: no arguments.
    if unsafe { libc::geteuid() } != 0 {
        return Err(io::Error::other("run `sudo idn-node service uninstall`"));
    }
    let _ = sh("systemctl", &["disable", "--now", "idn-node.service"]);
    let _ = sh("systemctl", &["disable", "--now", "idn-vscreen.path"]);
    let _ = std::fs::remove_file(VSCREEN_PATH);
    let _ = std::fs::remove_file(VSCREEN_SERVICE);
    let _ = std::fs::remove_file(UNIT);
    let _ = std::fs::remove_file(LIMITS);
    let _ = std::fs::remove_file(UINPUT_RULE);
    let _ = std::fs::remove_file(UINPUT_MODULE);
    let _ = std::fs::remove_file(POLKIT_RULE);
    let _ = sh("systemctl", &["daemon-reload"]);
    println!(
        "IDN Node stopped and removed. Kept: its state (the machine's key and site membership) \
         in {}, {ACTIONS_DIR}, the user idn-node, the group idn and the media folder.",
        system_state_dir().display()
    );
    Ok(())
}

#[cfg(not(windows))]
pub fn run_as_service() -> io::Result<()> {
    Err(io::Error::other(
        "`idn-node service` is for the Windows service manager; use `idn-node run`",
    ))
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn install() -> io::Result<()> {
    Err(io::Error::other(
        "not available on this system yet (macOS: later)",
    ))
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn uninstall() -> io::Result<()> {
    install()
}

// ---------------------------------------------------------------------------------------
// Windows

#[cfg(windows)]
const NAME: &str = "idn-node";

/// One of Windows' own programs (`icacls.exe`, `WindowsPowerShell\v1.0\powershell.exe`)
/// by its full path in `%SystemRoot%\System32`. The service runs them as SYSTEM: by bare
/// name, the first one found on the search path would run.
#[cfg(windows)]
pub(crate) fn system_tool(name: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from)
        .join("System32")
        .join(name)
}

/// Windows PowerShell's program ([`system_tool`]).
#[cfg(windows)]
pub(crate) fn powershell() -> PathBuf {
    system_tool(r"WindowsPowerShell\v1.0\powershell.exe")
}

#[cfg(windows)]
pub fn install() -> io::Result<()> {
    use std::ffi::OsString;
    use windows_service::service::{
        ServiceAccess, ServiceErrorControl, ServiceInfo, ServiceStartType, ServiceType,
    };
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    let m = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|e| io::Error::other(format!("{e} (run as administrator)")))?;
    let dir = system_state_dir();
    std::fs::create_dir_all(&dir)?;
    // The state directory holds the machine's keys: SYSTEM and administrators only (a
    // link or junction there refused: installing goes no further).
    idn_common::fsutil::lock_down_dir(&dir)?;
    // This program, or the host program that carries it with the arguments before its own.
    let node = crate::program::node_program();
    let mut launch_arguments: Vec<OsString> = node.before.iter().map(OsString::from).collect();
    launch_arguments.push(OsString::from("service"));
    let info = ServiceInfo {
        name: OsString::from(NAME),
        display_name: OsString::from("IDN Node"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: node.program,
        launch_arguments,
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    // Installed before (an upgrade, or this program moved by the installer): the service
    // now runs this copy.
    let access = ServiceAccess::QUERY_STATUS
        | ServiceAccess::STOP
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::START;
    let (s, updated) = match m.open_service(NAME, access) {
        Ok(s) => {
            stop_and_wait(&s)?;
            s.change_config(&info)
                .map_err(|e| io::Error::other(e.to_string()))?;
            (s, true)
        }
        Err(_) => (
            m.create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)
                .map_err(|e| io::Error::other(e.to_string()))?,
            false,
        ),
    };
    let _ = s.set_description(
        "The machine's IDN site identity and its API (http://127.0.0.1:29200/api/v1/).",
    );
    // Started again after a failure (a crash, or a failed start reported as one), as
    // Linux's Restart= does: 5 s, three times a day.
    {
        use windows_service::service::{
            ServiceAction, ServiceActionType, ServiceFailureActions, ServiceFailureResetPeriod,
        };
        let restart = ServiceAction {
            action_type: ServiceActionType::Restart,
            delay: std::time::Duration::from_secs(5),
        };
        let _ = s.update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(std::time::Duration::from_secs(86_400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![restart.clone(), restart.clone(), restart]),
        });
        let _ = s.set_failure_actions_on_non_crash_failures(true);
    }
    s.start::<&str>(&[])
        .map_err(|e| io::Error::other(e.to_string()))?;
    if updated {
        println!(
            "IDN Node updated and started (it runs {}).",
            info.executable_path.display()
        );
    } else {
        println!("IDN Node installed and started (`idn-node status` shows it).");
    }
    Ok(())
}

/// Stops the service if it runs, and waits (up to 30 s) until it has.
#[cfg(windows)]
fn stop_and_wait(s: &windows_service::service::Service) -> io::Result<()> {
    use windows_service::service::ServiceState;
    let state = || s.query_status().map(|st| st.current_state);
    if state().is_ok_and(|st| st != ServiceState::Stopped) {
        let _ = s.stop();
        for _ in 0..60 {
            if state().is_ok_and(|st| st == ServiceState::Stopped) {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        return Err(io::Error::other(
            "the IDN Node service didn't stop within 30 s",
        ));
    }
    Ok(())
}

#[cfg(windows)]
pub fn uninstall() -> io::Result<()> {
    use windows_service::service::ServiceAccess;
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    let m = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| io::Error::other(format!("{e} (run as administrator)")))?;
    let s = m
        .open_service(
            NAME,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
    // Stopped first, so the program can be deleted right after (the installer's uninstaller).
    let _ = stop_and_wait(&s);
    s.delete().map_err(|e| io::Error::other(e.to_string()))?;
    println!(
        "IDN Node removed. Its state (the machine's key and site membership) stays in {}.",
        system_state_dir().display()
    );
    Ok(())
}

/// Runs as the Windows service (`idn-node service`): its folder's access set right first
/// (as SYSTEM, its owner: files an earlier build left with no access at all are mended
/// there, Alpha61–64); a start that fails says so to Windows and in `service-error.txt`
/// ([`idn_common::service::run_service`]).
#[cfg(windows)]
pub fn run_as_service() -> io::Result<()> {
    let place = crate::host::Place::system();
    // The library's lines into the Node's log, as `idn-node run` has them.
    idn_open_protocol::log::set_logger(crate::host::library_line);
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let dir = place.state.clone();
    idn_common::service::run_service(
        NAME,
        &dir,
        move || {
            let _ = stop_tx.send(());
        },
        move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?
                .block_on(crate::host::serve(
                    place,
                    None,
                    None,
                    Some(stop_rx),
                    Some(crate::link::service::listen_default()),
                ))
        },
    )
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use idn_common::paths::Helper;
    use std::path::PathBuf;

    fn plain() -> Helper {
        Helper {
            program: PathBuf::from("/usr/lib/idn/bin/idn-node"),
            before: Vec::new(),
            env: Vec::new(),
        }
    }

    fn hosted() -> Helper {
        Helper {
            program: PathBuf::from("/opt/my app/app"),
            before: vec!["--idn-helper".into(), "idn-node".into()],
            env: vec![
                ("IDN_HELPER_PROGRAM".into(), "/opt/my app/app".into()),
                ("IDN_HELPER_ARGS".into(), "[\"--idn-helper\"]".into()),
            ],
        }
    }

    /// The service, the virtual screen helper and the polkit rule run the Node's program:
    /// the program of its own, or the host's with the arguments before the Node's, each
    /// quoted for systemd and for JavaScript.
    #[test]
    fn the_service_runs_the_program_or_the_host_with_its_arguments() {
        let unit = super::unit_text(&plain());
        assert!(
            unit.contains("\nExecStart=\"/usr/lib/idn/bin/idn-node\" run\nUser=idn-node\n"),
            "{unit}"
        );
        assert!(!unit.contains("IDN_HELPER_"));
        assert!(
            super::vscreen_text(&plain()).contains(
                "\nExecStart=\"/usr/lib/idn/bin/idn-node\" virtual-screen apply /var/lib/idn-node/vscreen\n"
            )
        );
        assert!(super::polkit_rule(&plain()).contains(
            r#"polkit.spawn(["/usr/lib/idn/bin/idn-node", "polkit-check"].concat(args));"#
        ));
        let unit = super::unit_text(&hosted());
        assert!(
            unit.contains("\nExecStart=\"/opt/my app/app\" \"--idn-helper\" \"idn-node\" run\n"),
            "{unit}"
        );
        assert!(
            unit.contains("\nEnvironment=\"IDN_HELPER_PROGRAM=/opt/my app/app\"\n"),
            "{unit}"
        );
        assert!(
            unit.contains("\nEnvironment=\"IDN_HELPER_ARGS=[\\\"--idn-helper\\\"]\"\n"),
            "{unit}"
        );
        assert!(super::vscreen_text(&hosted()).contains(
            "\nExecStart=\"/opt/my app/app\" \"--idn-helper\" \"idn-node\" virtual-screen apply /var/lib/idn-node/vscreen\n"
        ));
        assert!(super::polkit_rule(&hosted()).contains(
            r#"polkit.spawn(["/opt/my app/app", "--idn-helper", "idn-node", "polkit-check"].concat(args));"#
        ));
        // What systemd and JavaScript would read otherwise: escaped.
        assert_eq!(super::exec_word(r#"a"b\c%d$e"#), r#""a\"b\\c%%d$$e""#);
        assert_eq!(super::js_string(r#"a"b\c"#), r#""a\"b\\c""#);
    }
}
