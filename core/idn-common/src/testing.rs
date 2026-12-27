//! Helpers for the workspace's tests.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A port free now for both TCP and UDP, for a test to bind ([`crate::net::kept_port`]):
/// a port asked of the system (`bind(…:0)`) and let go could be handed to any other socket
/// before the test bound it again, which tests run side by side did now and then. Ports
/// the tests fix themselves are below 20000.
pub fn test_port() -> u16 {
    crate::net::kept_port()
}

/// Polls `what` every 20 ms until it holds or `within` has passed: whether it held. For a
/// test waiting on another thread or process (a fixed sleep is too short on a loaded
/// machine and too long on an idle one).
pub fn wait_until(within: Duration, mut what: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + within;
    loop {
        if what() {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// [`wait_until`] that fails the test when `f` hasn't held within `within`, the panic
/// naming `what` (the thing waited for: "the receiver's first picture").
#[track_caller]
pub fn wait_for(what: &str, within: Duration, f: impl FnMut() -> bool) {
    if !wait_until(within, f) {
        panic!("waited {within:?} for {what}");
    }
}

/// Writes `body` as the file `rel` (`/` between folders) in `dir`, its folders made; with
/// `modified` (Unix seconds) as its time, when given.
#[track_caller]
pub fn put_file(dir: &Path, rel: &str, body: impl AsRef<[u8]>, modified: Option<u64>) {
    let p = rel.split('/').fold(dir.to_owned(), |p, part| p.join(part));
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, body).unwrap();
    if let Some(s) = modified {
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(s))
            .unwrap();
    }
}

/// What a test may need that not every machine has: the names [`skip`] and
/// `IDN_TEST_REQUIRE` take, and what each stands for.
pub const NEEDS: &[(&str, &str)] = &[
    ("avx2", "a processor with AVX2"),
    (
        "ffmpeg",
        "the ffmpeg programs or a media worker, and FFmpeg's encoders the test uses",
    ),
    ("gpu", "a GPU (not a software one)"),
    ("gpu-encoder", "a hardware video encoder"),
    (
        "gpu-feature",
        "something not every GPU can do (sharing or importing memory)",
    ),
    (
        "host",
        "a state of the machine (how long it is up, its limits, its settings)",
    ),
    ("midi", "a MIDI system with virtual ports"),
    (
        "network",
        "a network that carries multicast, a second one, IPv6",
    ),
    ("odbc", "the SQLite ODBC driver (IDN_SQLITE_ODBC)"),
    ("postgres", "a database to test in (IDN_TEST_POSTGRES)"),
    (
        "postgres-tls",
        "a database with TLS on (IDN_TEST_POSTGRES_TLS)",
    ),
    ("programs", "built programs or plugins a variable names"),
    ("s3", "an object store to test in (IDN_TEST_S3)"),
];

/// Says that the running test, or a part of it, can't be done here for want of `need` (one
/// of [`NEEDS`]), and `why`; the caller then returns. One line on stderr,
/// `SKIPPED(need): the test's name (why)`, which scripts/dev/test-all.sh counts, so a pass
/// isn't mistaken for a test that ran. With `IDN_TEST_REQUIRE` naming the need (comma
/// separated, or `all`) it fails the test instead.
#[track_caller]
pub fn skip(need: &str, why: impl std::fmt::Display) {
    assert!(is_need(need), "{need:?} is not in testing::NEEDS");
    let name = test_name();
    let wanted = crate::switches::value("IDN_TEST_REQUIRE").unwrap_or_default();
    if required(&wanted, need) {
        panic!("{name} needs {need}, which IDN_TEST_REQUIRE asks for: {why}");
    }
    let why = why.to_string().replace('\n', " ");
    eprintln!("SKIPPED({need}): {name} ({why})");
}

/// The value of the variable `switch`, which names what a test needs (a database's URL);
/// unset, [`skip`] has been told and the caller returns.
#[track_caller]
pub fn need_value(need: &str, switch: &str) -> Option<String> {
    let v = crate::switches::value(switch);
    if v.is_none() {
        skip(need, format_args!("{switch} is not set"));
    }
    v
}

fn is_need(name: &str) -> bool {
    NEEDS.iter().any(|n| n.0 == name)
}

/// Whether `wanted` (`IDN_TEST_REQUIRE`) asks for `need`. A name no test knows fails: a
/// misspelt one would ask for nothing.
fn required(wanted: &str, need: &str) -> bool {
    let mut asked = false;
    for w in wanted.split(',').map(str::trim).filter(|w| !w.is_empty()) {
        assert!(
            w == "all" || is_need(w),
            "IDN_TEST_REQUIRE: {w:?} is not one of testing::NEEDS"
        );
        asked |= w == "all" || w == need;
    }
    asked
}

/// The running test's name: its thread's, or the calling line's place where the test runs
/// on a thread without one.
#[track_caller]
fn test_name() -> String {
    match std::thread::current().name() {
        Some(n) if n != "main" => n.to_owned(),
        _ => std::panic::Location::caller().to_string(),
    }
}

/// A folder of a test's own, empty at the start and removed with all in it when dropped.
/// Unique per call (the process, a counter and `name`), so tests run side by side, or a
/// test run again after one that crashed, never share one; under the system's temporary
/// folder. (Each test file had its own `tmp()`, most leaving their folders behind.)
#[derive(Debug)]
pub struct TempDir(PathBuf);

impl TempDir {
    /// A new folder whose name holds `name` (for finding it when a test is looked at).
    pub fn new(name: &str) -> TempDir {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let d = std::env::temp_dir().join(format!("idn-test-{}-{n}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("a test folder");
        TempDir(d)
    }

    /// The folder.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// A path in it.
    pub fn join(&self, p: impl AsRef<Path>) -> PathBuf {
        self.0.join(p)
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// WAV files a reader of them meets, by name: as this software writes them, still being
/// written or cut short, as other programs write them, and broken ones. Each reader's test
/// says what it makes of every one of them.
pub fn odd_wavs() -> Vec<(&'static str, Vec<u8>)> {
    use crate::pcm::Pcm;
    use crate::wav::header;
    type Chunks<'a> = &'a [(&'a [u8; 4], Vec<u8>)];
    let wav = |chunks: Chunks| {
        let mut b = b"RIFF\0\0\0\0WAVE".to_vec();
        for (id, body) in chunks {
            b.extend_from_slice(*id);
            b.extend_from_slice(&(body.len() as u32).to_le_bytes());
            b.extend_from_slice(body);
            if body.len() % 2 == 1 {
                b.push(0);
            }
        }
        let riff = (b.len() - 8) as u32;
        b[4..8].copy_from_slice(&riff.to_le_bytes());
        b
    };
    let fmt = |tag: u16, channels: u16, rate: u32, bits: u16| {
        let align = channels * bits / 8;
        let mut b = Vec::new();
        b.extend_from_slice(&tag.to_le_bytes());
        b.extend_from_slice(&channels.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        b.extend_from_slice(&align.to_le_bytes());
        b.extend_from_slice(&bits.to_le_bytes());
        b
    };
    // A float file whose header says `said` bytes of sound, with `held` there.
    let float = |said: u32, held: usize| {
        let mut b = header(Pcm::F32, 1, 48_000, u64::from(said));
        let n = b.len();
        b[n - 4..].copy_from_slice(&said.to_le_bytes());
        b.resize(n + held, 0);
        b
    };
    let pcm16 = || fmt(1, 1, 48_000, 16);
    let sized = |mut b: Vec<u8>, n: usize| {
        b.resize(n, 0);
        b
    };
    let mut extensible = sized(fmt(0xFFFE, 1, 48_000, 24), 40);
    extensible[24] = 1;
    let mut rf64 = float(16, 16);
    rf64[..4].copy_from_slice(b"RF64");
    let mut marked = float(16, 16);
    marked.extend_from_slice(b"cue \x04\0\0\0\0\0\0\0");
    let mut many: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"JUNK", Vec::new()); 64];
    many.extend([(b"fmt ", pcm16()), (b"data", vec![0; 4])]);
    vec![
        ("as written", float(16, 16)),
        ("not brought up to date", float(0, 16)),
        ("no size known", float(u32::MAX, 16)),
        ("cut short", float(16, 8)),
        ("header behind its sound", float(8, 16)),
        ("markers after its sound", marked),
        (
            "chunks before its sound",
            wav(&[
                (b"JUNK", vec![0; 3]),
                (b"fmt ", fmt(1, 2, 44_100, 16)),
                (b"LIST", b"INFO".to_vec()),
                (b"data", vec![0; 8]),
            ]),
        ),
        (
            "an extensible format",
            wav(&[(b"fmt ", extensible), (b"data", vec![0; 6])]),
        ),
        ("sixty-four chunks first", wav(&many)),
        (
            "its sound past 64 KB",
            wav(&[
                (b"JUNK", vec![0; 70_000]),
                (b"fmt ", pcm16()),
                (b"data", vec![0; 4]),
            ]),
        ),
        (
            "a long format",
            wav(&[(b"fmt ", sized(pcm16(), 2000)), (b"data", vec![0; 4])]),
        ),
        (
            "8-bit samples",
            wav(&[(b"fmt ", fmt(1, 1, 48_000, 8)), (b"data", vec![0; 4])]),
        ),
        (
            "no channels",
            wav(&[(b"fmt ", fmt(1, 0, 48_000, 16)), (b"data", vec![0; 4])]),
        ),
        (
            "no rate",
            wav(&[(b"fmt ", fmt(1, 1, 0, 16)), (b"data", vec![0; 4])]),
        ),
        (
            "a short format",
            wav(&[(b"fmt ", sized(pcm16(), 14)), (b"data", vec![0; 4])]),
        ),
        (
            "sound before its format",
            wav(&[(b"data", vec![0; 4]), (b"fmt ", pcm16())]),
        ),
        ("no sound", wav(&[(b"fmt ", pcm16())])),
        ("cut in its format", float(16, 0)[..30].to_vec()),
        ("cut in its head", b"RIFF".to_vec()),
        ("an RF64", rf64),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_below_the_ephemeral_range_and_differ() {
        let a: Vec<u16> = (0..50).map(|_| test_port()).collect();
        assert!(a.iter().all(|p| (20_000..32_000).contains(p)));
        let mut b = a.clone();
        b.sort_unstable();
        b.dedup();
        assert!(b.len() > 40, "{a:?}");
    }

    #[test]
    fn needs_are_asked_for_by_name_or_all() {
        assert!(!required("", "gpu"));
        assert!(required("postgres, gpu", "gpu"));
        assert!(!required("postgres,s3", "gpu"));
        assert!(!required("gpu", "gpu-encoder"), "whole names");
        assert!(required("all", "midi"));
        let typo = std::panic::catch_unwind(|| required("postgress", "postgres"));
        assert!(typo.is_err(), "a misspelt need fails");
        for w in NEEDS.windows(2) {
            assert!(w[0].0 < w[1].0, "{} before {}", w[0].0, w[1].0);
        }
    }

    #[test]
    fn a_skipped_test_is_named() {
        let n = test_name();
        assert!(n.contains("testing"), "{n}");
    }

    #[test]
    fn temp_dirs_are_unique_and_removed() {
        let a = TempDir::new("x/y");
        let b = TempDir::new("x/y");
        assert_ne!(a.path(), b.path());
        assert!(a.is_dir() && b.is_dir());
        assert!(a.path().starts_with(std::env::temp_dir()));
        std::fs::create_dir_all(a.join("in/deep")).unwrap();
        std::fs::write(a.join("in/deep/f"), b"x").unwrap();
        let kept = a.path().to_owned();
        drop(a);
        assert!(!kept.exists());
    }

    #[test]
    fn waits_count_and_fail_by_name() {
        let mut n = 0;
        assert!(wait_until(Duration::from_secs(5), || {
            n += 1;
            n == 3
        }));
        assert_eq!(n, 3);
        assert!(!wait_until(Duration::from_millis(30), || false));
        wait_for("at once", Duration::from_millis(1), || true);
        let p =
            std::panic::catch_unwind(|| wait_for("the never", Duration::from_millis(30), || false));
        let msg = p.unwrap_err();
        let msg = msg.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("the never"), "{msg}");
    }
}
