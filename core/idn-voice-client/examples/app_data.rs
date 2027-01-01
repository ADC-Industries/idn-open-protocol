//! App data by hand: connects as `handset` does (the same configuration file), sends
//! requests to the site's program as they are typed, checks the answers and the pushes, and
//! prints every event of the link. For lab checks of app data over a link that comes and
//! goes, and as an example of the API for an app's developers.
//!
//! ```sh
//! cargo run -p idn-voice-client --example app_data -- handset.json
//! ```
//!
//! Std only beside the library. One line for each thing that happens, beginning with the
//! time since the start, ms.

use idn_voice_client::{Client, Config, DataAnswer, Event, Refusal, Transport};
use std::collections::HashMap;
use std::io::{self, BufRead as _, Write as _};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USAGE: &str = "\
App data over IDN Voice's link, by hand (idn-voice-client's example).

usage: app_data CONFIG.json [options]

  CONFIG.json        the client's configuration (credential, urls, link,
                     link_cert_sha256, cert_sha256, transport, settings), as handset's: see
                     the crate's README
  --topic TOPIC      the requests' topic (default lab/echo)
  --timeout SECONDS  how long a request waits for its answer (default 10)
  --for SECONDS      sign off and end after this long (default: run until `quit`; it goes
                     on when its input ends)
  --help             this text

Commands, one a line on standard input:

  send ID SIZE   a request with this id and a payload of SIZE bytes
  again ID       the same request once more: the same id, the same payload
  burst N SIZE   N requests at once (1 to 1000), each with an id of its own
  awake          tell the library the app runs again (the screen was off)
  network        tell the library the device's network changed
  state          the link and the requests waiting now
  quit           sign off and end

A payload is `ID|SIZE|` and then the alphabet over and over (a b c … z a …), SIZE bytes in
all: whoever gets one can check it, and a program that pushes such a text has it checked
here. An ID is 1 to 64 bytes without a blank or `|`.

An answer that is the payload sent is payload=as_sent; `echo ` and the payload sent is
payload=echo_as_sent (its size 5 more); any other is payload=other and what the check of its
text says. A push is pattern=ok, or pattern=echo_ok with `echo ` before it.

SIZE at most: the site's data_max_bytes, 16384 unless the site says otherwise (1024 to
32768; the `hello` line has it). One byte more is refused with the code too_large. (On QUIC
the whole message, coded as JSON, is 65535 bytes at most too: these payloads never reach
that.) The answer has the same limit: with a program that puts `echo ` before it, 16379 is the
most that comes back, and more fails with too_large too. At most 32
requests wait to be written: a larger burst may be refused too_many.

The library sends a request once. One that waited when the link went ends with the code
machine_offline, and the program may have had it: `again ID` is what an app does then.";

/// The largest SIZE taken: far more than any site allows (to see it refused).
const MOST: usize = 1024 * 1024;
/// The longest --timeout or --for.
const MAX_SECONDS: f64 = 365.0 * 24.0 * 3600.0;

struct Args {
    config: String,
    topic: String,
    timeout: Duration,
    run_for: Option<Duration>,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut a = Args {
        config: String::new(),
        topic: "lab/echo".into(),
        timeout: Duration::from_secs(10),
        run_for: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--topic" => a.topic = value("--topic")?,
            "--timeout" => a.timeout = seconds("--timeout", &value("--timeout")?)?,
            "--for" => a.run_for = Some(seconds("--for", &value("--for")?)?),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s if a.config.is_empty() => a.config = s.to_owned(),
            s => return Err(format!("one configuration file, not also {s:?}")),
        }
    }
    if a.config.is_empty() {
        return Err("give the configuration file".into());
    }
    Ok(Some(a))
}

fn seconds(name: &str, v: &str) -> Result<Duration, String> {
    v.parse::<f64>()
        .ok()
        .filter(|s| s.is_finite() && *s >= 0.0 && *s <= MAX_SECONDS)
        .map(Duration::from_secs_f64)
        .ok_or_else(|| format!("{name}: seconds (at most a year), not {v:?}"))
}

/// Prints the lines, each with the time since the start.
#[derive(Clone, Copy)]
struct Log(Instant);

impl Log {
    fn line(self, msg: impl std::fmt::Display) {
        let mut out = io::stdout().lock();
        // (The time taken under the lock: the lines are in its order. Nobody reading any
        // more is no reason to stop.)
        let ms = self.0.elapsed().as_millis();
        let _ = writeln!(out, "{ms} {msg}");
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A payload of `size` bytes that says whose it is and can be checked; `None` for a size its
/// beginning alone is longer than.
fn pattern(id: &str, size: usize) -> Option<String> {
    let mut s = format!("{id}|{size}|");
    let fill = size.checked_sub(s.len())?;
    s.extend((b'a'..=b'z').cycle().take(fill).map(char::from));
    Some(s)
}

/// The id a payload made by [`pattern`] says it has, and whether it is whole.
fn check(payload: &str) -> Option<(&str, bool)> {
    let mut parts = payload.splitn(3, '|');
    let (id, size) = (parts.next()?, parts.next()?.parse::<usize>().ok()?);
    parts.next()?;
    let whole = size == payload.len() && pattern(id, size).as_deref() == Some(payload);
    Some((id, whole))
}

/// What a program that only sends back what it got may put before it.
const ECHO: &str = "echo ";

/// What a payload is, for a line; one after [`ECHO`] is checked without it.
fn checked(payload: &str) -> String {
    let (echo, text) = match payload.strip_prefix(ECHO) {
        Some(rest) => ("echo_", rest),
        None => ("", payload),
    };
    match check(text) {
        Some((id, true)) => format!("pattern={echo}ok id={id}"),
        Some((id, false)) => format!("pattern={echo}WRONG id={id}"),
        None => "pattern=none".into(),
    }
}

/// The link as the events tell it.
#[derive(Default)]
struct Link {
    now: Option<Transport>,
    /// The transport before, and since when there is none.
    before: Option<Transport>,
    lost_at: Option<Instant>,
}

/// One event, on one line.
fn on_event(log: Log, link: &Mutex<Link>, closed: &AtomicBool, e: Event) {
    let line = match e {
        Event::Connected(t) => {
            let mut l = lock(link);
            // (No loss told before it: the session moved from one to the other.)
            let what = match (l.now, l.before) {
                (Some(_), _) => "moved",
                (None, Some(_)) => "back",
                (None, None) => "up",
            };
            let from = l.now.or(l.before).map_or("none", Transport::name);
            let away = l
                .lost_at
                .take()
                .map_or(0, |since| since.elapsed().as_millis());
            l.now = Some(t);
            format!(
                "link {what} transport={} before={from} away_ms={away}",
                t.name()
            )
        }
        Event::Reconnecting { attempt, why } => {
            let mut l = lock(link);
            match l.now.take() {
                Some(t) => {
                    l.before = Some(t);
                    l.lost_at = Some(Instant::now());
                    format!("link lost transport={} try={attempt}: {why}", t.name())
                }
                None => format!("link try_failed try={attempt}: {why}"),
            }
        }
        Event::Hello { resumed, hello } => format!(
            "hello resumed={resumed} sid={} data={} data_max_bytes={} data_piece_bytes={} \
             ping_s={} link_connect_ms={} idle_timeout_s={}",
            hello["sid"],
            hello["features"]["data"].as_bool() != Some(false),
            hello["link"]["data_max_bytes"],
            hello["link"]["data_piece_bytes"],
            hello["link"]["ping_s"],
            hello["link"]["link_connect_ms"],
            hello["link"]["idle_timeout_s"],
        ),
        Event::Data { topic, payload } => {
            let p = payload.as_str();
            format!("push topic={topic} size={} {}", p.len(), checked(p))
        }
        Event::Error {
            what, error, code, ..
        } => format!(
            "error what={} code={}: {error}",
            what.as_deref().unwrap_or("connection"),
            code.as_deref().unwrap_or("-")
        ),
        Event::Closed { why } => {
            closed.store(true, Ordering::SeqCst);
            format!("link closed for good: {why}")
        }
        // (Channels, talks, messages: not what this looks at, but that they came is.)
        other => {
            let v = other.to_json();
            let t = v["message"]["t"].as_str().or(v["event"].as_str());
            format!("event {}", t.unwrap_or("other"))
        }
    };
    log.line(line.replace('\n', " "));
}

/// A burst's requests, counted as they end.
struct Burst {
    began: Instant,
    of: usize,
    /// (Answered, ended without an answer.)
    ended: Mutex<(usize, usize)>,
}

impl Burst {
    fn end(&self, log: Log, answered: bool) {
        let mut e = lock(&self.ended);
        if answered {
            e.0 += 1;
        } else {
            e.1 += 1;
        }
        if e.0 + e.1 == self.of {
            log.line(format!(
                "burst done of={} answered={} failed={} ms={}",
                self.of,
                e.0,
                e.1,
                self.began.elapsed().as_millis()
            ));
        }
    }
}

/// What sends the requests.
struct Asker {
    client: Client,
    log: Log,
    topic: String,
    timeout: Duration,
    /// Each id sent: its payload's size, and how often.
    sent: HashMap<String, (usize, u32)>,
    waiting: Arc<AtomicUsize>,
    /// The next burst's number, and what makes this run's ids differ from another run's (a
    /// program may remember an id it has seen).
    burst: u32,
    run: u64,
}

impl Asker {
    fn send(&mut self, id: &str, size: usize, burst: Option<Arc<Burst>>) -> Result<(), String> {
        if id.is_empty() || id.len() > 64 || id.contains('|') {
            return Err("an ID is 1 to 64 bytes without `|`".into());
        }
        if size > MOST {
            return Err(format!("SIZE: at most {MOST} here"));
        }
        let payload = pattern(id, size)
            .ok_or_else(|| format!("SIZE: `{id}|{size}|` alone is longer than that"))?;
        let entry = self.sent.entry(id.to_owned()).or_insert((size, 0));
        entry.0 = size;
        entry.1 += 1;
        let tries = entry.1;
        let over = self.client.transport().map_or("none", Transport::name);
        let log = self.log;
        log.line(format!(
            "sent id={id} size={size} time={tries} transport={over}"
        ));
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let (waiting, key, went) = (self.waiting.clone(), id.to_owned(), payload.clone());
        let began = Instant::now();
        let done = move |r: Result<DataAnswer, Refusal>| {
            let ms = began.elapsed().as_secs_f64() * 1_000.0;
            waiting.fetch_sub(1, Ordering::SeqCst);
            let answered = r.is_ok();
            log.line(match r {
                Ok(a) => {
                    let what = match a.payload.as_ref().map(|p| p.as_str()) {
                        None => "size=0 payload=none".to_owned(),
                        Some(p) if p == went => format!("size={} payload=as_sent", p.len()),
                        Some(p) if p.strip_prefix(ECHO) == Some(went.as_str()) => {
                            format!("size={} payload=echo_as_sent", p.len())
                        }
                        Some(p) => format!("size={} payload=other {}", p.len(), checked(p)),
                    };
                    format!("answer id={key} rtt_ms={ms:.1} status={} {what}", a.status)
                }
                Err(e) => format!(
                    "failed id={key} after_ms={ms:.1} code={}: {}",
                    e.code.as_str(),
                    e.text
                ),
            });
            if let Some(b) = burst {
                b.end(log, answered);
            }
        };
        self.client
            .request_data(&self.topic, &payload, Some(id), self.timeout, done);
        Ok(())
    }

    fn state(&self) {
        let c = &self.client;
        self.log.line(format!(
            "state transport={} data_on={} waiting={} ids_sent={} can_resume={}",
            c.transport().map_or("none", Transport::name),
            c.data_on(),
            self.waiting.load(Ordering::SeqCst),
            self.sent.len(),
            c.resume_state().is_some()
        ));
    }

    /// One line typed. False: `quit`.
    fn command(&mut self, line: &str) -> Result<bool, String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        let size = |s: &str| {
            s.parse::<usize>()
                .map_err(|_| format!("a number of bytes, not {s:?}"))
        };
        match words[..] {
            [] => {}
            ["send", id, bytes] => self.send(id, size(bytes)?, None)?,
            ["again", id] => {
                let Some(&(bytes, _)) = self.sent.get(id) else {
                    return Err(format!("nothing was sent with the id {id}"));
                };
                self.send(id, bytes, None)?;
            }
            ["burst", n, bytes] => {
                let n = n
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=1_000).contains(n))
                    .ok_or("N: 1 to 1000")?;
                let bytes = size(bytes)?;
                self.burst += 1;
                let name = format!("b{:x}-{}", self.run, self.burst);
                // (Checked with the longest id first: all of them go, or none.)
                if pattern(&format!("{name}-{n}"), bytes).is_none() {
                    return Err("SIZE: at least 40 is always enough".into());
                }
                let burst = Arc::new(Burst {
                    began: Instant::now(),
                    of: n,
                    ended: Mutex::new((0, 0)),
                });
                for i in 1..=n {
                    self.send(&format!("{name}-{i}"), bytes, Some(burst.clone()))?;
                }
            }
            ["awake"] => {
                self.log.line("told the library: awake");
                self.client.awake();
            }
            ["network"] => {
                self.log.line("told the library: the network changed");
                self.client.network_changed();
            }
            ["state"] => self.state(),
            ["quit"] => return Ok(false),
            _ => {
                return Err(
                    "send ID SIZE, again ID, burst N SIZE, awake, network, state or quit".into(),
                );
            }
        }
        Ok(true)
    }
}

fn main() {
    let code = match parse_args() {
        Ok(Some(a)) => match run(a) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("app_data: {e}");
                1
            }
        },
        Ok(None) => {
            println!("{USAGE}");
            0
        }
        Err(e) => {
            eprintln!("app_data: {e}\n\n{USAGE}");
            2
        }
    };
    idn_common::log::exit(code)
}

fn run(args: Args) -> Result<(), String> {
    let text =
        std::fs::read_to_string(&args.config).map_err(|e| format!("{}: {e}", args.config))?;
    let mut config = Config::from_json(&text)?;
    // Nothing is listened to here.
    config.listen = false;
    let start = Instant::now();
    let log = Log(start);
    log.line(format!(
        "connecting: {} link address(es), {} WebSocket address(es), transport {:?}, awake_ms {}",
        config.link.len(),
        config.urls.len(),
        config.transport,
        config.awake_ms
    ));
    let link = Mutex::new(Link::default());
    let closed = Arc::new(AtomicBool::new(false));
    let gone = closed.clone();
    // The callback runs on the library's threads: it only notes and prints.
    let client = Client::connect(config, move |e| on_event(log, &link, &gone, e))
        .map_err(|e| e.to_string())?;
    let run = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut asker = Asker {
        client,
        log,
        topic: args.topic,
        timeout: args.timeout,
        sent: HashMap::new(),
        waiting: Arc::default(),
        burst: 0,
        run,
    };

    // The commands. (A thread of its own: reading stdin blocks.)
    let (typed, lines) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { return };
            if typed.send(line).is_err() {
                return;
            }
        }
    });
    let tick = Duration::from_millis(100);
    let end = args.run_for.map(|d| start + d);
    while !closed.load(Ordering::SeqCst) && end.is_none_or(|e| Instant::now() < e) {
        match lines.recv_timeout(tick) {
            Ok(line) => match asker.command(&line) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => log.line(format!("not done: {e}")),
            },
            Err(RecvTimeoutError::Timeout) => {}
            // (No more input: on until --for, or until it is killed.)
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(tick),
        }
    }
    asker.state();
    log.line("signing off");
    asker.client.close();
    log.line("done");
    if closed.load(Ordering::SeqCst) {
        return Err("the session ended for good (above)".into());
    }
    Ok(())
}
