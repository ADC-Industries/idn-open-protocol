//! `idn session`: the `idn-session` program next to `idn` (the IDN Node's per-user helper,
//! [`idn_node_support::session::Agent`]; spec/extensions/idn-node.md §N.12.2),
//! run with the same arguments, so a terminal gets the same helper as the log-in does
//! (off Windows that includes the desktop worker for remote support). Only
//! `--autostart` and `--no-autostart` are handled here: they write this user's
//! `~/.config/autostart/idn-session.desktop`, which overrides an entry of the same name
//! in the system's autostart folder (`/etc/xdg/autostart/`, where the Linux components
//! zip's `share/idn-session.desktop` is put).

const USAGE: &str = "\
usage: idn session [--autostart | --no-autostart | idn-session's options]

  The IDN Node's side in this desktop session, with no window: runs the idn-session
  program next to idn with these arguments (see idn-session --help). It runs this
  computer's services as the IDN Node's settings ask (idn node set audio-… capture-…),
  each an idn process kept running, started again when it stops, stopped when no
  longer wanted; tells the Node the programs with sound, the displays and the encoders
  here; says when another computer asks to link; off Windows it is also the desktop
  worker for remote support. One program a session runs them (this one waits while
  another does).

  --autostart     add idn-session to this session's autostart
                  (~/.config/autostart/idn-session.desktop)
  --no-autostart  take it out: that file then says Hidden=true, which also hides the
                  entry of the same name in the system's autostart folder";

fn autostart_file() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("autostart").join("idn-session.desktop"))
}

/// The options handled here (the first of `idn session`'s arguments, which start at
/// `skip`): `Some` with the exit code when it was one of them, `None` to run
/// `idn-session` with the arguments.
pub fn own_option(skip: usize) -> Option<std::process::ExitCode> {
    let first = std::env::args().nth(skip)?;
    let done = match first.as_str() {
        "--autostart" => add_autostart(),
        "--no-autostart" => hide_autostart(),
        "-h" | "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        _ => return None,
    };
    Some(match done {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("idn session: {e}");
            std::process::ExitCode::FAILURE
        }
    })
}

/// This user's entry starting `idn-session` (the program itself, next to `idn`: it is
/// the one that also runs the desktop worker).
fn add_autostart() -> std::io::Result<()> {
    let file = autostart_file().ok_or_else(|| std::io::Error::other("no home folder"))?;
    let helper = crate::sibling("idn-session");
    // (A host's program takes its own arguments and the helper's name after it.)
    let before: String = helper.before.iter().map(|a| format!(" \"{a}\"")).collect();
    let program = &helper.program;
    std::fs::create_dir_all(file.parent().expect("a folder"))?;
    std::fs::write(
        &file,
        format!(
            "[Desktop Entry]\nType=Application\nName=IDN session\nComment=The IDN Node's side in this session: sound, screens and webcams to and from IDN\nExec=\"{}\"{before}\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n",
            program.display()
        ),
    )?;
    println!("added {}", file.display());
    Ok(())
}

/// Hidden=true (not the file deleted): the system's autostart folder may hold an
/// `idn-session.desktop` (the Linux components zip's), which an entry of the same name
/// here overrides.
fn hide_autostart() -> std::io::Result<()> {
    let file = autostart_file().ok_or_else(|| std::io::Error::other("no home folder"))?;
    std::fs::create_dir_all(file.parent().expect("a folder"))?;
    std::fs::write(
        &file,
        "[Desktop Entry]\nType=Application\nName=IDN session\nExec=idn-session\nNoDisplay=true\nHidden=true\nX-GNOME-Autostart-enabled=false\n",
    )?;
    println!("hidden: {} (Hidden=true)", file.display());
    Ok(())
}
