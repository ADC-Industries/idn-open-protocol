//! A playlist as one output (vMix-style lists): videos, sound files and pictures played one
//! after another on the same source, so a receiver (a switcher's input) follows the list
//! without changing what it takes. A video or a sound plays to its end; a picture shows
//! for its seconds. By hand (next, previous, a place), looping or stopping at the end, in
//! order or shuffled. Items are cut from one to the next, sent as SpeedHQ (no pass-through:
//! one list holds files of different codecs).

use super::convert::{may_send_ten, sent_bits};
use super::passthrough::{describe, stream_description};
use super::{Cmd, Control, Play, PlayerConfig, PlayerState, PlayerStatus};
use crate::Ffmpeg;
use crate::ffi::Demuxer;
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
}

impl Default for ListConfig {
    fn default() -> Self {
        ListConfig {
            looped: true,
            shuffle: false,
            paused: false,
            ten_bit: true,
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
}

struct ListCtl {
    cmds: Mutex<VecDeque<ListCmd>>,
    status: Mutex<ListStatus>,
    stop: AtomicBool,
    /// The stop flag of the item being opened: it ends the wait for an address (one this
    /// side listens at is waited for as long as it takes).
    opening: Mutex<Option<Arc<AtomicBool>>>,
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
        mut out_cfg: OutputConfig,
        mut items: Vec<ListItem>,
        ff: Arc<Ffmpeg>,
        mut cfg: ListConfig,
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
            stop: AtomicBool::new(false),
            opening: Mutex::default(),
        });
        let (o, c, first) = (out.clone(), ctl.clone(), items.clone());
        let thread = std::thread::Builder::new()
            .name("idn-list-player".into())
            .spawn(move || run(&o, &c, first, &ff, &cfg, own_colour))?;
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

    pub fn next(&self) {
        self.cmd(ListCmd::Next);
    }

    pub fn previous(&self) {
        self.cmd(ListCmd::Previous);
    }

    /// Plays the item at `place` (in the list as given).
    pub fn goto(&self, place: usize) {
        self.cmd(ListCmd::Goto(place));
    }

    pub fn pause(&self) {
        self.cmd(ListCmd::Pause);
    }

    pub fn resume(&self) {
        self.cmd(ListCmd::Resume);
    }

    /// The item showing, from its start.
    pub fn restart(&self) {
        self.cmd(ListCmd::Restart);
    }

    /// Replaces the items; the one showing goes on if it is still in the list: the one with
    /// its id, else (given without ids) the one with its file, a file listed twice told
    /// apart by the order.
    pub fn set_items(&self, mut items: Vec<ListItem>) -> Result<(), String> {
        if items.len() > MAX_ITEMS {
            return Err(format!("at most {MAX_ITEMS} items"));
        }
        let mut now = self.items.lock_ok();
        number(&mut items, &now);
        now.clone_from(&items);
        self.cmd(ListCmd::Items(items));
        Ok(())
    }

    /// The items as last given, each with its id.
    pub fn items(&self) -> Vec<ListItem> {
        self.items.lock_ok().clone()
    }

    pub fn status(&self) -> ListStatus {
        self.ctl.status.lock_ok().clone()
    }

    /// Whether an item is being opened.
    #[cfg(test)]
    pub(super) fn opening(&self) -> bool {
        self.ctl.opening.lock_ok().is_some()
    }
}

impl Drop for ListPlayer {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Ordering::Relaxed);
        // (An item waiting for its sender held this, and whoever let the list go, for good.)
        if let Some(stop) = &*self.ctl.opening.lock_ok() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Gives every item of `items` its id: its own where it has one no item before it has;
/// else that of an item of `was` (the list before) with the same file, in order, which
/// `items` doesn't name otherwise; else a new one, in neither list.
pub(super) fn number(items: &mut [ListItem], was: &[ListItem]) {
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
        let _ = self.thread.join();
    }
}

/// Starts `item` on `out`; `own_colour`: described as its file's colours and bits are;
/// `ten_bit`: in 10 bits when it has them; `stop` ends the wait for an address.
pub(super) fn start(
    item: &ListItem,
    out: &Arc<Output>,
    ff: &Arc<Ffmpeg>,
    paused: bool,
    own_colour: bool,
    ten_bit: bool,
    stop: Arc<AtomicBool>,
) -> io::Result<Playing> {
    let demux = Demuxer::open_until(&item.path, stop)?;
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
    let ctl = Arc::new(Control {
        cmds: Mutex::default(),
        status: Mutex::new(PlayerStatus {
            state: if paused {
                PlayerState::Paused
            } else {
                PlayerState::Playing
            },
            position: Duration::ZERO,
            duration: demux.duration_us.map(|us| Duration::from_micros(us as u64)),
            video: None,
            pass_through: Err("a list".into()),
            decoder: None,
            decode_ms: 0.0,
            shifted: Duration::ZERO,
            late_pictures: 0,
            caught_up: 0,
            video_errors: 0,
            paced_by: "own",
        }),
        stop: demux.stop_flag(),
        #[cfg(feature = "gpu")]
        gpu: Mutex::new(None),
    });
    let cfg = PlayerConfig {
        // A picture is a one-picture file sent again and again while it shows.
        looped: picture,
        pass_through: false,
        compressed: false,
        paused,
        ten_bit,
        decoder: picture.then_some(crate::DecoderChoice::Software),
        ..Default::default()
    };
    let (o, c, f) = (out.clone(), ctl.clone(), ff.clone());
    let thread = std::thread::Builder::new()
        .name("idn-list-item".into())
        .spawn(move || {
            let mut p = Play::new(demux, video, audio, None, o, c.clone(), cfg, f);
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

fn run(
    out: &Arc<Output>,
    ctl: &ListCtl,
    mut items: Vec<ListItem>,
    ff: &Arc<Ffmpeg>,
    cfg: &ListConfig,
    own_colour: bool,
) {
    let mut ord = order(items.len(), cfg.shuffle);
    let mut at = 0usize;
    let mut paused = cfg.paused;
    // The item to start; `None` while at the end (or with no items).
    let mut want = (!items.is_empty()).then_some(0usize);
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
    let skip = |item: &ListItem, error: String| {
        ctl.status.lock_ok().skipped = Some(Skipped {
            id: item.id.unwrap_or(0),
            path: item.path.clone(),
            error,
        });
    };
    while !ctl.stop.load(Ordering::Relaxed) {
        if let Some(place) = want.take() {
            if let Some(p) = now.take() {
                p.stop();
            }
            at = place;
            ended = false;
            if let Some(item) = ord.get(at).and_then(|&i| items.get(i)) {
                let stop = Arc::new(AtomicBool::new(false));
                *ctl.opening.lock_ok() = Some(stop.clone());
                // (Let go just before: nobody set the new flag.)
                if ctl.stop.load(Ordering::Relaxed) {
                    break;
                }
                let started = start(item, out, ff, paused, own_colour, cfg.ten_bit, stop);
                *ctl.opening.lock_ok() = None;
                match started {
                    Ok(p) => {
                        now = Some(p);
                        ctl.status.lock_ok().error = None;
                    }
                    // Stopped while it opened: no failure of the item's.
                    Err(_) if ctl.stop.load(Ordering::Relaxed) => break,
                    Err(e) => {
                        // Skipped, after a moment (a list of missing files doesn't spin).
                        ctl.status.lock_ok().error = Some(format!("{}: {e}", item.path));
                        skip(item, e.to_string());
                        std::thread::sleep(Duration::from_millis(500));
                        want = next_place(at, ord.len(), cfg.looped);
                        ended = want.is_none();
                    }
                }
            }
        }
        // Commands.
        let cmds: Vec<ListCmd> = ctl.cmds.lock_ok().drain(..).collect();
        for c in cmds {
            let n = ord.len();
            match c {
                ListCmd::Next if n > 0 => want = Some((at + 1) % n),
                ListCmd::Previous if n > 0 => want = Some((at + n - 1) % n),
                ListCmd::Goto(i) => want = ord.iter().position(|&p| p == i),
                ListCmd::Restart if n > 0 => want = Some(at),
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
                            if want.is_some() || !same {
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
