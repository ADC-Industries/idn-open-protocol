//! `idn-codec clip-player`: a file, or a playlist, played for the program that started it
//! (the switcher's file inputs): a file that ends the process it is decoded in ends this one,
//! not that program. It is told what to do on its standard input and says how it is doing on
//! its standard output (`idn_ffmpeg::player::{Command, Report}`); it stops when its input
//! closes. Its pictures and sound are a source at the port it was given, taken like any
//! other's: on the same machine through shared memory.

use super::*;
use idn_common::backoff::Backoff;
use idn_ffmpeg::player::{
    Command, FilePlay, IdleDecode, ListConfig, ListItem, ListPlayer, ListReport, Look, MediaFile,
    Playing, Report, Watch, hide_paths,
};
use std::io::{BufRead as _, Write as _};
use std::sync::mpsc::RecvTimeoutError;

/// How often it looks for a change to say, unless told otherwise.
const REPORT_EVERY: Duration = Duration::from_millis(50);

/// How often it says that it is alive, unless told otherwise.
const ALIVE_EVERY: Duration = Duration::from_secs(1);

/// How long a Node that doesn't answer is waited for before it plays without it, unless told
/// otherwise.
const NODE_WAIT: Duration = Duration::from_secs(2);

/// The waits before a looped file that can't be opened is tried again.
const AWAY_WAITS: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(10));

pub(super) fn clip_player(mut args: idn_open_protocol::cli::Args) {
    let (mut name, mut port, mut site, mut every) =
        ("Clip player".to_owned(), 0u16, false, REPORT_EVERY);
    let (mut alive, mut software) = (ALIVE_EVERY, false);
    let (mut node_wait, mut needs_node) = (NODE_WAIT, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--name" => name = args.value("--name"),
            "--port" => port = args.value("--port"),
            // Encrypted as the machine's IDN Node says; without it, or while the Node is away,
            // unencrypted and on this machine's own address only.
            "--site" => site = true,
            // How long the Node is waited for once it hasn't answered.
            "--node-wait-ms" => {
                node_wait = Duration::from_millis(args.value("--node-wait-ms"));
            }
            // The Node is waited for as long as it takes: never unencrypted for its sake.
            "--needs-node" => needs_node = true,
            // Everything decoded in software: no graphics device is opened.
            "--software" => software = true,
            "--report-ms" => {
                every = Duration::from_millis(args.value::<u64>("--report-ms").max(1));
            }
            "--alive-ms" => {
                alive = Duration::from_millis(args.value::<u64>("--alive-ms").max(1));
            }
            _ => args.help(),
        }
    }
    std::thread::spawn(move || says_alive(alive));
    let (tx, commands) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match Command::from_line(&line) {
                Some(c) => {
                    let _ = tx.send(c);
                }
                // (Not repeated: it may hold an address.)
                None => idn_common::err_line!("a line that is no command"),
            }
        }
        // Whoever started it is gone, or done with it: also while a file is being opened.
        idn_common::log::exit(0);
    });
    let node = site
        .then(|| {
            // (Why is said here alone: it can name an address.)
            let away = std::cell::Cell::new(None);
            let said = |why: &str| {
                away.set(Some(Instant::now()));
                idn_common::err_line!("waiting for the IDN Node ({why})");
                say(&Report::NodeAway.line());
            };
            // (One that answers slowly takes seconds before it is said to be away.)
            say(&Report::AsksNode.line());
            let waited = || {
                let since: Option<Instant> = away.get();
                !needs_node && since.is_some_and(|s| s.elapsed() >= node_wait)
            };
            idn_open_protocol::cli::node_to_send_with("idn-codec", said, waited)
        })
        .flatten();
    if site && node.is_none() {
        // (What played went on without the Node, so does one started again meanwhile. Nothing
        // leaves this machine.)
        idn_common::err_line!("the IDN Node doesn't answer: unencrypted, on this machine only");
        say(&Report::Unencrypted.line());
    }
    // (From here on it has to get on: what was waited for above is the Node.)
    let on = Playing::begins();
    let publisher = publisher_with(node.as_ref()).unwrap_or_else(|e| {
        idn_common::err_line!("publisher: {e}");
        idn_common::log::exit(1)
    });
    // (Opening the graphics device has a limit of its own with whoever started it, told by
    // this word: one that starts slowly doesn't hang.)
    let ff = on.limited(|| Ffmpeg::probe_decoders(software, || say(&Report::OpensDevice.line())));
    // (Looked for on: with it, whoever connects from then on is encrypted.)
    let mut later = (site && node.is_none())
        .then(|| idn_open_protocol::cli::node_later("idn-codec"))
        .flatten();
    let mut player = Player {
        publisher,
        node,
        out: OutputConfig {
            port,
            ..OutputConfig::new(&name)
        },
        // (It encodes nothing: only what decodes is looked for.)
        ff: Arc::new(ff),
        plays: Plays::Nothing,
        paths: Vec::new(),
    };
    say(&Report::Hello.line());
    let mut said = String::new();
    loop {
        on.step();
        if let Some(n) = later.as_ref().and_then(|l| l.try_recv().ok()) {
            later = None;
            player.has_node(n);
        }
        match commands.recv_timeout(every) {
            Ok(c) => player.does(c),
            Err(RecvTimeoutError::Timeout) => player.tries_again(),
            // (The input closed: the process is ending.)
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(every),
        }
        if let Some(r) = player.status() {
            let line = player.line(r);
            if line != said {
                say(&line);
                said = line;
            }
        }
    }
}

/// Its source's announcer: with the encryption of `node`, or without one unencrypted and on
/// this machine's own address only.
fn publisher_with(node: Option<&idn_open_protocol::node::Node>) -> std::io::Result<Publisher> {
    Publisher::new(PublisherConfig {
        unlisted: true,
        local_only: node.is_none(),
        secure: node.map(|n| n.secure_config()),
        groups: vec!["idn-switcher-media".into()],
        monitoring: false,
        ..Default::default()
    })
}

/// Says every so often that it is alive, on a thread of its own from the start: neither the
/// Node nor a file's server that is waited for makes it look dead. Not while something in it
/// hangs, which is how whoever started it finds out; and where what plays ended by a fault, it
/// ends the program.
fn says_alive(every: Duration) {
    let (mut watch, mut last) = (Watch::default(), Instant::now());
    loop {
        let since = last.elapsed();
        last = Instant::now();
        match watch.look(since) {
            Look::Moves => say(&Report::Alive.line()),
            Look::Reads => say(&Report::Waits.line()),
            Look::Stands => {}
            Look::Died => {
                idn_common::err_line!("a thread that plays ended by a fault in the program");
                idn_common::log::exit(1);
            }
        }
        std::thread::sleep(every);
    }
}

/// A line to the program that started it.
fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

/// What it plays.
enum Plays {
    Nothing,
    /// A file opened, not playing yet.
    Opened(Box<MediaFile>),
    /// A looped file that couldn't be opened: when it is tried again.
    Away {
        path: String,
        play: FilePlay,
        at: Instant,
        waits: Backoff,
    },
    File(FilePlayer),
    List(ListPlayer),
}

struct Player {
    publisher: Publisher,
    /// The machine's IDN Node, held for as long as it plays: its encryption goes through it.
    node: Option<idn_open_protocol::node::Node>,
    out: OutputConfig,
    ff: Arc<Ffmpeg>,
    plays: Plays,
    /// The paths it was given, by the numbers they are said by (a file alone: 0).
    paths: Vec<(u64, String)>,
}

/// How a file plays here: its pictures always decoded, never sent as the file has them (the
/// program taking them would decode them itself, which is what this process is for).
fn config(play: &FilePlay) -> PlayerConfig {
    PlayerConfig {
        looped: play.looped,
        paused: play.paused,
        start_at: play.at,
        ten_bit: play.ten_bit,
        picture_rate: play.picture_rate,
        decoder: play.software.then_some(idn_ffmpeg::DecoderChoice::Software),
        pass_through: false,
        compressed: false,
        idle: IdleDecode::Stop,
        ..Default::default()
    }
}

impl Player {
    /// `r` as it is said: without a path or an address in it.
    fn line(&self, r: Report) -> String {
        r.errors(|e| hide_paths(e, &self.paths)).line()
    }

    fn say(&self, r: Report) {
        say(&self.line(r));
    }

    /// It can't send, which is no fault of the file's.
    fn cant_send(&self, e: std::io::Error) -> ! {
        self.say(Report::CantSend {
            error: e.to_string(),
        });
        idn_common::log::exit(1);
    }

    /// The machine's Node answers, after it began without: what it plays goes on, sent with the
    /// site's encryption to whoever connects from now on, as is all it plays later.
    fn has_node(&mut self, node: idn_open_protocol::node::Node) {
        let taken = publisher_with(Some(&node)).and_then(|p| {
            match &self.plays {
                Plays::File(f) => f.output().take_site(&p)?,
                Plays::List(l) => l.output().take_site(&p)?,
                Plays::Nothing | Plays::Opened(_) | Plays::Away { .. } => {}
            }
            Ok(p)
        });
        match taken {
            Ok(p) => {
                (self.publisher, self.node) = (p, Some(node));
                idn_common::err_line!("the IDN Node answers: encrypted from now on");
                say(&Report::Encrypted.line());
            }
            Err(e) => {
                idn_common::err_line!("the IDN Node answers, but it goes on unencrypted: {e}")
            }
        }
    }

    fn status(&self) -> Option<Report> {
        match &self.plays {
            Plays::File(p) => Some(Report::File(p.status())),
            Plays::List(p) => Some(Report::List(ListReport::of(p.status(), &p.items()))),
            Plays::Nothing | Plays::Opened(_) | Plays::Away { .. } => None,
        }
    }

    fn does(&mut self, c: Command) {
        match c {
            Command::File { path, play } => {
                self.plays = Plays::Nothing;
                self.paths = vec![(0, path.clone())];
                let waits = Backoff::new(AWAY_WAITS.0, AWAY_WAITS.1);
                self.open(path, play, waits);
            }
            Command::Play(play) => {
                if let Plays::Opened(f) = std::mem::replace(&mut self.plays, Plays::Nothing) {
                    self.play(*f, &play);
                }
            }
            Command::List {
                items,
                looped,
                shuffle,
                paused,
                ten_bit,
                first,
                refused,
                software,
            } => {
                self.plays = Plays::Nothing;
                self.numbered(&items);
                let cfg = ListConfig {
                    looped,
                    shuffle,
                    paused,
                    ten_bit,
                    first,
                    refused,
                    software,
                };
                let opens = |i: &ListItem| {
                    say(&Report::Opening {
                        id: i.id.unwrap_or(0),
                    }
                    .line());
                };
                let (out, ff) = (self.out.clone(), self.ff.clone());
                match ListPlayer::open_told(&self.publisher, out, items, ff, cfg, opens) {
                    Ok(p) => self.plays = Plays::List(p),
                    Err(e) => self.cant_send(e),
                }
            }
            Command::Items(items) => {
                if let Plays::List(p) = &self.plays {
                    if let Err(e) = p.set_items(items.clone()) {
                        idn_common::err_line!("the list's items: {e}");
                        return;
                    }
                    self.numbered(&items);
                }
            }
            Command::Refused(r) => {
                if let Plays::List(p) = &self.plays {
                    p.set_refused(r);
                }
            }
            Command::Pause => match &mut self.plays {
                Plays::File(p) => p.pause(),
                Plays::List(p) => p.pause(),
                Plays::Away { play, .. } => play.paused = true,
                Plays::Nothing | Plays::Opened(_) => {}
            },
            Command::Resume => match &mut self.plays {
                Plays::File(p) => p.resume(),
                Plays::List(p) => p.resume(),
                Plays::Away { play, .. } => play.paused = false,
                Plays::Nothing | Plays::Opened(_) => {}
            },
            Command::Seek(to) => match &mut self.plays {
                Plays::File(p) => p.seek(to),
                Plays::Away { play, .. } => play.at = to,
                Plays::List(_) | Plays::Nothing | Plays::Opened(_) => {}
            },
            Command::Next | Command::Previous | Command::Goto(_) | Command::Restart => {
                let Plays::List(p) = &self.plays else { return };
                match c {
                    Command::Next => p.next(),
                    Command::Previous => p.previous(),
                    Command::Goto(place) => p.goto(place),
                    _ => p.restart(),
                }
            }
        }
    }

    /// The paths of `items` by their numbers. Those known already stay (an item just taken
    /// out may still be spoken of), a list's most of them: one changed all day doesn't grow.
    fn numbered(&mut self, items: &[ListItem]) {
        let one = |i: &ListItem| (i.id.unwrap_or(0), i.path.clone());
        let mut paths: Vec<(u64, String)> = items.iter().map(one).collect();
        self.paths.truncate(idn_ffmpeg::player::MAX_ITEMS);
        paths.append(&mut self.paths);
        self.paths = paths;
    }

    /// Opens `path`, and plays it as `play` says, if that is said already.
    fn open(&mut self, path: String, play: Option<FilePlay>, mut waits: Backoff) {
        let cfg = config(&play.clone().unwrap_or_default());
        match MediaFile::open(&path, &cfg) {
            Ok(f) => {
                self.say(Report::Opened {
                    picture: f.picture_length(),
                });
                match play {
                    Some(play) => self.play(f, &play),
                    None => self.plays = Plays::Opened(Box::new(f)),
                }
            }
            Err(e) => {
                self.say(Report::Refused {
                    error: e.to_string(),
                });
                // A looped file is opened again until it can be, as one is that was lost
                // while it played.
                if let Some(play) = play.filter(|p| p.looped) {
                    self.plays = Plays::Away {
                        path,
                        play,
                        at: Instant::now() + waits.next(),
                        waits,
                    };
                }
            }
        }
    }

    fn play(&mut self, f: MediaFile, play: &FilePlay) {
        let (out, ff) = (self.out.clone(), self.ff.clone());
        match FilePlayer::play(&self.publisher, out, f, ff, config(play)) {
            Ok(p) => self.plays = Plays::File(p),
            Err(e) => self.cant_send(e),
        }
    }

    /// Opens a looped file that couldn't be opened again, once it is time.
    fn tries_again(&mut self) {
        if !matches!(&self.plays, Plays::Away { at, .. } if Instant::now() >= *at) {
            return;
        }
        let was = std::mem::replace(&mut self.plays, Plays::Nothing);
        if let Plays::Away {
            path, play, waits, ..
        } = was
        {
            self.open(path, Some(play), waits);
        }
    }
}
