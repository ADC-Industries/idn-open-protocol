//! A playlist as one output (vMix-style lists): videos, sound files and pictures played one
//! after another on the same source, so a receiver (a switcher's input) follows the list
//! without changing what it takes. A video or a sound plays to its end; a picture shows
//! for its seconds. By hand (next, previous, a place), looping or stopping at the end, in
//! order or shuffled. Items are cut from one to the next, sent as SpeedHQ (no pass-through:
//! one list holds files of different codecs).

use super::convert::{may_send_ten, sent_bits};
use super::passthrough::{describe, stream_description};
use super::{
    Cmd, Control, Play, PlayerConfig, PlayerState, PlayerStatus, limit_reads, wait_stopped,
};
use crate::ffi::Demuxer;
use crate::places::Places;
use crate::{DecoderChoice, Ffmpeg, steps};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{Output, OutputConfig, Publisher};
use idn_open_protocol::color::ColorConfig;
use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Items in a list, at most.
pub const MAX_ITEMS: usize = 1000;

/// One item: a file, and how long it shows when it is a picture.
#[derive(Debug, Clone, PartialEq)]
pub struct ListItem {
    pub path: String,
    /// Seconds a picture shows (a video or a sound plays to its end).
    pub seconds: f32,
    /// Its number in its list (1 to [`MAX_ID`]), kept when the items are replaced: which of
    /// them it is, also when its file is in the list twice. `None`: the list gives it one
    /// ([`ListPlayer::items`]).
    pub id: Option<u64>,
}

/// The largest item id (every whole number up to it is exact in JSON).
pub const MAX_ID: u64 = (1 << 53) - 1;

/// An item that couldn't be played, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Skipped {
    /// The item's id ([`ListItem::id`]).
    pub id: u64,
    pub path: String,
    pub error: String,
    /// Which skip of the list's it was, counted from 1: the same item skipped again is another.
    pub number: u64,
}

/// A file a list doesn't open, and why ([`ListConfig::refused`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub path: String,
    pub why: String,
}

/// How a list plays.
#[derive(Debug, Clone, PartialEq)]
pub struct ListConfig {
    /// Back to the first after the last (otherwise the last picture stays).
    pub looped: bool,
    /// In a random order (a new one each time round).
    pub shuffle: bool,
    /// Start paused on the first item's first picture.
    pub paused: bool,
    /// Send the items of 10 bits or more in 10 bits, as [`PlayerConfig::ten_bit`] says
    /// (default on): each item in its own bits.
    pub ten_bit: bool,
    /// The place (in the list as given) it starts at; `None`: the first in its order.
    pub first: Option<usize>,
    /// Files not to be opened: their items are skipped, with the reason given
    /// ([`ListPlayer::set_refused`]).
    pub refused: Vec<Refused>,
    /// Files decoded in software, whatever the [`Ffmpeg`]'s setting is: a GPU's decoder may
    /// not live through them.
    pub software: Vec<String>,
}

impl Default for ListConfig {
    fn default() -> Self {
        ListConfig {
            looped: true,
            shuffle: false,
            paused: false,
            ten_bit: true,
            first: None,
            refused: Vec::new(),
            software: Vec::new(),
        }
    }
}

/// A list's status, from [`ListPlayer::status`].
#[derive(Debug, Clone, PartialEq)]
pub struct ListStatus {
    /// The place (in the list as given) of the item showing.
    pub index: usize,
    pub count: usize,
    /// The item showing, and its player's status.
    pub item: Option<String>,
    pub player: Option<PlayerStatus>,
    pub paused: bool,
    /// It reached the end of its last item and doesn't loop.
    pub ended: bool,
    /// Why the item just tried couldn't be played, until another one plays.
    pub error: Option<String>,
    /// The last item skipped as it couldn't be played: kept while others play, until it
    /// plays to its end or leaves the list.
    pub skipped: Option<Skipped>,
}

enum ListCmd {
    Next,
    Previous,
    Goto(usize),
    Pause,
    Resume,
    Restart,
    Items(Vec<ListItem>),
    Refused(Vec<Refused>),
}

/// Told of each item just before its file is opened, on the list's own thread.
type Opens = Box<dyn Fn(&ListItem) + Send>;

struct ListCtl {
    cmds: Mutex<VecDeque<ListCmd>>,
    status: Mutex<ListStatus>,
    stop: Arc<AtomicBool>,
    /// The item being opened and its stop flag, which ends the wait for an address (one
    /// this side listens at is waited for as long as it takes).
    opening: Mutex<Option<(ListItem, Arc<AtomicBool>)>>,
}

impl ListCtl {
    /// Gives up the item being opened, if there is one and `which` says so.
    fn give_up(&self, which: impl FnOnce(&ListItem) -> bool) {
        if let Some((item, stop)) = &*self.opening.lock_ok()
            && which(item)
        {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// A playlist playing as an output. Dropping it stops the output.
pub struct ListPlayer {
    out: Arc<Output>,
    /// The items as last given, each with its id.
    items: Mutex<Vec<ListItem>>,
    ctl: Arc<ListCtl>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// A picture file, by its name (shown for its seconds, not played).
pub fn is_picture(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".bmp", ".webp", ".tif", ".tiff", ".gif",
    ]
    .iter()
    .any(|e| p.ends_with(e))
}

impl ListPlayer {
    /// Starts an output (`out_cfg`; sent as SpeedHQ) playing `items`.
    pub fn open(
        publisher: &Publisher,
        out_cfg: OutputConfig,
        items: Vec<ListItem>,
        ff: Arc<Ffmpeg>,
        cfg: ListConfig,
    ) -> io::Result<Self> {
        Self::open_told(publisher, out_cfg, items, ff, cfg, |_| ())
    }

    /// As [`open`](Self::open); `opens` is told each item just before its file is opened,
    /// and the file waits for it: should the file end the whole process, whoever was told
    /// knows which it was.
    pub fn open_told(
        publisher: &Publisher,
        mut out_cfg: OutputConfig,
        mut items: Vec<ListItem>,
        ff: Arc<Ffmpeg>,
        mut cfg: ListConfig,
        opens: impl Fn(&ListItem) + Send + 'static,
    ) -> io::Result<Self> {
        if items.len() > MAX_ITEMS {
            return Err(idn_common::err::invalid_input(format!(
                "at most {MAX_ITEMS} items"
            )));
        }
        number(&mut items, &[]);
        out_cfg.codec = None;
        // (A colour description of the application's stands for every item.)
        let own_colour = out_cfg.color_info.is_none();
        let out = Arc::new(Output::new(publisher, out_cfg)?);
        cfg.ten_bit = may_send_ten(&out, cfg.ten_bit, own_colour);
        let ctl = Arc::new(ListCtl {
            cmds: Mutex::default(),
            status: Mutex::new(ListStatus {
                index: 0,
                count: items.len(),
                item: None,
                player: None,
                paused: cfg.paused,
                ended: false,
                error: None,
                skipped: None,
            }),
            stop: Arc::default(),
            opening: Mutex::default(),
        });
        let (o, c, first) = (Onto::new(out.clone()), ctl.clone(), items.clone());
        let opens: Opens = Box::new(opens);
        let thread = std::thread::Builder::new()
            .name("idn-list-player".into())
            .spawn(move || {
                let _on = steps::enter(c.stop.clone());
                run(&o, &c, first, &ff, &cfg, own_colour, &*opens);
            })?;
        Ok(ListPlayer {
            out,
            items: Mutex::new(items),
            ctl,
            thread: Some(thread),
        })
    }

    /// The output the list plays on.
    pub fn output(&self) -> &Arc<Output> {
        &self.out
    }

    fn cmd(&self, c: ListCmd) {
        self.ctl.cmds.lock_ok().push_back(c);
    }

    /// As [`cmd`](Self::cmd), for one that leaves the item showing or starts it anew: one
    /// still being opened is given up. (It waited until the item's sender came. The command
    /// first, then the flag: the list's thread looks for commands once its flag is there.)
    fn cmd_now(&self, c: ListCmd) {
        self.cmd(c);
        self.ctl.give_up(|_| true);
    }

    /// The next item, at once: one waiting for its sender, or for its address to answer, is
    /// left (as by [`previous`](Self::previous), [`goto`](Self::goto) and
    /// [`restart`](Self::restart)).
    pub fn next(&self) {
        self.cmd_now(ListCmd::Next);
    }

    pub fn previous(&self) {
        self.cmd_now(ListCmd::Previous);
    }

    /// Plays the item at `place` (in the list as given); nothing when there is none.
    pub fn goto(&self, place: usize) {
        if place < self.items.lock_ok().len() {
            self.cmd_now(ListCmd::Goto(place));
        }
    }

    pub fn pause(&self) {
        self.cmd(ListCmd::Pause);
    }

    pub fn resume(&self) {
        self.cmd(ListCmd::Resume);
    }

    /// The item showing, from its start.
    pub fn restart(&self) {
        self.cmd_now(ListCmd::Restart);
    }

    /// Replaces the items; the one showing goes on if it is still in the list: the one with
    /// its id, else (given without ids) the one with its file, a file listed twice told
    /// apart by the order. One still being opened goes on opening if it is, and the new items
    /// are taken once it is open; else it is given up.
    pub fn set_items(&self, mut items: Vec<ListItem>) -> Result<(), String> {
        if items.len() > MAX_ITEMS {
            return Err(format!("at most {MAX_ITEMS} items"));
        }
        let mut now = self.items.lock_ok();
        number(&mut items, &now);
        now.clone_from(&items);
        self.cmd(ListCmd::Items(items));
        self.ctl.give_up(|item| !still_in(item, &now));
        Ok(())
    }

    /// Replaces the files not to be opened ([`ListConfig::refused`]). One playing goes on
    /// until its item is over.
    pub fn set_refused(&self, refused: Vec<Refused>) {
        self.cmd(ListCmd::Refused(refused));
    }

    /// The items as last given, each with its id.
    pub fn items(&self) -> Vec<ListItem> {
        self.items.lock_ok().clone()
    }

    pub fn status(&self) -> ListStatus {
        self.ctl.status.lock_ok().clone()
    }

    /// The path of the item being opened, and its stop flag.
    #[cfg(test)]
    pub(super) fn opening(&self) -> Option<(String, Arc<AtomicBool>)> {
        let opening = self.ctl.opening.lock_ok();
        opening.as_ref().map(|(i, s)| (i.path.clone(), s.clone()))
    }
}

impl Drop for ListPlayer {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Ordering::Relaxed);
        // (An item waiting for its sender held this, and whoever let the list go, for good.)
        self.ctl.give_up(|_| true);
        if let Some(t) = self.thread.take() {
            wait_stopped(t);
        }
    }
}

/// Gives every item of `items` its id: its own where it has one no item before it has;
/// else that of an item of `was` (the list before) with the same file, in order, which
/// `items` doesn't name otherwise; else a new one, in neither list.
pub fn number(items: &mut [ListItem], was: &[ListItem]) {
    let mut used = BTreeSet::new();
    for i in items.iter_mut() {
        i.id =
            i.id.filter(|id| (1..=MAX_ID).contains(id) && used.insert(*id));
    }
    let old: BTreeSet<u64> = was.iter().filter_map(|i| i.id).collect();
    let mut last = old.union(&used).copied().max().unwrap_or(0);
    for i in items.iter_mut().filter(|i| i.id.is_none()) {
        let same = was
            .iter()
            .filter(|w| w.path == i.path)
            .filter_map(|w| w.id)
            .find(|id| !used.contains(id));
        let id = same.unwrap_or_else(|| {
            loop {
                last = last % MAX_ID + 1;
                if !used.contains(&last) && !old.contains(&last) {
                    return last;
                }
            }
        });
        used.insert(id);
        i.id = Some(id);
    }
}

/// Where item `k` of `was` is in `items`: the one with its id, else the one with its file
/// (listed several times: the same one of them in order, or the last there is).
pub(super) fn place_of(was: &[ListItem], k: usize, items: &[ListItem]) -> Option<usize> {
    let item = was.get(k)?;
    if let Some(i) = items.iter().position(|i| i.id == item.id) {
        return Some(i);
    }
    let before = was[..k].iter().filter(|i| i.path == item.path).count();
    items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.path == item.path)
        .map(|(n, _)| n)
        .take(before + 1)
        .last()
}

/// Whether `item` is still in `items` with the same file: the one with its id, else (its id
/// gone) one with its file, as [`place_of`] finds it.
fn still_in(item: &ListItem, items: &[ListItem]) -> bool {
    match items.iter().find(|i| i.id == item.id) {
        Some(i) => i.path == item.path,
        None => items.iter().any(|i| i.path == item.path),
    }
}

/// The order a list's `n` items play in.
fn order(n: usize, shuffle: bool) -> Vec<usize> {
    let mut o: Vec<usize> = (0..n).collect();
    if shuffle {
        let mut x = idn_common::epoch::now().as_nanos() as u64 | 1;
        for i in (1..n).rev() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            o.swap(i, (x % (i as u64 + 1)) as usize);
        }
    }
    o
}

/// An item playing: its player's control and thread.
pub(super) struct Playing {
    ctl: Arc<Control>,
    thread: std::thread::JoinHandle<()>,
    picture: bool,
    /// How long it has shown (a picture's, not counting pauses), and since when.
    shown: Duration,
    since: Option<Instant>,
}

impl Playing {
    pub(super) fn stop(self) {
        self.ctl.stop.store(true, Ordering::Relaxed);
        wait_stopped(self.thread);
    }
}

/// A list's output, and where its sound has got to on the sound clock's timeline: the next
/// item's goes on from there.
pub(super) struct Onto {
    out: Arc<Output>,
    places: Arc<Mutex<Places>>,
}

impl Onto {
    pub(super) fn new(out: Arc<Output>) -> Onto {
        Onto {
            out,
            places: Arc::default(),
        }
    }
}

/// Starts `item` on `onto`; `own_colour`: described as its file's colours and bits are;
/// `ten_bit`: in 10 bits when it has them; `stop` ends the wait for an address.
pub(super) fn start(
    item: &ListItem,
    onto: &Onto,
    ff: &Arc<Ffmpeg>,
    paused: bool,
    own_colour: bool,
    ten_bit: bool,
    stop: Arc<AtomicBool>,
) -> io::Result<Playing> {
    let out = &onto.out;
    let mut demux = Demuxer::open_until(&item.path, stop)?;
    limit_reads(&mut demux);
    let video = demux.streams.iter().position(|s| s.video);
    let audio = demux.streams.iter().position(|s| !s.video);
    if video.is_none() && audio.is_none() {
        return Err(io::Error::other("no video or audio"));
    }
    let picture = is_picture(&item.path);
    if let Some(v) = video {
        let (n, d) = demux.streams[v].frame_rate;
        if n > 0 && d > 0 && !picture {
            out.set_frame_rate((n as u32, d as u32));
        }
        // Its colour, as a file playing alone says it (from BT.709 SDR each time: an RGB
        // picture is made that, whatever played before it). The item before has stopped:
        // none of its pictures goes out under this one's.
        if own_colour {
            let mut c = ColorConfig::default();
            let d = stream_description(&demux.streams[v]);
            describe(&d, &mut c);
            out.set_color(&c);
            out.set_bits(sent_bits(d.format, ten_bit));
        }
    }
    let status = PlayerStatus::first(paused, demux.duration_us, None, Err("a list".into()));
    let ctl = Control::new(status, demux.stop_flag());
    let cfg = PlayerConfig {
        // A picture is a one-picture file sent again and again while it shows.
        looped: picture,
        pass_through: false,
        compressed: false,
        paused,
        ten_bit,
        decoder: picture.then_some(DecoderChoice::Software),
        ..Default::default()
    };
    let (o, c, f) = (out.clone(), ctl.clone(), ff.clone());
    let places = onto.places.clone();
    let thread = std::thread::Builder::new()
        .name("idn-list-item".into())
        .spawn(move || {
            let _on = steps::enter(c.stop.clone());
            let mut p = Play::new(demux, video, audio, None, o, c.clone(), cfg, f);
            p.places = places;
            p.describe = own_colour;
            if let Err(e) = p.run() {
                c.status.lock_ok().state = PlayerState::Failed(e.to_string());
            }
        })?;
    Ok(Playing {
        ctl,
        thread,
        picture,
        shown: Duration::ZERO,
        since: (!paused).then(Instant::now),
    })
}

/// How long a list that doesn't loop goes on trying its last items when none of them could be
/// played, before it ends; and the first wait and the longest between two rounds.
const AWAY_FOR: Duration = Duration::from_secs(60);
const AWAY_WAITS: (Duration, Duration) = (Duration::from_millis(500), Duration::from_secs(10));

/// The end of a list that doesn't loop, held off while the items just before it can't be
/// played: their share may be back in a moment. (A short outage used up the rest of the
/// list: each item was skipped, and the list had ended.)
#[derive(Default)]
struct EndHeld {
    /// The first item that failed since one last played.
    first: Option<usize>,
    /// Since when the end is held off, when it last was, and the waits.
    tries: Option<(Instant, Instant, Backoff)>,
    /// When the items are tried again, and from which.
    again: Option<(Instant, usize)>,
}

impl EndHeld {
    /// The item at `place` couldn't be played.
    fn failed(&mut self, place: usize) {
        self.first.get_or_insert(place);
    }

    /// An item plays.
    fn plays(&mut self) {
        self.first = None;
    }

    /// The list is at its end at `now`: whether it goes on from the first that failed, in a
    /// moment ([`due`](Self::due)).
    fn hold(&mut self, now: Instant) -> bool {
        let Some(first) = self.first.take() else {
            return false;
        };
        // (Another outage than the last one: its time is its own.)
        let old =
            |t: &mut (Instant, Instant, Backoff)| now.duration_since(t.1) > AWAY_FOR + AWAY_WAITS.1;
        let _ = self.tries.take_if(old);
        let (since, last, waits) = self
            .tries
            .get_or_insert_with(|| (now, now, Backoff::new(AWAY_WAITS.0, AWAY_WAITS.1)));
        if now.duration_since(*since) >= AWAY_FOR {
            return false;
        }
        *last = now;
        self.again = Some((now + waits.next(), first));
        true
    }

    /// The item to go on from, once it is time.
    fn due(&mut self, now: Instant) -> Option<usize> {
        self.again.take_if(|a| now >= a.0).map(|a| a.1)
    }
}

fn run(
    onto: &Onto,
    ctl: &ListCtl,
    mut items: Vec<ListItem>,
    ff: &Arc<Ffmpeg>,
    cfg: &ListConfig,
    own_colour: bool,
    opens: &dyn Fn(&ListItem),
) {
    // (Made only where it is wanted.)
    let software =
        (!cfg.software.is_empty()).then(|| Arc::new(ff.with_decoder(DecoderChoice::Software)));
    let mut ord = order(items.len(), cfg.shuffle);
    let mut at = 0usize;
    let mut paused = cfg.paused;
    // The item to start; `None` while at the end (or with no items).
    let first = cfg.first.and_then(|f| ord.iter().position(|&p| p == f));
    let mut want = (!items.is_empty()).then_some(first.unwrap_or(0));
    let mut refused = cfg.refused.clone();
    let mut now: Option<Playing> = None;
    let set_status = |items: &[ListItem],
                      ord: &[usize],
                      at: usize,
                      now: &Option<Playing>,
                      paused: bool,
                      ended: bool| {
        let mut s = ctl.status.lock_ok();
        s.count = items.len();
        s.index = ord.get(at).copied().unwrap_or(0);
        s.item = ord
            .get(at)
            .and_then(|&i| items.get(i))
            .map(|i| i.path.clone());
        s.player = now.as_ref().map(|p| p.ctl.status.lock_ok().clone());
        s.paused = paused;
        s.ended = ended;
    };
    let mut ended = false;
    let mut end_held = EndHeld::default();
    let skips = std::cell::Cell::new(0u64);
    let skip = |item: &ListItem, error: String| {
        skips.set(skips.get() + 1);
        ctl.status.lock_ok().skipped = Some(Skipped {
            id: item.id.unwrap_or(0),
            path: item.path.clone(),
            error,
            number: skips.get(),
        });
    };
    while !ctl.stop.load(Ordering::Relaxed) {
        steps::step();
        if let Some(place) = want.take() {
            if let Some(p) = now.take() {
                p.stop();
            }
            at = place;
            ended = false;
            end_held.again = None;
            if let Some(item) = ord.get(at).and_then(|&i| items.get(i)) {
                let stop = Arc::new(AtomicBool::new(false));
                *ctl.opening.lock_ok() = Some((item.clone(), stop.clone()));
                // (Let go just before: nobody set the new flag.)
                if ctl.stop.load(Ordering::Relaxed) {
                    break;
                }
                // (Nor did a command given just before: it is run first, below.)
                let told = !ctl.cmds.lock_ok().is_empty();
                let no = refused.iter().find(|r| r.path == item.path);
                let started = (!told).then(|| match no {
                    Some(r) => Err(io::Error::other(r.why.clone())),
                    None => {
                        opens(item);
                        let soft = software.as_ref();
                        let ff = soft
                            .filter(|_| cfg.software.contains(&item.path))
                            .unwrap_or(ff);
                        start(
                            item,
                            onto,
                            ff,
                            paused,
                            own_colour,
                            cfg.ten_bit,
                            stop.clone(),
                        )
                    }
                });
                *ctl.opening.lock_ok() = None;
                match started {
                    None => want = Some(at),
                    Some(Ok(p)) => {
                        now = Some(p);
                        end_held.plays();
                        ctl.status.lock_ok().error = None;
                    }
                    // Stopped while it opened: no failure of the item's.
                    Some(Err(_)) if ctl.stop.load(Ordering::Relaxed) => break,
                    // Given up for a command, below: from this item on.
                    Some(Err(_)) if stop.load(Ordering::Relaxed) => want = Some(at),
                    Some(Err(e)) => {
                        // Skipped, after a moment (a list of missing files doesn't spin).
                        ctl.status.lock_ok().error = Some(format!("{}: {e}", item.path));
                        skip(item, e.to_string());
                        // (One refused isn't back in a moment: it doesn't hold the end off.)
                        if no.is_none() {
                            end_held.failed(at);
                        }
                        std::thread::sleep(Duration::from_millis(500));
                        want = next_place(at, ord.len(), cfg.looped);
                        ended = want.is_none();
                    }
                }
            }
        }
        // Commands.
        let cmds: Vec<ListCmd> = ctl.cmds.lock_ok().drain(..).collect();
        // Where the next command goes from: the item showing, or the one a command before it
        // went to (two "next" given while an item was being left moved the list by one).
        let mut from = at;
        for c in cmds {
            let n = ord.len();
            match c {
                ListCmd::Next if n > 0 => {
                    from = (from + 1) % n;
                    want = Some(from);
                }
                ListCmd::Previous if n > 0 => {
                    from = (from + n - 1) % n;
                    want = Some(from);
                }
                // (One no longer in the list: nothing, and what was wanted still is.)
                ListCmd::Goto(i) => {
                    if let Some(p) = ord.iter().position(|&p| p == i) {
                        from = p;
                        want = Some(p);
                    }
                }
                ListCmd::Restart if n > 0 => want = Some(from),
                ListCmd::Pause => {
                    paused = true;
                    if let Some(p) = now.as_mut() {
                        p.ctl.cmds.lock_ok().push_back(Cmd::Pause);
                        if let Some(t) = p.since.take() {
                            p.shown += t.elapsed();
                        }
                    }
                }
                ListCmd::Resume => {
                    paused = false;
                    if let Some(p) = now.as_mut() {
                        p.ctl.cmds.lock_ok().push_back(Cmd::Resume);
                        p.since.get_or_insert_with(Instant::now);
                    }
                    if ended && n > 0 {
                        want = Some(0);
                    }
                }
                ListCmd::Refused(new) => refused = new,
                ListCmd::Items(new) => {
                    // The item showing (or about to) keeps playing where it is now in the
                    // list; one that is another file now starts.
                    let aim = ord.get(want.unwrap_or(at)).copied();
                    let place = aim.and_then(|k| place_of(&items, k, &new));
                    let same = aim
                        .zip(place)
                        .is_some_and(|(k, i)| items[k].path == new[i].path);
                    items = new;
                    ord = order(items.len(), cfg.shuffle);
                    // (Places of the list before.)
                    let held = std::mem::take(&mut end_held).again.is_some();
                    {
                        let mut s = ctl.status.lock_ok();
                        if let Some(id) = s.skipped.as_ref().map(|x| x.id)
                            && !items.iter().any(|i| i.id == Some(id))
                        {
                            s.skipped = None;
                        }
                    }
                    match place {
                        Some(i) => {
                            at = ord.iter().position(|&p| p == i).unwrap_or(0);
                            if want.is_some() || !same || held {
                                want = Some(at);
                            }
                        }
                        None => {
                            at = 0;
                            want = (!items.is_empty()).then_some(0);
                            if items.is_empty()
                                && let Some(p) = now.take()
                            {
                                p.stop();
                            }
                        }
                    }
                    from = at;
                }
                _ => {}
            }
        }
        // The item showing: finished?
        if want.is_none()
            && let Some(p) = now.as_ref()
        {
            let state = p.ctl.status.lock_ok().state.clone();
            let item = ord.get(at).and_then(|&i| items.get(i));
            let failed = matches!(state, PlayerState::Failed(_));
            let done = match state {
                PlayerState::Ended => true,
                PlayerState::Failed(e) => {
                    ctl.status.lock_ok().error = Some(e.clone());
                    if let Some(item) = item {
                        skip(item, e);
                    }
                    end_held.failed(at);
                    true
                }
                _ => {
                    p.picture
                        && item.is_some_and(|i| {
                            p.shown + p.since.map_or(Duration::ZERO, |t| t.elapsed())
                                >= Duration::from_secs_f32(i.seconds.max(0.1))
                        })
                }
            };
            if done && !failed {
                // Played to its end: no longer the one skipped.
                let mut s = ctl.status.lock_ok();
                if let Some(id) = s.skipped.as_ref().map(|x| x.id)
                    && item.is_some_and(|i| i.id == Some(id))
                {
                    s.skipped = None;
                }
            }
            if done {
                want = next_place(at, ord.len(), cfg.looped);
                if want == Some(0) && cfg.shuffle {
                    ord = order(items.len(), true);
                }
                if want.is_none() {
                    // The end: the last picture stays (the output keeps it), playing stops.
                    ended = true;
                    if let Some(p) = now.take() {
                        p.stop();
                    }
                }
            }
        }
        if want.is_none() {
            if ended && end_held.hold(Instant::now()) {
                ended = false;
            }
            want = end_held.due(Instant::now());
        }
        set_status(&items, &ord, at, &now, paused, ended);
        if want.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    if let Some(p) = now.take() {
        p.stop();
    }
}

/// The place after `at` of `n`: the next, the first again when looping, else none.
fn next_place(at: usize, n: usize, looped: bool) -> Option<usize> {
    if at + 1 < n {
        Some(at + 1)
    } else if looped && n > 0 {
        Some(0)
    } else {
        None
    }
}

#[cfg(test)]
mod end_tests {
    use super::*;

    /// The end is held off while the last items can't be played, from the first of them, for
    /// a minute; not when the last one played. A later outage has its own minute.
    #[test]
    fn a_list_goes_on_from_the_items_an_outage_skipped() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut e = EndHeld::default();
        assert!(!e.hold(at(0)), "nothing failed");
        e.failed(1);
        e.plays();
        assert!(!e.hold(at(0)), "the last one played");
        e.failed(1);
        e.failed(2);
        assert!(e.hold(at(0)));
        assert!(!e.hold(at(1)), "held already");
        assert_eq!(e.due(at(10)), None);
        assert_eq!(e.due(at(11_000)), Some(1));
        assert_eq!(e.due(at(11_000)), None);
        e.failed(1);
        assert!(!e.hold(at(61_000)), "given up");
        e.failed(3);
        assert!(e.hold(at(600_000)), "another outage");
        assert_eq!(e.due(at(611_000)), Some(3));
    }
}
