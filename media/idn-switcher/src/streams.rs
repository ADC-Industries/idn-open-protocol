//! Stream inputs (spec/extensions/idn-switcher.md §S.22): each stream is taken in by
//! `idn-codec ingest`, its own program next to the switcher, as an ordinary source of the
//! site ("HOST (NAME)"), which any receiver can use; the switcher takes it from its fixed
//! local port like any input. The program is started again if it ends, and stops when the
//! switcher does (its standard input closes, `--parent-pipe`).

use crate::downmix::Downmix;
use idn_common::supervisor::{ChildSpec, Event, Keeper};
use idn_common::sync::LockOk as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// `idn-codec` in IDN's programs folder (this program's, or the one a program hosting
/// IDN set), else on the `PATH`.
pub fn ingest_exe() -> PathBuf {
    idn_common::paths::program_or_name("idn-codec")
}

/// How a stream input is doing, from its program's `status` lines.
#[derive(Clone, Debug, Default)]
pub struct StreamStatus {
    /// "connecting", "receiving", "waiting: …", or "stopped: …" when the program ended.
    pub state: String,
    /// The video, e.g. "h264 1920x1080".
    pub video: Option<String>,
    /// Pictures taken in.
    pub pictures: u64,
    /// Times the stream was opened again.
    pub reconnects: u64,
    /// Receivers of its source (the switcher among them).
    pub receivers: u64,
    /// The channels its sound has, and those it is sent as (`None`: no sound yet).
    pub source_channels: Option<u64>,
    pub sent_channels: Option<u64>,
    /// What each channel sent is, of three or more (`FL`, `FR`, `FC`, `LFE`, `BL`…; `None`:
    /// fewer, or the stream doesn't tell).
    pub layout: Option<Vec<String>>,
}

/// The channels a stream's sound is sent as unless more are asked for (stereo), and the
/// most.
pub const CHANNELS: u32 = 2;
pub const MAX_CHANNELS: u32 = 8;

/// How long a stream input's program has to end once its input is closed.
const GOODBYE: Duration = Duration::from_secs(1);

/// The environment variable `idn-codec ingest` reads the stream's address from.
const INGEST_URL: &str = "IDN_CODEC_INGEST_URL";

/// One stream input's program, kept running by the shared rules
/// (`idn_common::supervisor`: started again after a wait that grows while it keeps
/// ending; back to the first wait once it receives); stopped when dropped.
pub struct StreamIn {
    _keeper: Keeper,
    port: u16,
    channels: u32,
    status: Arc<Mutex<StreamStatus>>,
    downmix: Arc<Downmix>,
}

impl StreamIn {
    /// Starts taking `url` in as the source `name` with the program `exe`, its sound sent
    /// as `channels` (1 to [`MAX_CHANNELS`]; more than two: the stream's own, unmixed). It
    /// waits for the machine's IDN Node, which its source's encryption comes from, unless
    /// `no_node`.
    pub fn start(
        exe: &Path,
        url: &str,
        name: &str,
        channels: u32,
        no_node: bool,
    ) -> std::io::Result<StreamIn> {
        // A fixed port, so the input finds it again after a restart: one the system never
        // hands out by itself, so no other socket takes it between restarts.
        let port = idn_common::net::kept_port();
        let status = Arc::new(Mutex::new(StreamStatus {
            state: "connecting".into(),
            ..Default::default()
        }));
        let st = status.clone();
        let downmix = Arc::new(Downmix::default());
        let told = downmix.clone();
        // (The address goes in its environment: everyone on the machine can read a program's
        // command line, the password or key in it too. Its lines can quote the address: a
        // password in it stays out of the log.)
        let (whole, shown) = (url.to_owned(), crate::address::hide_password(url));
        let spec = ChildSpec::new(exe)
            .args([
                "ingest".to_owned(),
                "--name".to_owned(),
                name.to_owned(),
                "--port".to_owned(),
                port.to_string(),
                "--channels".to_owned(),
                channels.to_string(),
                "--status".to_owned(),
                // It ends when this process does, however it ends (its input closes).
                "--parent-pipe".to_owned(),
            ])
            .args(no_node.then(|| "--no-node".to_owned()))
            .env(INGEST_URL, url)
            .stdin_goodbye(GOODBYE)
            .mask(move |line| line.replace(&whole, &shown))
            .watch(move |kept, e| match e {
                Event::Started => {}
                Event::Line {
                    text,
                    error_output: true,
                } => {
                    if let Some(v) = text
                        .strip_prefix("status ")
                        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
                    {
                        let mut s = st.lock_ok();
                        s.state = v["state"].as_str().unwrap_or_default().to_owned();
                        s.video = v["video"].as_str().map(str::to_owned);
                        s.pictures = v["pictures"].as_u64().unwrap_or(0);
                        s.reconnects = v["reconnects"].as_u64().unwrap_or(0);
                        s.receivers = v["receivers"].as_u64().unwrap_or(0);
                        s.source_channels = v["source_channels"].as_u64();
                        s.sent_channels = v["sent_channels"].as_u64();
                        s.layout = v["layout"].as_array().map(|l| {
                            let name = |x: &serde_json::Value| x.as_str().unwrap_or("").to_owned();
                            l.iter().map(name).collect()
                        });
                        told.said(s.source_channels, s.layout.as_deref());
                        if s.state == "receiving" {
                            kept.ran_well();
                        }
                    }
                }
                Event::Line { .. } => {}
                // The program ended: why, from its last line.
                Event::Ended { .. } => {
                    let last = kept.state().line;
                    let why = last.trim_start_matches("idn-codec: ").trim();
                    st.lock_ok().state = if why.is_empty() || why.starts_with("status ") {
                        "stopped".into()
                    } else {
                        format!("stopped: {why}")
                    };
                }
            });
        Ok(StreamIn {
            _keeper: Keeper::start(spec),
            port,
            channels,
            status,
            downmix,
        })
    }

    /// Where the switcher takes it from.
    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// The channels its sound was asked to be sent as.
    pub fn channels(&self) -> u32 {
        self.channels
    }

    /// How the switcher itself plays three or more channels of it.
    pub fn downmix(&self) -> &Arc<Downmix> {
        &self.downmix
    }

    /// How it is doing.
    pub fn status(&self) -> StreamStatus {
        self.status.lock_ok().clone()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use idn_common::testing::wait_for;

    /// A stand-in for idn-codec: prints two status lines, then ends with a reason.
    #[test]
    fn status_lines_and_restart() {
        let dir = idn_common::testing::TempDir::new("idn-sw-streams");
        let exe = dir.join("fake-codec");
        let count = dir.join("starts");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho x >> {c}\n\
                 echo 'status {{\"state\":\"receiving\",\"video\":\"h264 1280x720\",\"pictures\":25,\"reconnects\":1,\"receivers\":1,\"source_channels\":6,\"sent_channels\":2,\"layout\":[\"FL\",\"FR\"]}}' >&2\n\
                 sleep 1\necho 'idn-codec: the stream ended' >&2\n",
                c = count.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = StreamIn::start(
            &exe,
            "srt://:9000?mode=listener",
            "Stream 1",
            CHANNELS,
            false,
        )
        .unwrap();
        assert!(s.address().starts_with("127.0.0.1:"));
        let within = Duration::from_secs(10);
        wait_for("the first status line", within, || {
            s.status().state == "receiving"
        });
        let st = s.status();
        assert_eq!(st.video.as_deref(), Some("h264 1280x720"));
        assert_eq!((st.pictures, st.reconnects, st.receivers), (25, 1, 1));
        assert_eq!((st.source_channels, st.sent_channels), (Some(6), Some(2)));
        assert_eq!(st.layout, Some(vec!["FL".to_owned(), "FR".to_owned()]));
        wait_for("its end, with the reason", within, || {
            s.status().state == "stopped: the stream ended"
        });
        // Started again after the first wait (it was receiving).
        wait_for("a second start", within, || {
            std::fs::read_to_string(&count).unwrap().lines().count() >= 2
        });
        drop(s);
    }

    /// The stream's address reaches its program in the environment, never on its command
    /// line (which everyone on the machine can read); the channels asked for are there.
    #[test]
    fn the_address_is_not_on_the_command_line() {
        let dir = idn_common::testing::TempDir::new("idn-sw-stream-env");
        let exe = dir.join("fake-codec");
        let (args, env) = (dir.join("args"), dir.join("env"));
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\necho \"$IDN_CODEC_INGEST_URL\" > {e}\necho \"$@\" > {a}.new\n\
                 mv {a}.new {a}\nsleep 5\n",
                e = env.display(),
                a = args.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let url = "rtsp://user:secret@10.0.0.9/live";
        let s = StreamIn::start(&exe, url, "Stream 1", 6, true).unwrap();
        assert_eq!(s.channels(), 6);
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(5),
            || args.exists()
        ));
        let args = std::fs::read_to_string(&args).unwrap();
        assert!(
            args.starts_with("ingest --name Stream 1 --port "),
            "{args:?}"
        );
        assert!(args.contains(" --channels 6 "), "{args:?}");
        assert!(args.trim_end().ends_with(" --no-node"), "{args:?}");
        assert!(
            !args.contains("secret") && !args.contains("10.0.0.9"),
            "{args:?}"
        );
        assert_eq!(std::fs::read_to_string(&env).unwrap().trim(), url);
    }
}
