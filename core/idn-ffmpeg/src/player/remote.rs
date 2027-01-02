//! A player in a process of its own (`idn-codec clip-player`): what the program that
//! started it tells it, and what it says back. A file that ends the process it is decoded in
//! ends that one alone.
//!
//! Each is one line of JSON: a [`Command`] on the player's standard input, a [`Report`] on
//! its standard output after [`Report::MARK`]. The pictures and the sound go neither way: the
//! player is an ordinary source on this machine.
//!
//! A path or an address goes only to the player, never back: an address can hold a password,
//! and an error is cut to a line's length. The player says which it means by its number
//! ([`hide_paths`], [`show_paths`]).

use super::{ListItem, ListStatus, PlayerState, PlayerStatus, Refused, Skipped};
use serde_json::{Value, json};
use std::time::Duration;

/// What makes `idn-codec` such a player: its first argument.
pub const CLIP_PLAYER: &str = "clip-player";

/// How a file plays, in a player of its own (as [`PlayerConfig`](super::PlayerConfig) has
/// them).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FilePlay {
    pub looped: bool,
    pub paused: bool,
    /// Where it starts.
    pub at: Duration,
    pub ten_bit: bool,
    pub picture_rate: Option<(u32, u32)>,
    /// Decoded in software, whatever the machine's setting: the file's players ended while the
    /// GPU may have decoded it.
    pub software: bool,
}

/// What a player is told.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Open this file or address, and play it so; `None`: it is only opened, and waits for
    /// [`Command::Play`].
    File {
        path: String,
        play: Option<FilePlay>,
    },
    /// Play the file opened.
    Play(FilePlay),
    /// Play these items (each with its id) as one output.
    List {
        items: Vec<ListItem>,
        looped: bool,
        shuffle: bool,
        paused: bool,
        ten_bit: bool,
        /// The place it starts at; `None`: the first in its order.
        first: Option<usize>,
        refused: Vec<Refused>,
        /// The files decoded in software ([`ListConfig::software`](super::ListConfig)).
        software: Vec<String>,
    },
    /// The list's items from now on.
    Items(Vec<ListItem>),
    /// The files the list doesn't open from now on.
    Refused(Vec<Refused>),
    Pause,
    Resume,
    Seek(Duration),
    Next,
    Previous,
    Goto(usize),
    Restart,
}

/// A list's status as its player says it: [`ListStatus`], its items by their ids.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ListReport {
    pub index: usize,
    pub count: usize,
    pub item: Option<u64>,
    pub player: Option<PlayerStatus>,
    pub paused: bool,
    pub ended: bool,
    pub error: Option<String>,
    /// The item skipped last, and why.
    pub skipped: Option<(u64, String)>,
    /// Which skip that was ([`Skipped::number`]; 0: none is said).
    pub skips: u64,
}

/// What a player says.
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    /// It waits for this machine's IDN Node, whose encryption it sends with, and plays nothing
    /// until that answers or it goes on without ([`Report::Unencrypted`]).
    NodeAway,
    /// It asks this machine's IDN Node, which may take its time to answer.
    AsksNode,
    /// The Node didn't answer in time: until it does ([`Report::Encrypted`]) it sends
    /// unencrypted, on this machine's own address only.
    Unencrypted,
    /// The Node answered one that sends unencrypted: whoever connects from now on is sent to
    /// with the site's encryption. A connection made before goes on as it is.
    Encrypted,
    /// It opens the graphics device: nothing else it does until [`Report::Hello`].
    OpensDevice,
    /// It runs, and takes commands.
    Hello,
    /// Nothing new, and all that plays was done with a step since this was last said, or has
    /// nothing to do. Said all the time, but not while a decoder, a graphics driver or anything
    /// else in it hangs.
    Alive,
    /// As [`Report::Alive`], but it waits for its file: a disk, a share, a server or a sender
    /// that takes long.
    Waits,
    /// The file is open.
    Opened {
        /// How long each of its pictures shows (zero: not known, or it has none).
        picture: Duration,
    },
    /// The file couldn't be opened.
    Refused {
        error: String,
    },
    /// The list is about to open the item with this id.
    Opening {
        id: u64,
    },
    File(PlayerStatus),
    List(ListReport),
    /// It can't send, whatever the file: it ends.
    CantSend {
        error: String,
    },
}

/// The longest error a player says, in bytes: a report stays well below the line length
/// its reader takes.
const ERROR_MAX: usize = 400;

fn micros(d: Duration) -> u64 {
    d.as_micros().min(u64::MAX as u128) as u64
}

fn duration(v: &Value) -> Option<Duration> {
    v.as_u64().map(Duration::from_micros)
}

fn text(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

fn place(v: &Value) -> Option<usize> {
    v.as_u64().and_then(|n| usize::try_from(n).ok())
}

/// `s` on one line and of [`ERROR_MAX`] bytes at most.
pub(super) fn cut(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if out.len() + c.len_utf8() > ERROR_MAX {
            break;
        }
        out.push(c);
    }
    out
}

impl FilePlay {
    fn json(&self) -> Value {
        json!({
            "loop": self.looped, "paused": self.paused, "at": micros(self.at),
            "ten_bit": self.ten_bit, "rate": self.picture_rate.map(|(n, d)| [n, d]),
            "software": self.software,
        })
    }

    fn from_json(v: &Value) -> Option<FilePlay> {
        let part = |i: usize| v["rate"][i].as_u64().and_then(|n| u32::try_from(n).ok());
        Some(FilePlay {
            looped: v["loop"].as_bool()?,
            paused: v["paused"].as_bool()?,
            at: duration(&v["at"])?,
            ten_bit: v["ten_bit"].as_bool()?,
            picture_rate: part(0).zip(part(1)),
            software: v["software"].as_bool()?,
        })
    }
}

fn items_json(items: &[ListItem]) -> Value {
    let one = |i: &ListItem| json!({"path": i.path, "seconds": i.seconds, "id": i.id});
    items.iter().map(one).collect()
}

fn items_from(v: &Value) -> Option<Vec<ListItem>> {
    let one = |v: &Value| {
        Some(ListItem {
            path: text(&v["path"])?,
            seconds: v["seconds"].as_f64()? as f32,
            id: v["id"].as_u64(),
        })
    };
    v.as_array()?.iter().map(one).collect()
}

fn refused_json(refused: &[Refused]) -> Value {
    let one = |r: &Refused| json!({"path": r.path, "why": r.why});
    refused.iter().map(one).collect()
}

fn refused_from(v: &Value) -> Option<Vec<Refused>> {
    let one = |v: &Value| {
        Some(Refused {
            path: text(&v["path"])?,
            why: text(&v["why"])?,
        })
    };
    v.as_array()?.iter().map(one).collect()
}

impl Command {
    /// As a line, without its end.
    pub fn line(&self) -> String {
        match self {
            Command::File { path, play } => {
                json!({"do": "file", "path": path, "play": play.as_ref().map(FilePlay::json)})
            }
            Command::Play(p) => json!({"do": "play", "play": p.json()}),
            Command::List {
                items,
                looped,
                shuffle,
                paused,
                ten_bit,
                first,
                refused,
                software,
            } => json!({
                "do": "list", "items": items_json(items), "loop": looped, "shuffle": shuffle,
                "paused": paused, "ten_bit": ten_bit, "first": first,
                "refused": refused_json(refused), "software": software,
            }),
            Command::Items(items) => json!({"do": "items", "items": items_json(items)}),
            Command::Refused(r) => json!({"do": "refused", "refused": refused_json(r)}),
            Command::Pause => json!({"do": "pause"}),
            Command::Resume => json!({"do": "resume"}),
            Command::Seek(to) => json!({"do": "seek", "to": micros(*to)}),
            Command::Next => json!({"do": "next"}),
            Command::Previous => json!({"do": "previous"}),
            Command::Goto(place) => json!({"do": "goto", "place": place}),
            Command::Restart => json!({"do": "restart"}),
        }
        .to_string()
    }

    /// The command `line` is; `None`: none.
    pub fn from_line(line: &str) -> Option<Command> {
        let v: Value = serde_json::from_str(line).ok()?;
        Some(match v["do"].as_str()? {
            "file" => Command::File {
                path: text(&v["path"])?,
                play: match &v["play"] {
                    Value::Null => None,
                    p => Some(FilePlay::from_json(p)?),
                },
            },
            "play" => Command::Play(FilePlay::from_json(&v["play"])?),
            "list" => Command::List {
                items: items_from(&v["items"])?,
                looped: v["loop"].as_bool()?,
                shuffle: v["shuffle"].as_bool()?,
                paused: v["paused"].as_bool()?,
                ten_bit: v["ten_bit"].as_bool()?,
                first: place(&v["first"]),
                refused: refused_from(&v["refused"])?,
                software: v["software"]
                    .as_array()?
                    .iter()
                    .map(text)
                    .collect::<Option<_>>()?,
            },
            "items" => Command::Items(items_from(&v["items"])?),
            "refused" => Command::Refused(refused_from(&v["refused"])?),
            "pause" => Command::Pause,
            "resume" => Command::Resume,
            "seek" => Command::Seek(duration(&v["to"])?),
            "next" => Command::Next,
            "previous" => Command::Previous,
            "goto" => Command::Goto(place(&v["place"])?),
            "restart" => Command::Restart,
            _ => return None,
        })
    }
}

fn status_json(s: &PlayerStatus) -> Value {
    let (state, error) = match &s.state {
        PlayerState::Playing => ("playing", None),
        PlayerState::Paused => ("paused", None),
        PlayerState::Ended => ("ended", None),
        PlayerState::Failed(e) => ("failed", Some(cut(e))),
    };
    json!({
        "state": state, "error": error, "position": micros(s.position),
        "duration": s.duration.map(micros), "video": s.video.as_deref().map(cut),
        "decoder": s.decoder.as_deref().map(cut), "decode_ms": s.decode_ms,
        "shifted": micros(s.shifted), "late_pictures": s.late_pictures,
        "caught_up": s.caught_up, "video_errors": s.video_errors, "paced_by": s.paced_by,
    })
}

fn status_from(v: &Value) -> Option<PlayerStatus> {
    Some(PlayerStatus {
        state: match v["state"].as_str()? {
            "playing" => PlayerState::Playing,
            "paused" => PlayerState::Paused,
            "ended" => PlayerState::Ended,
            "failed" => PlayerState::Failed(text(&v["error"]).unwrap_or_default()),
            _ => return None,
        },
        position: duration(&v["position"])?,
        duration: duration(&v["duration"]),
        video: text(&v["video"]),
        // (A player in a process of its own never sends a file's own compressed pictures:
        // they would be decoded where they arrive.)
        pass_through: Err("off".into()),
        decoder: text(&v["decoder"]),
        decode_ms: v["decode_ms"].as_f64().unwrap_or(0.0),
        shifted: duration(&v["shifted"]).unwrap_or_default(),
        late_pictures: v["late_pictures"].as_u64().unwrap_or(0),
        caught_up: v["caught_up"].as_u64().unwrap_or(0),
        video_errors: v["video_errors"].as_u64().unwrap_or(0),
        paced_by: match v["paced_by"].as_str() {
            Some("site") => "site",
            _ => "own",
        },
    })
}

impl ListReport {
    /// `s`, a list's status, its items being `items`.
    pub fn of(s: ListStatus, items: &[ListItem]) -> ListReport {
        let is = |i: &&ListItem| Some(&i.path) == s.item.as_ref();
        let at = items.get(s.index).filter(is);
        let item = at.or_else(|| items.iter().find(is)).and_then(|i| i.id);
        ListReport {
            index: s.index,
            count: s.count,
            item,
            player: s.player,
            paused: s.paused,
            ended: s.ended,
            error: s.error,
            skips: s.skipped.as_ref().map_or(0, |s| s.number),
            skipped: s.skipped.map(|s| (s.id, s.error)),
        }
    }

    /// The list's status, its items being `items`.
    pub fn status(self, items: &[ListItem]) -> ListStatus {
        let path = |id: u64| {
            let of = items.iter().find(|i| i.id == Some(id));
            of.map(|i| i.path.clone())
        };
        let number = self.skips;
        ListStatus {
            index: self.index,
            count: self.count,
            item: self.item.and_then(path),
            player: self.player,
            paused: self.paused,
            ended: self.ended,
            error: self.error,
            // (One taken out of the list since is no longer said.)
            skipped: self.skipped.and_then(|(id, error)| {
                Some(Skipped {
                    id,
                    path: path(id)?,
                    error,
                    number,
                })
            }),
        }
    }
}

impl Report {
    /// What a report's line begins with: anything else on the player's output is none.
    pub const MARK: &str = "clip ";

    /// As a line, without its end; its errors cut to their longest.
    pub fn line(&self) -> String {
        let v = match self {
            Report::NodeAway => json!({"is": "node_away"}),
            Report::AsksNode => json!({"is": "asks_node"}),
            Report::Unencrypted => json!({"is": "unencrypted"}),
            Report::Encrypted => json!({"is": "encrypted"}),
            Report::OpensDevice => json!({"is": "opens_device"}),
            Report::Hello => json!({"is": "here"}),
            Report::Alive => json!({"is": "alive"}),
            Report::Waits => json!({"is": "waits"}),
            Report::Opened { picture } => {
                json!({"is": "open", "picture": micros(*picture)})
            }
            Report::Refused { error } => json!({"is": "refused", "error": cut(error)}),
            Report::Opening { id } => json!({"is": "opening", "id": id}),
            Report::File(s) => json!({"is": "file", "status": status_json(s)}),
            Report::List(l) => json!({
                "is": "list", "index": l.index, "count": l.count, "item": l.item,
                "player": l.player.as_ref().map(status_json), "paused": l.paused,
                "ended": l.ended, "error": l.error.as_deref().map(cut),
                "skipped": l.skipped.as_ref().map(|(id, e)| json!({"id": id, "error": cut(e)})),
                "skips": l.skips,
            }),
            Report::CantSend { error } => json!({"is": "cant_send", "error": cut(error)}),
        };
        format!("{}{v}", Report::MARK)
    }

    /// The report `line` is; `None`: none.
    pub fn from_line(line: &str) -> Option<Report> {
        let v: Value = serde_json::from_str(line.strip_prefix(Report::MARK)?).ok()?;
        let error = || text(&v["error"]).unwrap_or_default();
        Some(match v["is"].as_str()? {
            "node_away" => Report::NodeAway,
            "asks_node" => Report::AsksNode,
            "unencrypted" => Report::Unencrypted,
            "encrypted" => Report::Encrypted,
            "opens_device" => Report::OpensDevice,
            "here" => Report::Hello,
            "alive" => Report::Alive,
            "waits" => Report::Waits,
            "open" => Report::Opened {
                picture: duration(&v["picture"]).unwrap_or_default(),
            },
            "refused" => Report::Refused { error: error() },
            "opening" => Report::Opening {
                id: v["id"].as_u64()?,
            },
            "file" => Report::File(status_from(&v["status"])?),
            "list" => Report::List(ListReport {
                index: place(&v["index"])?,
                count: place(&v["count"])?,
                item: v["item"].as_u64(),
                player: match &v["player"] {
                    Value::Null => None,
                    p => Some(status_from(p)?),
                },
                paused: v["paused"].as_bool()?,
                ended: v["ended"].as_bool()?,
                error: text(&v["error"]),
                skipped: v["skipped"]["id"]
                    .as_u64()
                    .map(|id| (id, text(&v["skipped"]["error"]).unwrap_or_default())),
                skips: v["skips"].as_u64().unwrap_or(0),
            }),
            "cant_send" => Report::CantSend { error: error() },
            _ => return None,
        })
    }

    /// Its errors, each made what `f` makes of it.
    pub fn errors(mut self, f: impl Fn(&str) -> String) -> Report {
        fn player(s: &mut PlayerStatus, f: &impl Fn(&str) -> String) {
            if let PlayerState::Failed(e) = &mut s.state {
                *e = f(e);
            }
        }
        match &mut self {
            Report::Refused { error } | Report::CantSend { error } => *error = f(error),
            Report::File(s) => player(s, &f),
            Report::List(l) => {
                if let Some(s) = l.player.as_mut() {
                    player(s, &f);
                }
                if let Some(e) = l.error.as_mut() {
                    *e = f(e);
                }
                if let Some((_, e)) = l.skipped.as_mut() {
                    *e = f(e);
                }
            }
            Report::NodeAway
            | Report::Waits
            | Report::AsksNode
            | Report::Unencrypted
            | Report::Encrypted
            | Report::OpensDevice
            | Report::Hello
            | Report::Alive
            | Report::Opened { .. }
            | Report::Opening { .. } => {}
        }
        self
    }
}

fn mark(id: u64) -> String {
    format!("<file {id}>")
}

/// `text` with each of `paths` (its number first) replaced by its number, the longest first
/// (one can begin with another).
pub fn hide_paths(text: &str, paths: &[(u64, String)]) -> String {
    let mut by_length: Vec<_> = paths.iter().filter(|p| !p.1.is_empty()).collect();
    by_length.sort_by_key(|p| std::cmp::Reverse(p.1.len()));
    let hide = |t: String, p: &&(u64, String)| t.replace(&p.1, &mark(p.0));
    by_length.iter().fold(text.to_owned(), hide)
}

/// `text` with the numbers [`hide_paths`] put there replaced by the paths again.
pub fn show_paths(text: &str, paths: &[(u64, String)]) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("<file ") {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let shown = paths.iter().find_map(|(id, path)| {
            let after = rest.strip_prefix(mark(*id).as_str())?;
            Some((path, after))
        });
        match shown {
            Some((path, after)) => {
                out.push_str(path);
                rest = after;
            }
            None => {
                out.push('<');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, id: u64) -> ListItem {
        ListItem {
            path: path.into(),
            seconds: 2.5,
            id: Some(id),
        }
    }

    fn status(state: PlayerState) -> PlayerStatus {
        PlayerStatus {
            state,
            position: Duration::from_micros(12_345_678),
            duration: Some(Duration::from_secs(60)),
            video: Some("h264 1920x1080".into()),
            pass_through: Err("off".into()),
            decoder: Some("software".into()),
            decode_ms: 3.25,
            shifted: Duration::from_millis(40),
            late_pictures: 3,
            caught_up: 1,
            video_errors: 2,
            paced_by: "site",
        }
    }

    /// Every command comes out of its line as it went in, on one line whatever is in a
    /// path.
    #[test]
    fn commands_there_and_back() {
        let play = FilePlay {
            looped: true,
            paused: true,
            at: Duration::from_micros(1_234_567),
            ten_bit: true,
            picture_rate: Some((30_000, 1_001)),
            software: true,
        };
        let path = "/media/a \"b\"\nc\u{e9}.mp4".to_owned();
        let refused = Refused {
            path: path.clone(),
            why: "it ended its player".into(),
        };
        let items = vec![item(&path, 7), item("srt://host:9000?passphrase=x", 2)];
        for c in [
            Command::File {
                path: path.clone(),
                play: None,
            },
            Command::File {
                path,
                play: Some(play.clone()),
            },
            Command::Play(FilePlay::default()),
            Command::Play(play),
            Command::List {
                items: items.clone(),
                looped: true,
                shuffle: false,
                paused: true,
                ten_bit: false,
                first: Some(1),
                refused: vec![refused.clone()],
                software: vec!["/media/a \"b\"\n.mp4".into()],
            },
            Command::List {
                items: Vec::new(),
                looped: false,
                shuffle: true,
                paused: false,
                ten_bit: true,
                first: None,
                refused: Vec::new(),
                software: Vec::new(),
            },
            Command::Items(items),
            Command::Refused(vec![refused]),
            Command::Pause,
            Command::Resume,
            Command::Seek(Duration::from_millis(1500)),
            Command::Next,
            Command::Previous,
            Command::Goto(3),
            Command::Restart,
        ] {
            let line = c.line();
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(Command::from_line(&line), Some(c), "{line}");
        }
        for no in ["", "{}", "{\"do\":\"jump\"}", "{\"do\":\"seek\"}", "pause"] {
            assert_eq!(Command::from_line(no), None, "{no}");
        }
    }

    /// Every report comes out of its line as it went in; other output is none.
    #[test]
    fn reports_there_and_back() {
        let list = ListReport {
            index: 2,
            count: 5,
            item: Some(9),
            player: Some(status(PlayerState::Paused)),
            paused: true,
            ended: false,
            error: Some("<file 9>: no video or audio".into()),
            skipped: Some((4, "not there".into())),
            skips: 7,
        };
        for r in [
            Report::NodeAway,
            Report::Waits,
            Report::AsksNode,
            Report::Unencrypted,
            Report::Encrypted,
            Report::OpensDevice,
            Report::Hello,
            Report::Alive,
            Report::Opened {
                picture: Duration::from_millis(40),
            },
            Report::Refused {
                error: "<file 0>: no such file".into(),
            },
            Report::Opening { id: 12 },
            Report::File(status(PlayerState::Playing)),
            Report::File(status(PlayerState::Ended)),
            Report::File(status(PlayerState::Failed("read error".into()))),
            Report::File(PlayerStatus {
                duration: None,
                video: None,
                decoder: None,
                paced_by: "own",
                ..status(PlayerState::Playing)
            }),
            Report::List(list),
            Report::List(ListReport::default()),
            Report::CantSend {
                error: "the port is taken".into(),
            },
        ] {
            let line = r.line();
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(Report::from_line(&line), Some(r), "{line}");
        }
        for no in ["{\"is\":\"here\"}", "clip", "clip {}", "status {}"] {
            assert_eq!(Report::from_line(no), None, "{no}");
        }
    }

    /// The longest errors leave a report short enough for its reader, and it is still one.
    #[test]
    fn long_errors_are_cut() {
        let long = "\"\u{e9}\n".repeat(5000);
        let r = Report::List(ListReport {
            player: Some(status(PlayerState::Failed(long.clone()))),
            error: Some(long.clone()),
            skipped: Some((1, long)),
            ..Default::default()
        });
        let line = r.line();
        assert!(line.len() < 4000, "{}", line.len());
        assert!(Report::from_line(&line).is_some(), "{line}");
    }

    /// A list's items are said by their numbers, and found again by them; a file in the list
    /// twice is the one at its place.
    #[test]
    fn a_lists_items_by_number() {
        let items = [item("/a", 3), item("/b", 5), item("/a", 8)];
        let s = ListStatus {
            index: 2,
            count: 3,
            item: Some("/a".into()),
            player: None,
            paused: false,
            ended: false,
            error: None,
            skipped: Some(Skipped {
                id: 5,
                path: "/b".into(),
                error: "no".into(),
                number: 2,
            }),
        };
        let r = ListReport::of(s.clone(), &items);
        assert_eq!(
            (r.item, r.skipped.clone(), r.skips),
            (Some(8), Some((5, "no".into())), 2)
        );
        assert_eq!(r.clone().status(&items), s);
        // Taken out since: not said.
        assert_eq!(r.status(&items[2..]).skipped, None);
    }

    /// Paths leave a text as numbers and come back; also one that begins with another, one
    /// that itself looks like a number's mark, and a mark cut short.
    #[test]
    fn paths_as_numbers() {
        let paths = [
            (1, "/m/a".to_owned()),
            (2, "/m/a b.mp4".to_owned()),
            (3, "/m/<file 1>.mp4".to_owned()),
        ];
        let said = "/m/a b.mp4: no; /m/a: no; /m/<file 1>.mp4: no";
        let hidden = hide_paths(said, &paths);
        assert_eq!(hidden, "<file 2>: no; <file 1>: no; <file 3>: no");
        assert_eq!(show_paths(&hidden, &paths), said);
        assert_eq!(show_paths("<file 9>, <file 1", &paths), "<file 9>, <file 1");
        let mut r = Report::Refused { error: said.into() };
        r = r.errors(|e| hide_paths(e, &paths));
        assert!(!r.line().contains("/m/"), "{}", r.line());
    }
}
