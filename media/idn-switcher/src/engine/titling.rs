//! Titles and the data they show: feeds, desks' values, drawing.

use super::*;
use std::sync::mpsc;

/// What a read of a title's data gave: its rows, or why not.
type DataRead = Result<Vec<crate::data::Row>, String>;

/// A title's data being read, on a thread of its own.
struct Reading {
    id: u32,
    source: crate::data::Source,
    since: Instant,
    /// The title said it had no answer in time.
    late: bool,
}

impl Reading {
    /// Reads title `id`'s `source`, the result to `done`. The thread holds nothing of the
    /// switcher, so one that never ends holds up neither it nor its stop.
    fn start(
        sh: &Shared,
        id: u32,
        source: crate::data::Source,
        done: &mpsc::Sender<(u32, crate::data::Source, DataRead)>,
    ) -> Reading {
        let (src, access, tx) = (source.clone(), sh.data_access(), done.clone());
        let started = std::thread::Builder::new()
            .name("idn-switcher-data-read".into())
            .spawn(move || {
                // (Checked again here: a source restored from a saved setup or show is held
                // to the same rules as one set now.)
                // (A panic is an error too: without an answer it was never read again.)
                let read = crate::guard::guarded("reading the data", || src.read(&access));
                let _ = tx.send((id, src, read));
            });
        if let Err(e) = started {
            let _ = done.send((id, source.clone(), Err(e.to_string())));
        }
        Reading {
            id,
            source,
            since: Instant::now(),
            late: false,
        }
    }
}

/// Puts what a read of title `id`'s `source` gave with the title, unless its source is
/// another by now. Whether that changed anything shown.
fn data_read(sh: &Shared, id: u32, source: &crate::data::Source, read: DataRead) -> bool {
    let mut data = sh.titling.title_data.lock_ok();
    let Some(d) = data.get_mut(&id).filter(|d| d.source == *source) else {
        return false;
    };
    // (Asked for again meanwhile: due still.)
    d.read_at = (!d.asked).then(Instant::now);
    match read {
        Ok(rows) => {
            let changed = d.rows != rows || d.error.is_some();
            d.rows = rows;
            d.row = d.row.min(d.rows.len().saturating_sub(1));
            d.error = None;
            changed
        }
        Err(e) => {
            let changed = d.error.as_ref() != Some(&e);
            d.error = Some(e);
            changed
        }
    }
}

/// How a source of text (IDN Data, captions) is received, opened now.
fn text_config(sh: &Shared, name: &str) -> idn_open_protocol::input::InputConfig {
    let (secure, discovery_server) = sh.site();
    idn_open_protocol::input::InputConfig {
        receiver_name: sh.cfg.name.clone(),
        secure,
        discovery_server,
        mdns_fallback: sh.mdns_fallback.clone(),
        kind: Some(idn_open_protocol::node::routing::ReceiverKind::Switcher),
        ..idn_open_protocol::input::InputConfig::new(name)
    }
}

/// The sources of text (IDN Data, captions) that couldn't be opened, by name: when each is
/// tried again, waits as [`BROWSER_RETRY`]'s.
#[derive(Default)]
pub(super) struct Unopened(BTreeMap<String, (idn_common::backoff::Backoff, Instant)>);

impl Unopened {
    /// Whether `name` may be tried now.
    pub(super) fn due(&self, name: &str, now: Instant) -> bool {
        self.0.get(name).is_none_or(|(_, at)| now >= *at)
    }

    /// `name` couldn't be opened: tried again later. Whether to say so: at the first of a
    /// row only (a feed's was said four times a second, a captions source's never).
    pub(super) fn failed(&mut self, name: &str, now: Instant) -> bool {
        let first = !self.0.contains_key(name);
        let (wait, at) = self.0.entry(name.to_owned()).or_insert_with(|| {
            let (from, most) = BROWSER_RETRY;
            (idn_common::backoff::Backoff::new(from, most), now)
        });
        *at = now + wait.next();
        first
    }

    /// `name`'s receiver, opened now if it is due; `what` it is, for the log.
    fn open(
        &mut self,
        sh: &Shared,
        what: &str,
        name: &str,
    ) -> Option<idn_open_protocol::text::TextReceiver> {
        let now = Instant::now();
        if !self.due(name, now) {
            return None;
        }
        match idn_open_protocol::text::TextReceiver::open(name, text_config(sh, name)) {
            Ok(r) => {
                self.0.remove(name);
                Some(r)
            }
            Err(e) => {
                if self.failed(name, now) {
                    idn_open_protocol::log::log(&format!(
                        "switcher: {what} {name}: {e} (tried again until it opens)"
                    ));
                }
                None
            }
        }
    }
}

/// Titles' data (§S.20): each source read when due (every `every` seconds), each on a
/// thread of its own, so a slow one holds up neither the others nor the captions; rows
/// moved on by themselves when set to. A title whose texts change is drawn again by the
/// titles' thread.
pub(super) fn data_tick(sh: &Arc<Shared>) {
    use idn_open_protocol::text::TextReceiver;
    // IDN Data feeds, by source name: received, not read (R.22); and those that gave
    // something.
    let mut receivers: BTreeMap<String, TextReceiver> = BTreeMap::new();
    let mut heard: std::collections::BTreeSet<String> = Default::default();
    let mut unopened = Unopened::default();
    // Without encryption yet: the site's may come with a Node reached later.
    let mut plain = sh.site().0.is_none();
    let (done, results) = mpsc::channel();
    let mut reading: Vec<Reading> = Vec::new();
    while !sh.stop.load(Ordering::Relaxed) {
        let mut changed = false;
        // (At most 250 ms between looks; a read's end is taken as it comes.)
        if let Ok((id, source, read)) = results.recv_timeout(Duration::from_millis(250)) {
            reading.retain(|r| !(r.id == id && r.source == source));
            changed |= data_read(sh, id, &source, read);
        }
        // The site's encryption is here now: those not heard from are opened again with it.
        if plain && sh.site().0.is_some() {
            plain = false;
            receivers.retain(|n, _| heard.contains(n));
            unopened = Unopened::default();
        }
        let feeds: Vec<(u32, String)> = sh
            .titling
            .title_data
            .lock_ok()
            .iter()
            .filter(|(_, d)| !d.source.feed.is_empty())
            .map(|(id, d)| (*id, d.source.feed.clone()))
            .collect();
        // The closed captions' source (G2) is received here too.
        let from = sh.captions.lock_ok().from.clone();
        let wanted = |n: &String| feeds.iter().any(|(_, f)| f == n) || from.as_ref() == Some(n);
        receivers.retain(|n, _| wanted(n));
        unopened.0.retain(|n, _| wanted(n));
        if let Some(f) = &from {
            if !receivers.contains_key(f)
                && let Some(r) = unopened.open(sh, "captions from", f)
            {
                receivers.insert(f.clone(), r);
            }
            if let Some(r) = receivers.get(f) {
                if !r.captions(Duration::ZERO).is_empty() {
                    heard.insert(f.clone());
                }
                for line in r.new_finals() {
                    let mut c = sh.captions.lock_ok();
                    if c.on {
                        c.captioner.say(&line.text);
                        c.recent.push_back(line.text.chars().take(200).collect());
                        if c.recent.len() > 8 {
                            c.recent.pop_front();
                        }
                        changed = true;
                    }
                }
            }
        }
        for (id, name) in feeds {
            if !receivers.contains_key(&name) {
                let Some(r) = unopened.open(sh, "data feed", &name) else {
                    continue;
                };
                receivers.insert(name.clone(), r);
            }
            // A data feed's rows, or a captions source's text as one row: `{caption}` (its
            // last two lines, the draft too), `{line}` (the one being said), `{final}`.
            let Some(m) = receivers[&name].data(Duration::ZERO).or_else(|| {
                let c = receivers[&name].captions(Duration::ZERO);
                let last = c.last()?;
                let mut row = crate::data::Row::new();
                let two: Vec<&str> = c
                    .iter()
                    .rev()
                    .take(2)
                    .rev()
                    .map(|l| l.text.as_str())
                    .collect();
                row.insert("caption".into(), two.join("\n"));
                row.insert("line".into(), last.text.clone());
                row.insert(
                    "final".into(),
                    c.iter()
                        .rev()
                        .find(|l| l.is_final)
                        .map(|l| l.text.clone())
                        .unwrap_or_default(),
                );
                Some(idn_open_protocol::text::DataMessage::rows(vec![row]))
            }) else {
                continue;
            };
            heard.insert(name.clone());
            let mut data = sh.titling.title_data.lock_ok();
            if let Some(d) = data.get_mut(&id).filter(|d| d.source.feed == name)
                && (d.rows != m.rows || d.error != m.error)
            {
                d.rows = m.rows;
                d.row = d.row.min(d.rows.len().saturating_sub(1));
                d.error = m.error;
                d.read_at = Some(Instant::now());
                changed = true;
            }
        }
        // (Seconds turned into time without a panic: a source given through the library
        // isn't clamped as the API's is, and a negative or NaN one ended this thread; bug
        // run 2026-12.)
        let secs = |s: f32| Duration::try_from_secs_f32(s).unwrap_or(Duration::MAX);
        let due: Vec<(u32, crate::data::Source)> = sh
            .titling
            .title_data
            .lock_ok()
            .iter()
            .filter(|(_, d)| {
                d.source.feed.is_empty()
                    && d.read_at
                        .is_none_or(|t| t.elapsed() >= secs(d.source.every))
            })
            .map(|(id, d)| (*id, d.source.clone()))
            .collect();
        for (id, src) in due {
            // (One read of a source at a time, however long it takes.)
            if !reading.iter().any(|r| r.id == id && r.source == src) {
                if let Some(d) = sh.titling.title_data.lock_ok().get_mut(&id) {
                    d.asked = false;
                }
                reading.push(Reading::start(sh, id, src, &done));
            }
        }
        // One that takes too long says so; its rows still come if it answers after all.
        for r in &mut reading {
            if !r.late && r.since.elapsed() >= sh.cfg.data_timeout {
                r.late = true;
                let limit = sh.cfg.data_timeout.as_secs_f32();
                changed |= data_read(sh, r.id, &r.source, Err(format!("no answer in {limit} s")));
            }
        }
        for d in sh.titling.title_data.lock_ok().values_mut() {
            let every = secs(d.source.advance);
            if d.advancing
                && d.source.advance > 0.0
                && d.rows.len() > 1
                && d.moved_at.elapsed() >= every
            {
                d.row = (d.row + 1) % d.rows.len();
                d.moved_at = Instant::now();
                changed = true;
            }
        }
        if changed {
            let mut s = sh.state.lock_ok();
            bump(&mut s, &sh.changed);
        }
    }
}

/// A placeholder's value besides a title's fields (§S.19): the clock, the date, a timer.
pub(super) fn title_value(sh: &Shared, now: &crate::clock::LocalTime, key: &str) -> Option<String> {
    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let (h, m, s) = (now.hour, now.minute, now.second);
    Some(match key {
        "clock" => format!("{h:02}:{m:02}"),
        "clock:s" => format!("{h:02}:{m:02}:{s:02}"),
        "clock:12" => format!(
            "{}:{m:02} {}",
            (h + 11) % 12 + 1,
            if h < 12 { "am" } else { "pm" }
        ),
        "date" => now.date(),
        "date:long" => format!(
            "{} {} {} {}",
            DAYS[now.weekday as usize % 7],
            now.day,
            MONTHS[(now.month as usize + 11) % 12],
            now.year
        ),
        k => {
            let name = k.strip_prefix("timer:")?;
            let timers = sh.titling.timers.lock_ok();
            crate::clock::duration_text(timers.get(name)?.value(now).0)
        }
    })
}

/// What a placeholder of `title` shows: its data row's (`row`, from [`data_row`]), else its
/// field, else the clock's, the date's or a timer's. A row's columns come before the
/// title's fields of the same name (§S.20).
fn title_text(
    sh: &Shared,
    title: &crate::title::Title,
    row: &Option<(crate::data::Row, usize, usize)>,
    now: &crate::clock::LocalTime,
    key: &str,
) -> Option<String> {
    row_value(row, key)
        .or_else(|| title.fields.get(key).cloned())
        .or_else(|| title_value(sh, now, key))
}

/// Draws a title on its input ([`render_title`]) and shows it, unless by then it is no
/// longer the input's title: one replaced while it was drawn is left to the new one's
/// drawing, not drawn over it.
pub(super) fn draw_title(
    sh: &Shared,
    slot: &Slot,
    title: &crate::title::Title,
) -> Result<(), String> {
    let drawn = render_title(sh, slot, title)?;
    show_title(sh, slot, drawn, |titles| {
        titles.get(&slot.id) == Some(title)
    });
    Ok(())
}

/// A title drawn and not shown yet: its picture and its texts.
pub(super) type DrawnTitle = (Arc<Frame>, Vec<String>);

/// Shows a drawn title on its input if `still` says so, looking at (and changing) the
/// titles with their lock held only for that. Titles are shown one at a time, under
/// `title_texts` (no lock is held while one is drawn), so an older drawing can't land over
/// a newer title's. Whether it was shown.
pub(super) fn show_title(
    sh: &Shared,
    slot: &Slot,
    (frame, texts): DrawnTitle,
    still: impl FnOnce(&mut BTreeMap<u32, crate::title::Title>) -> bool,
) -> bool {
    let mut shown = sh.titling.title_texts.lock_ok();
    let still = still(&mut sh.titling.titles.lock_ok());
    if still {
        store(slot, frame, None);
        shown.insert(slot.id, texts);
    }
    still
}

/// A title picture's file as it is now (`None`: not known).
fn stamp_of(sh: &Shared, file: &str) -> Option<FileStamp> {
    let stamp = sh.titling.title_stamp.lock_ok().clone()?;
    stamp(file)
}

/// Reads a title's picture, with its file's stamp from before (a change while it is read is
/// then seen after).
fn read_title_picture(sh: &Shared, file: &str) -> Result<TitlePicture, String> {
    let stamp = stamp_of(sh, file);
    // As RGBA from the decoder where the program reads them so; else through the
    // picture loader's 4:2:2, turned into RGBA once here (not at every drawing).
    let rgba = sh.titling.title_loader.lock_ok().clone();
    let picture = match rgba {
        Some(load) => load(file).map_err(|e| format!("{file}: {e}"))?,
        None => {
            let loader = sh
                .media
                .loader
                .lock_ok()
                .clone()
                .ok_or("no picture loader for the title's pictures")?;
            let f = loader(file).map_err(|e| format!("{file}: {e}"))?;
            crate::title::Picture::from_frame(&f)
        }
    };
    Ok(TitlePicture {
        picture: Arc::new(picture),
        stamp,
    })
}

/// Reads the pictures `title` shows that aren't read yet, nor among those `given`.
pub(super) fn read_title_pictures(
    sh: &Shared,
    title: &crate::title::Title,
    given: &TitlePictures,
) -> Result<(), String> {
    for file in title.pictures() {
        if given.contains_key(file) || sh.titling.title_pictures.lock_ok().contains_key(file) {
            continue;
        }
        let p = read_title_picture(sh, file)?;
        sh.titling
            .title_pictures
            .lock_ok()
            .insert(file.to_owned(), p);
    }
    Ok(())
}

/// Looks at the files of titles' pictures every [`SwitcherConfig::title_pictures_check`]:
/// one changed, and the same at two looks (not while it is still being written), is read
/// again and its titles drawn with it. One that is gone, or can't be read, leaves the
/// picture shown. A thread of its own: a slow disk holds up no title's clock.
pub(super) fn title_files_watch(sh: &Arc<Shared>) {
    let mut changed: BTreeMap<String, FileStamp> = BTreeMap::new();
    let mut look = Instant::now();
    while !sh.stop.load(Ordering::Relaxed) {
        if Instant::now() < look {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        look_at_title_files(sh, &mut changed);
        look = Instant::now() + sh.cfg.title_pictures_check;
    }
}

/// One look at the titles' picture files; `changed` has those found changed at the last.
fn look_at_title_files(sh: &Shared, changed: &mut BTreeMap<String, FileStamp>) {
    let read: Vec<(String, Option<FileStamp>)> = sh
        .titling
        .title_pictures
        .lock_ok()
        .iter()
        .map(|(f, p)| (f.clone(), p.stamp))
        .collect();
    changed.retain(|f, _| read.iter().any(|(r, _)| r == f));
    for (file, was) in read {
        let Some(now) = stamp_of(sh, &file).filter(|now| was != Some(*now)) else {
            changed.remove(&file);
            continue;
        };
        if changed.insert(file.clone(), now) != Some(now) {
            continue;
        }
        changed.remove(&file);
        match read_title_picture(sh, &file) {
            Ok(p) => show_new_picture(sh, &file, p),
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "switcher: a title's picture changed and can't be read, the one before stays: {e}"
                ));
                // (Not read again until it changes again.)
                if let Some(p) = sh.titling.title_pictures.lock_ok().get_mut(&file) {
                    p.stamp = Some(now);
                }
            }
        }
    }
}

/// Puts `picture`, `file` as read again, in its titles.
fn show_new_picture(sh: &Shared, file: &str, picture: TitlePicture) {
    // (No title set meanwhile: it would be drawn with the old one, or let this one go.)
    let setting = sh.titling.title_set.lock_ok();
    match sh.titling.title_pictures.lock_ok().get_mut(file) {
        Some(p) => *p = picture,
        None => return,
    }
    let shows: Vec<u32> = sh
        .titling
        .titles
        .lock_ok()
        .iter()
        .filter(|(_, t)| t.pictures().contains(&file))
        .map(|(id, _)| *id)
        .collect();
    for id in shows {
        redraw_title(sh, id);
    }
    drop(setting);
    let mut s = sh.state.lock_ok();
    bump(&mut s, &sh.changed);
}

/// Draws a title for its input: its pictures read first (once, with the picture loader),
/// its placeholders filled in now. Shown with [`show_title`].
pub(super) fn render_title(
    sh: &Shared,
    slot: &Slot,
    title: &crate::title::Title,
) -> Result<DrawnTitle, String> {
    read_title_pictures(sh, title, &TitlePictures::new())?;
    let now = crate::clock::local_now();
    let row = data_row(sh, slot.id);
    let value = |k: &str| title_text(sh, title, &row, &now, k);
    let pictures = sh.titling.title_pictures.lock_ok().clone();
    let picture = |p: &str| pictures.get(p).map(|p| p.picture.clone());
    let texts = title.texts(&value);
    let frame = {
        let mut fonts = sh.titling.fonts.lock_ok();
        // (A font file of the machine's, or a text, that can't be drawn: this title's error.)
        let drawn = crate::guard::guarded("drawing the title", || {
            Ok(crate::title::render_with(
                title,
                sh.cfg.width,
                sh.cfg.height,
                fonts.get_or_insert_with(crate::title::Fonts::new),
                &crate::title::Lookups {
                    value: &value,
                    picture: &picture,
                },
            ))
        });
        if drawn.is_err() {
            // (Perhaps left half changed: loaded again for the next title.)
            *fonts = None;
        }
        drawn?
    };
    Ok((Arc::new(frame), texts))
}

/// A moving title that couldn't be drawn (a picture that can't be read) is tried again
/// this long after, not at every tick (its texts never shown, it was read again four
/// times a second).
const TITLE_RETRY: Duration = Duration::from_secs(5);

/// Timers reaching their end (their trigger events), and titles showing a clock or a
/// timer drawn again when what they show changes. Its own thread, four times a second; the
/// inputs' pictures no delay input will show any more, and their read-back buffers no longer
/// used, are let go there too.
pub(super) fn titles_tick(sh: &Arc<Shared>) {
    let mut shown: BTreeMap<String, u64> = BTreeMap::new();
    // Titles that couldn't be drawn, and when (each kept for `TITLE_RETRY`).
    let mut failed: BTreeMap<u32, Instant> = BTreeMap::new();
    while !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        {
            // (With the list let go: freeing a large buffer takes a moment.)
            let slots: Vec<Arc<Slot>> = sh.inputs.lock_ok().values().cloned().collect();
            for slot in slots {
                let mut gone = Gone::new();
                let mut kept = slot.pics.store.lock_ok();
                kept.let_go(slot.pics.limits.delay(), &mut gone);
                drop(kept);
                #[cfg(feature = "gpu")]
                slot.pics.reads.let_go_unused();
            }
        }
        let now = crate::clock::local_now();
        let mut events = Vec::new();
        let mut changed = false;
        {
            let mut timers = sh.titling.timers.lock_ok();
            shown.retain(|n, _| timers.contains_key(n));
            for (name, t) in timers.iter_mut() {
                let (secs, at_end) = t.value(&now);
                if shown.insert(name.clone(), secs) != Some(secs) {
                    changed = true;
                }
                let counting = t.since.is_some() || matches!(t.mode, TimerMode::Until { .. });
                if at_end && counting && !t.ended {
                    t.ended = true;
                    if let TimerMode::Down(total) = t.mode {
                        t.banked = total;
                        t.since = None;
                    }
                    events.push(TriggerEvent::TimerEnd(name.clone()));
                }
                // An Until timer past its end: it counts to tomorrow's.
                if !at_end && matches!(t.mode, TimerMode::Until { .. }) {
                    t.ended = false;
                }
            }
        }
        for ev in &events {
            run_event(sh, ev);
        }
        // Titles whose texts now read differently (a clock, a timer, their data).
        let moving: Vec<(u32, crate::title::Title)> = sh
            .titling
            .titles
            .lock_ok()
            .iter()
            .filter(|(_, t)| t.is_moving() || t.data.is_some())
            .map(|(id, t)| (*id, t.clone()))
            .collect();
        failed.retain(|_, at| at.elapsed() < TITLE_RETRY);
        for (id, title) in moving {
            if failed.contains_key(&id) {
                continue;
            }
            let row = data_row(sh, id);
            let texts = title.texts(&|k| title_text(sh, &title, &row, &now, k));
            if sh.titling.title_texts.lock_ok().get(&id) == Some(&texts) {
                continue;
            }
            let slot = sh.inputs.lock_ok().get(&id).cloned();
            if let Some(slot) = slot
                && draw_title(sh, &slot, &title).is_err()
            {
                failed.insert(id, Instant::now());
            }
        }
        if !events.is_empty() {
            let mut s = sh.state.lock_ok();
            bump(&mut s, &sh.changed);
        } else if changed {
            // Only the timers' seconds moved: counted on their own (`timer_ticks`), which
            // moves the public version but not the state version of real changes.
            let _s = sh.state.lock_ok();
            sh.titling.timer_ticks.fetch_add(1, Ordering::Relaxed);
            sh.changed.notify_all();
        }
    }
}

/// What a desk says it feeds: `<idn_feeds feeds="HOST (Switcher)=12,13&#10;…"/>`, each
/// line a switcher output's full name and the desk's two channels (from 0).
pub fn parse_feeds(xml: &str) -> Option<BTreeMap<String, [u16; 2]>> {
    let e = idn_open_protocol::control::parse_element(xml)?;
    if e.name != "idn_feeds" {
        return None;
    }
    Some(
        e.attr("feeds")
            .unwrap_or("")
            .split('\n')
            .filter_map(|l| {
                let (name, ch) = l.rsplit_once('=')?;
                let (a, b) = ch.split_once(',')?;
                Some((
                    name.trim().to_owned(),
                    [a.trim().parse().ok()?, b.trim().parse().ok()?],
                ))
            })
            .collect(),
    )
}

/// A desk's feed the Node didn't route (it was restarting, it refused) is tried again
/// this long after.
pub(super) const FEED_ROUTE_RETRY: Duration = Duration::from_secs(5);
/// The wait before the list of the network's sources is tried again when it couldn't be
/// opened, and the most it grows to.
const BROWSER_RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));
/// Feeds not routed are logged at most once in this long.
const FEED_ROUTE_LOG_EVERY: Duration = Duration::from_secs(60);

/// When the desks' feeds are routed: on news from a desk, when this switcher's outputs
/// change (a mix made after the desk spoke), and while one failed, every
/// [`FEED_ROUTE_RETRY`] (one that failed once, or a mix made later, was
/// never routed).
#[derive(Default)]
pub(super) struct FeedsDue {
    /// The outputs as last routed: their names and first channels.
    outputs: Vec<(String, usize)>,
    /// When to try again after a failure.
    retry_at: Option<Instant>,
}

impl FeedsDue {
    /// Whether to route now, with `heard` news from a desk and these `outputs`.
    pub(super) fn due(&mut self, heard: bool, outputs: &[(String, usize)], now: Instant) -> bool {
        let due = heard || self.outputs != outputs || self.retry_at.is_some_and(|t| now >= t);
        if due {
            self.outputs = outputs.to_vec();
            self.retry_at = None;
        }
        due
    }

    /// A route failed: tried again after [`FEED_ROUTE_RETRY`].
    pub(super) fn failed(&mut self, now: Instant) {
        self.retry_at.get_or_insert(now + FEED_ROUTE_RETRY);
    }
}

/// Listens to the desks on the network (sources announcing `desk/1`) and routes this
/// switcher's receiver from the channels each desk feeds its outputs with (§S.26): the
/// program's pair, each mix slot's. Only this machine's receiver changes. A feed a desk
/// stops naming is taken off; a desk that goes away leaves its routes (it comes back).
pub(super) fn watch_desks(sh: &Arc<Shared>) {
    use idn_open_protocol::input::{Input, InputConfig, InputEvent};
    use idn_open_protocol::node::routing::RouteChange;
    // The Node, the site's encryption and its Discovery Server: as at the start, or
    // from a Node reached later (below).
    let mut node = sh.routing.node.lock_ok().clone();
    let (mut secure, discovery) = sh.site();
    let open_browser = |secure: &Option<idn_open_protocol::secure::SecureConfig>| {
        let b = idn_open_protocol::discovery::shared(idn_open_protocol::discovery::BrowserConfig {
            interface: None,
            discovery_server: discovery.clone(),
            secure: secure.clone(),
            mdns_fallback: Some(sh.mdns_fallback.clone()),
        });
        if b.is_ok() {
            let nodes = || secure.as_ref()?.site.as_ref()?.list_address().0;
            idn_open_protocol::log::log(&match discovery.clone().or_else(nodes) {
                Some(sv) => {
                    format!("switcher: desks and data feeds from the Discovery Server {sv}")
                }
                None => "switcher: desks and data feeds from mDNS".into(),
            });
        }
        b
    };
    // (One that can't be opened, the network not up yet at the machine's start, is tried
    // again.)
    let mut browser = None;
    let mut open_at = Instant::now();
    let mut wait = idn_common::backoff::Backoff::new(BROWSER_RETRY.0, BROWSER_RETRY.1);
    // The desks that couldn't be opened.
    let mut again: BTreeMap<String, idn_open_protocol::input::Reopen> = BTreeMap::new();
    // What each desk last said, by desk.
    let mut said: BTreeMap<String, BTreeMap<String, [u16; 2]>> = BTreeMap::new();
    let mut due = FeedsDue::default();
    let mut refused = idn_open_protocol::log::Throttle::new(FEED_ROUTE_LOG_EVERY);
    let mut look = Instant::now();
    while !sh.stop.load(Ordering::Relaxed) {
        // The Node reached after the start (`Switcher::attach_node`): the feeds routed
        // through it from now on; without the site's encryption at the start, the desks
        // found and opened again with its encryption and Discovery Server (an enrolled
        // site lists its desks there, not on mDNS).
        if node.is_none()
            && let Some(n) = sh.routing.node.lock_ok().clone()
        {
            if secure.is_none() {
                secure = sh.site().0;
                match open_browser(&secure) {
                    Ok(b) => browser = Some(b),
                    Err(e) => idn_open_protocol::log::log(&format!("switcher: desks' feeds: {e}")),
                }
                sh.routing.desks.lock_ok().clear();
                said.clear();
            }
            node = Some(n);
            look = Instant::now();
        }
        if browser.is_none() && Instant::now() >= open_at {
            match open_browser(&secure) {
                Ok(b) => browser = Some(b),
                Err(e) => {
                    let next = wait.next();
                    open_at = Instant::now() + next;
                    idn_open_protocol::log::log(&format!(
                        "switcher: desks' feeds: {e} (tried again in {} s)",
                        next.as_secs()
                    ));
                }
            }
        }
        if let Some(browser) = &browser
            && Instant::now() >= look
        {
            look = Instant::now() + Duration::from_secs(2);
            // (The desks and the data feeds: what the site's list has, where there is one. To
            // pick an input's source from, and to know one that is gone, also what only the
            // local network has.)
            let all = browser.sources();
            let found = browser.sources_found();
            let answered = browser.list_answered();
            sh.sources.site_answered.store(answered, Ordering::Relaxed);
            *sh.sources.listed.lock_ok() = Some(
                found
                    .iter()
                    .map(|(s, _)| {
                        let at = s.socket_addr().map(|a| a.to_string()).unwrap_or_default();
                        (s.name.clone(), at)
                    })
                    .collect(),
            );
            *sh.sources.text_sources.lock_ok() = all
                .iter()
                .filter(|s| s.offers("text"))
                .map(|s| s.name.clone())
                .collect();
            *sh.sources.other_sources.lock_ok() = found
                .into_iter()
                .filter(|(s, _)| !s.offers("text"))
                .map(|(s, by)| (s.name, by))
                .collect();
            let here: Vec<String> = all
                .into_iter()
                .filter(|s| s.offers("desk"))
                .map(|s| s.name)
                .collect();
            let mut desks = sh.routing.desks.lock_ok();
            desks.retain(|n, _| here.contains(n));
            again.retain(|n, _| here.contains(n));
            for name in here {
                if desks.contains_key(&name) || again.get(&name).is_some_and(|a| !a.due()) {
                    continue;
                }
                let cfg = InputConfig {
                    receiver_name: sh.cfg.name.clone(),
                    secure: secure.clone(),
                    discovery_server: discovery.clone(),
                    mdns_fallback: sh.mdns_fallback.clone(),
                    receive_video: false,
                    audio_channels: Some(Vec::new()),
                    kind: Some(idn_open_protocol::node::routing::ReceiverKind::Switcher),
                    ..InputConfig::new(&name)
                };
                match Input::open(cfg) {
                    Ok(i) => {
                        if again.remove(&name).is_some() {
                            idn_open_protocol::log::log(&format!("switcher: desk {name}: opened"));
                        }
                        desks.insert(name, (Arc::new(i), None));
                    }
                    Err(e) => {
                        if again.entry(name.clone()).or_default().failed(&e) {
                            idn_open_protocol::log::log(&format!(
                                "switcher: desk {name}: {e} (trying again)"
                            ));
                        }
                    }
                }
            }
        }
        let desks: Vec<(String, Arc<Input>)> = sh
            .routing
            .desks
            .lock_ok()
            .iter()
            .map(|(n, (i, _))| (n.clone(), i.clone()))
            .collect();
        if desks.is_empty() {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        let mut heard = false;
        for (name, input) in &desks {
            let wait = Duration::from_millis(250 / desks.len() as u64);
            if let Some(InputEvent::Metadata { xml, .. }) = input.recv(wait)
                && let Some(f) = parse_feeds(&xml)
            {
                if let Some(d) = sh.routing.desks.lock_ok().get_mut(name) {
                    d.1 = Some(Instant::now());
                }
                if said.get(name) != Some(&f) {
                    said.insert(name.clone(), f);
                    heard = true;
                }
            }
        }
        // The feeds are routed by the Node (none: the desks' scenes still work).
        let Some(node) = node.as_ref() else {
            continue;
        };
        // This switcher's outputs that take a feed, and where on the receiver.
        let mut outputs = vec![(sh.outs.program_out.name().to_owned(), 0usize)];
        {
            let s = sh.state.lock_ok();
            let outs = sh.outs.mix_outs.lock_ok();
            for (id, m) in &s.mixes {
                if let Some(o) = outs.get(id) {
                    outputs.push((o.name().to_owned(), 2 + 2 * m.slot));
                }
            }
        }
        if !due.due(heard, &outputs, Instant::now()) {
            continue;
        }
        let mut applied = sh.routing.feeds.lock_ok().clone();
        for (out, first) in outputs {
            let want = said.iter().find_map(|(desk, f)| {
                f.get(&out).map(|&ch| Feed {
                    desk: desk.clone(),
                    ch,
                })
            });
            if applied.get(&out) == want.as_ref() {
                continue;
            }
            // Taken off only when the desk that fed it says so (not when it goes away).
            if want.is_none()
                && applied
                    .get(&out)
                    .is_some_and(|f| !said.contains_key(&f.desk))
            {
                continue;
            }
            let changes: Vec<RouteChange> = (0..2)
                .map(|k| RouteChange {
                    receiver: sh.cfg.name.clone(),
                    ch: (first + k) as u16,
                    to: want.as_ref().map(|f| (f.desk.clone(), f.ch[k])),
                })
                .collect();
            // Both channels again when tried again (one may have been routed).
            let tried = changes
                .iter()
                .try_for_each(|c| match node.request(c.to_element()) {
                    Ok(r) if r.name == "error" => {
                        Err(r.attr("text").unwrap_or("refused").to_owned())
                    }
                    Ok(_) => Ok(()),
                    Err(e) => Err(e.to_string()),
                });
            if let Err(e) = tried {
                due.failed(Instant::now());
                refused.log(
                    &format!(
                        "switcher: {out}: the desk's feed not routed: {e} (tried again in {} s)",
                        FEED_ROUTE_RETRY.as_secs()
                    ),
                    "feeds not routed",
                );
            } else {
                idn_open_protocol::log::log(&format!(
                    "switcher: {out}: sound {}",
                    want.as_ref().map_or("as the stream's".into(), |f| format!(
                        "from {} {}–{}",
                        f.desk,
                        f.ch[0] + 1,
                        f.ch[1] + 1
                    ))
                ));
                match want {
                    Some(f) => applied.insert(out, f),
                    None => applied.remove(&out),
                };
            }
        }
        let changed = *sh.routing.feeds.lock_ok() != applied;
        if changed {
            *sh.routing.feeds.lock_ok() = applied;
            let mut s = sh.state.lock_ok();
            bump(&mut s, &sh.changed);
        }
    }
}
