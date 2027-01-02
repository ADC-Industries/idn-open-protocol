//! Small pieces every IDN program shares, below the protocol library (which uses them
//! too): saving files safely ([`fsutil`]), where a program keeps its state ([`paths`]),
//! real-time threads for sound ([`rt`]) and their short pauses ([`pause`]), JPEG pictures ([`jpeg`]), sizes, on/off and
//! base64 ([`text`]), secrets that never show in a debug line ([`secret`]), hex ([`hex`]),
//! `io::Error`s by kind ([`err`]), why something was
//! refused as a fixed word, and the error that carries it ([`code`]), retry waits
//! ([`backoff`]), message bodies read as they come ([`body`]), the one logger ([`log`]), whether a peer's version works with this
//! program's ([`compat`]), running helper programs, started again when they stop
//! ([`supervisor`]), work done in order behind the thread that asks ([`line`]), where IDN's
//! programs are ([`paths`]), the speech-to-text models offered
//! ([`speech`]), the log of who listened to what as the library and Voice keep and give it
//! ([`listened`]), media files read and made in a program of their own ([`media_worker`]),
//! pictures waiting between two threads, limited by time ([`waiting`]),
//! and owned tokio runtimes
//! (`runtime`, feature `tokio`), and the guard that keeps a panic of ours from ending the
//! program that called us ([`entry`]). Only the standard library, the system's own interfaces
//! and serde_json (saved files): nothing here is worth a heavy dependency. `STYLE.md`
//! lists the shared helpers and when to use each.

#[cfg(windows)]
pub mod ask_stop;
pub mod backoff;
pub mod body;
pub mod clock_mark;
pub mod cmd;
pub mod code;
pub mod compat;
pub mod edid;
pub mod entry;
pub mod epoch;
pub mod err;
pub mod ffmpeg;
pub mod fine_wait;
pub mod font5x7;
pub mod fsutil;
pub mod gpu_load;
pub mod heartbeat;
pub mod hex;
pub mod jpeg;
pub mod lab_stall;
pub mod line;
pub mod listened;
pub mod log;
pub mod machine;
pub mod media_worker;
pub mod memory;
pub mod module;
pub mod net;
pub mod netrings;
pub mod offlimits;
pub mod paths;
pub mod pause;
pub mod pcm;
pub mod ports;
pub mod removed;
pub mod rt;
#[cfg(feature = "tokio")]
pub mod runtime;
pub mod screens;
pub mod secret;
pub mod service;
pub mod shm;
pub mod soon;
pub mod speech;
pub mod supervisor;
pub mod switches;
pub mod sync;
#[doc(hidden)]
pub mod testing;
pub mod text;
pub mod waiting;
pub mod wav;
#[cfg(windows)]
pub mod win;
pub mod worker;

#[cfg(test)]
mod workspace_tests {
    /// The README's Layout names every crate of the workspace (`Cargo.toml`'s
    /// `members`), so a new crate is described there too.
    #[test]
    fn the_readme_layout_names_every_workspace_crate() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let cargo = std::fs::read_to_string(root.join("Cargo.toml")).expect("Cargo.toml");
        let readme = std::fs::read_to_string(root.join("README.md")).expect("README.md");
        let members = cargo
            .split("members = [")
            .nth(1)
            .and_then(|m| m.split(']').next())
            .expect("the workspace's members");
        let layout = readme
            .split("## Layout")
            .nth(1)
            .and_then(|l| l.split("\n## ").next())
            .expect("README.md's Layout");
        let missing: Vec<&str> = members
            .split('"')
            .skip(1)
            .step_by(2)
            .filter_map(|m| m.rsplit('/').next())
            .filter(|name| !layout.contains(&format!("`{name}`")))
            .collect();
        assert!(missing.is_empty(), "not in README.md's Layout: {missing:?}");
    }
}
