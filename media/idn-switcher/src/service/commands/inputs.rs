//! The inputs' commands: added (from a stream, a list, a file or picture, a title template
//! or any other source), removed and renamed; files and lists played; slideshows moved on;
//! an input's filters, camera and virtual shot.

use super::*;
#[cfg(feature = "ffmpeg")]
use crate::service::read_later::{Change, ListRead, read_list};

/// How long an address must have been listened at without an error for `add_input` to answer
/// (a port that is taken, or a key that is refused, says so at once).
#[cfg(feature = "ffmpeg")]
const LISTENS_AFTER: Duration = Duration::from_millis(300);
/// The longest `add_input` waits for that: the thread that listens may be busy.
#[cfg(feature = "ffmpeg")]
const LISTEN_WAIT: Duration = Duration::from_secs(2);
/// How long `remove_input` waits for the input's player to end (its port and file are free
/// then); one whose file doesn't answer ends by itself.
#[cfg(feature = "ffmpeg")]
const PLAYER_END_WAIT: Duration = Duration::from_millis(500);

/// Lets go of `gone` on a thread of its own, waited for `most` at the most: a player that
/// reads a share whose server is gone takes seconds to end. `alive`: the engine hasn't ended
/// before it has.
#[cfg(feature = "ffmpeg")]
fn let_go<T: Send + 'static>(gone: T, alive: crate::engine::Alive, most: Duration) {
    // (No thread to be had: let go here, with the closure.)
    let spawned = std::thread::Builder::new()
        .name("idn-switcher-let-go".into())
        .spawn(move || {
            let _alive = alive;
            drop(gone);
        });
    if let Ok(t) = spawned {
        idn_common::worker::join_within(t, most);
    }
}

/// A file input's label: the one given, else its file's name.
#[cfg(feature = "ffmpeg")]
fn file_label(v: &Value) -> String {
    let path = v["file"].as_str().unwrap_or_default();
    v["label"].as_str().map(str::to_owned).unwrap_or_else(|| {
        // (An address as a stream's: its host and last part, never its login or key.)
        if path.contains("://") {
            return stream_label(path);
        }
        std::path::Path::new(path)
            .file_name()
            .map_or(path.into(), |n| n.to_string_lossy().into_owned())
    })
}

impl Service {
    /// An input added: the kind of source by the keys given (`stream`, `list`, `file`,
    /// `template`, else the others), in that order.
    pub(super) fn cmd_add_input(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        if v["stream"].is_string() {
            return self.add_stream_input(c);
        }
        #[cfg(feature = "ffmpeg")]
        if v["list"].is_object() {
            return self.add_list_input(c);
        }
        #[cfg(feature = "ffmpeg")]
        if v["file"].is_string() {
            return self.add_file_input(c);
        }
        if v["template"].is_string() {
            return self.add_template_input(c);
        }
        self.add_source_input(c)
    }

    /// A stream (§S.22): SRT, RTMP (as a server too), RTSP, HLS… as an input.
    fn add_stream_input(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let url = v["stream"].as_str().unwrap_or_default().trim();
        let label = v["label"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| stream_label(url));
        let (addr, ingest) = self
            .media
            .open_stream(url, &label, &v["channels"], &v["downmix"])?;
        let i = sw
            .add_input_as(&label, Source::Network(addr), &c.uid())
            .map_err(|e| e.to_string())?;
        sw.set_downmix(i, ingest.downmix().clone());
        self.media
            .streams_in
            .lock_ok()
            .insert(i, (url.to_owned(), ingest));
        self.save_sources();
        Ok(json!({"id": i}))
    }

    /// A list (§S.18): videos and pictures one after another, as one input.
    #[cfg(feature = "ffmpeg")]
    fn add_list_input(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let label = v["label"].as_str().unwrap_or("List");
        let list = v["list"].clone();
        let opened = self
            .media
            .files
            .within(self.media.open_wait, move |files, _| {
                read_list(&list, files)
            });
        let Some(opened) = opened else {
            return self.add_waiting_input(c, label, "list");
        };
        let (made, items) = opened?;
        let (addr, made, player) = self.media.play_list(&v["list"], made, items)?;
        let i = sw
            .add_input_as(label, Source::Network(addr), &c.uid())
            .map_err(|e| e.to_string())?;
        self.media.lists.lock_ok().insert(i, (made, player));
        self.save_sources();
        Ok(json!({"id": i}))
    }

    /// A list moved on: {"id", "action": next|previous|play|pause|restart|goto, "n"}.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn cmd_list(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let i = c.id("id")?;
        let lists = self.media.lists.lock_ok();
        let (_, p) = lists.get(&i).ok_or("not a list")?;
        match v["action"].as_str().unwrap_or("") {
            "next" => p.next(),
            "previous" => p.previous(),
            "play" => p.resume(),
            "pause" => p.pause(),
            "restart" => p.restart(),
            "goto" => p.goto(v["n"].as_u64().ok_or("n: an item's place, from 0")? as usize),
            _ => return Err("action: next, previous, play, pause, restart or goto".into()),
        }
        Ok(json!({}))
    }

    /// A list's items, as a whole.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn cmd_list_items(&self, c: &Call<'_>) -> Result<Value, String> {
        let i = c.id("id")?;
        let Some(was) = self.media.lists.lock_ok().get(&i).map(|(m, _)| m.clone()) else {
            return Err("not a list".into());
        };
        // (Items sent back as the state shows them: their addresses whole again, each by its
        // `id` first. Two shown alike were told apart by their order alone: with the first
        // one removed, the second got its password.)
        let mut v = c.v.clone();
        if let Some(items) = v.get_mut("items") {
            crate::address::whole_items(items, &was["items"]);
        }
        whole_addresses(&mut v, &was)?;
        self.set_list_items(i, &v).map_err(|e| hide_in_text(&e, &v))
    }

    #[cfg(feature = "ffmpeg")]
    fn set_list_items(&self, i: u32, v: &Value) -> Result<Value, String> {
        // Resolved (library files fetched) before the lists are locked: the lock held
        // through a download froze the state and its long poll. A disk that doesn't answer is
        // waited for elsewhere.
        let given = v.clone();
        let read = self
            .media
            .files
            .within(self.media.open_wait, move |files, _| {
                read_list(&given, files)
            });
        let Some(read) = read else {
            return Ok(self.change_later(i, Change::List(v.clone())));
        };
        let read = read?;
        self.changes.now(i, || self.put_list_items(i, read))?;
        self.save_sources();
        Ok(json!({}))
    }

    /// The list `i` gets the items read. No disk is asked.
    #[cfg(feature = "ffmpeg")]
    pub(in crate::service) fn put_list_items(
        &self,
        i: u32,
        (mut new, items): ListRead,
    ) -> Result<(), String> {
        let mut lists = self.media.lists.lock_ok();
        let (made, p) = lists.get_mut(&i).ok_or("not a list")?;
        p.set_items(items)?;
        number_items(&mut new, &p.items());
        made["items"] = new["items"].take();
        Ok(())
    }

    /// A file as an input: a video or sound played, or a picture held.
    #[cfg(feature = "ffmpeg")]
    fn add_file_input(&self, c: &Call<'_>) -> Result<Value, String> {
        if MediaFiles::listens(c.v) {
            return self.add_listening_input(c);
        }
        let name = c.v["file"].as_str().unwrap_or_default().to_owned();
        let opened = self
            .media
            .files
            .within(self.media.open_wait, move |files, gone| {
                files.open_file(&name, true, gone)
            });
        match opened {
            Some(file) => self.add_open_file(c, file?),
            None => self.add_waiting_input(c, &file_label(c.v), "file"),
        }
    }

    /// An input whose files haven't opened in time (a share whose server is gone): it has
    /// its place at once, as a saved input still to be made has, says what it waits for, and
    /// is made there, on another thread, once they open. `kind`: the key it is made from.
    /// (The command waited for as long as the disk did, and its client's next ones with it.)
    fn add_waiting_input(&self, c: &Call<'_>, label: &str, kind: &str) -> Result<Value, String> {
        let mut x = json!({"uid": c.uid(), "label": label});
        x[kind] = c.v[kind].clone();
        if kind == "file" {
            x["loop"] = json!(c.v["loop"].as_bool().unwrap_or(false));
        }
        let files = &self.media.files;
        let why = match MediaFiles::opens_address(&x) || files.asks_library(&x) {
            true => NOT_ANSWERED,
            false => DISK_NOT_ANSWERED,
        };
        let id = self
            .hold_place(x, why.to_owned())
            .ok_or("the input couldn't be added (the log says why)")?;
        self.ask_retry();
        Ok(json!({"id": id, "waiting": why}))
    }

    /// A file input at an address this side listens at: it has its place at once, as a saved
    /// input still to be made has, and is made there when its sender comes. Answers once it
    /// listens; refused when it can't (its port taken). (It answered only when a sender had
    /// come, and nothing ended that wait.)
    #[cfg(feature = "ffmpeg")]
    fn add_listening_input(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let path = v["file"].as_str().unwrap_or_default();
        self.media.files.resolve(path)?;
        let label = v["label"]
            .as_str()
            .map_or_else(|| stream_label(path), str::to_owned);
        let x = json!({"uid": c.uid(), "label": label, "file": path,
            "loop": v["loop"].as_bool().unwrap_or(false)});
        let id = self
            .hold_place(x, WAITS_FOR_SENDER.to_owned())
            .ok_or("the input couldn't be added (the log says why)")?;
        self.ask_retry();
        let (asked, mut since) = (Instant::now(), None);
        while asked.elapsed() < LISTEN_WAIT {
            let error = {
                let all = self.unrestored.lock_ok();
                all.iter().find(|u| u.id == id).map(|u| u.error.clone())
            };
            match error {
                // (Its sender was there already.)
                None => break,
                Some(e) if e != WAITS_FOR_SENDER => {
                    self.unrestored.lock_ok().retain(|u| u.id != id);
                    let _ = c.sw.remove_input(id);
                    return Err(e);
                }
                Some(_) => {}
            }
            if since.is_none() && self.media.files.trying.has(&id) {
                since = Some(Instant::now());
            }
            if since.is_some_and(|s| s.elapsed() >= LISTENS_AFTER) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(json!({"id": id}))
    }

    /// As [`add_file_input`](Self::add_file_input), its `file` open.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn add_open_file(
        &self,
        c: &Call<'_>,
        file: super::super::media::OpenFile,
    ) -> Result<Value, String> {
        use super::super::media::OpenFile;
        let (sw, v) = (c.sw, c.v);
        // The name as given is what the setup keeps (a relative or library name
        // goes with the show to another machine); the file it points to is played.
        let path = v["file"].as_str().unwrap_or_default();
        let label = file_label(v);
        let looped = v["loop"].as_bool().unwrap_or(false);
        let (addr, player) = match file {
            // A picture: decoded once and held (not played as a one-frame video).
            OpenFile::Picture(frame) => {
                let source = Source::Still {
                    path: path.to_owned(),
                    frame,
                };
                let i = sw
                    .add_input_as(&label, source, &c.uid())
                    .map_err(|e| e.to_string())?;
                return Ok(json!({"id": i}));
            }
            OpenFile::Played(file) => self.media.play(*file, looped)?,
            OpenFile::Own(clip) => self.media.play_own(clip, looped),
        };
        let i = sw
            .add_input_as(&label, Source::Network(addr), &c.uid())
            .map_err(|e| e.to_string())?;
        self.media
            .players
            .lock_ok()
            .insert(i, (path.to_owned(), player));
        if v["loop"].as_bool() == Some(true) {
            self.media.looping.lock_ok().insert(i);
        }
        Ok(json!({"id": i}))
    }

    /// A media input played: {"id", "action": play|pause|seek|restart, "position"}.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn cmd_media(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let i = c.id("id")?;
        let players = self.media.players.lock_ok();
        let (_, p) = players.get(&i).ok_or("not a media input")?;
        match v["action"].as_str().unwrap_or("") {
            // (Asked for by hand: also a file marked bad.)
            "play" => {
                p.asked();
                p.resume();
            }
            "pause" => p.pause(),
            // Not past what a Duration holds (1e300 panicked with the lock held).
            "seek" => p.seek(
                Duration::try_from_secs_f64(v["position"].as_f64().unwrap_or(0.0).max(0.0))
                    .map_err(|_| "position: seconds")?,
            ),
            "restart" => {
                p.asked();
                p.seek(Duration::ZERO);
                p.resume();
            }
            _ => return Err("action: play, pause, seek or restart".into()),
        }
        Ok(json!({}))
    }

    /// A title from a template by name (a saved one, or a style built in: lower, two,
    /// caption, centre, corner, clock, count, score) with `text` in it.
    fn add_template_input(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let (title, made_label) = rules::template_title(
            v["template"].as_str().unwrap_or_default(),
            v["text"].as_str().unwrap_or(""),
            &self.saved_templates(),
        )?;
        let label = v["label"].as_str().map_or(made_label, str::to_owned);
        self.command_inner("add_input", &json!({"title": title, "label": label}))
    }

    /// Any other input: a network source, a colour, a scene, a title, a slideshow, a
    /// camera preset or a virtual shot.
    fn add_source_input(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let source = if let Some(name) = v["network"].as_str() {
            Source::Network(name.into())
        } else if let Some(c) = v["colour"].as_str() {
            Source::Colour(parse_colour(c).ok_or("colour: #rrggbb")?)
        } else if v["scene"].as_bool() == Some(true) {
            Source::Scene
        } else if v["title"].is_object() {
            Source::Title
        } else if v["slideshow"].is_object() {
            let show = v["slideshow"].clone();
            let opened = self
                .media
                .files
                .within(self.media.open_wait, move |files, _| {
                    slideshow_from_json(&show, files)
                });
            match opened {
                Some(show) => Source::Slideshow(show?),
                None => {
                    let label = v["label"].as_str().unwrap_or("Slideshow");
                    return self.add_waiting_input(c, label, "slideshow");
                }
            }
        } else if v["ptz"].is_object() {
            Source::Ptz {
                // (Out of range is an error, not another input.)
                camera: u32::try_from(
                    v["ptz"]["camera"]
                        .as_u64()
                        .ok_or("ptz camera: an input id")?,
                )
                .map_err(|_| "ptz camera: no such input")?,
                preset: v["ptz"]["preset"]
                    .as_u64()
                    .ok_or("ptz preset: 1 to 16")?
                    .min(255) as u8,
            }
        } else if v["virtual"].is_object() {
            Source::Virtual {
                input: u32::try_from(
                    v["virtual"]["input"]
                        .as_u64()
                        .ok_or("virtual input: an input id")?,
                )
                .map_err(|_| "virtual input: no such input")?,
                view: view_from_json(&v["virtual"]["view"]),
            }
        } else {
            return Err("give network (a source name or address), file (a video, sound or picture file), colour, scene: true, title or slideshow".into());
        };
        // A title's layers checked before it is added.
        let title = match &source {
            Source::Title => Some(crate::title::Title::from_json(&v["title"])?),
            _ => None,
        };
        // Its data source only from the allowed folders (§S.20).
        if let Some(d) = title.as_ref().and_then(|t| t.data.as_ref()) {
            sw.title_data_allowed(d)?;
        }
        let mut pictures = Default::default();
        if let Some(t) = &title {
            pictures = match self.read_for_title(t) {
                Some(read) => read?,
                None => {
                    let label = v["label"].as_str().unwrap_or("Title");
                    let waits = self.add_waiting_input(c, label, "title")?;
                    self.countdown_for(c);
                    return Ok(waits);
                }
            };
        } else if let Source::Slideshow(show) = &source {
            let pictures = show.pictures.iter().map(String::as_str);
            self.media.files.ask_again(pictures);
        }
        let label = v["label"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| match &source {
                Source::Network(n) => hide_password(n),
                Source::Colour(_) => v["colour"].as_str().unwrap_or("Colour").to_owned(),
                Source::Still { path, .. } => hide_password(path),
                Source::Feed => "Feed".to_owned(),
                Source::Waiting => "Input".to_owned(),
                Source::Delay { input, .. } => format!("Delay of {input}"),
                Source::Scene => "Scene".to_owned(),
                Source::Title => "Title".to_owned(),
                Source::Slideshow(_) => "Slideshow".to_owned(),
                Source::Ptz { camera, preset } => format!("{} · P{preset}", self.label_of(*camera)),
                Source::Virtual { input, .. } => format!("{} · shot", self.label_of(*input)),
            });
        let scene = matches!(source, Source::Scene);
        let kept = matches!(
            source,
            Source::Title | Source::Slideshow(_) | Source::Ptz { .. } | Source::Virtual { .. }
        );
        let i = sw
            .add_input_as(&label, source, &c.uid())
            .map_err(|e| e.to_string())?;
        if let Some(t) = title
            && let Err(e) = sw.set_title_with(i, t, pictures)
        {
            let _ = sw.remove_input(i);
            return Err(e);
        }
        if scene {
            self.save_scenes();
        }
        self.countdown_for(c);
        if kept {
            self.save_sources();
        }
        Ok(json!({"id": i}))
    }

    /// A countdown title needs its timer: five minutes, unless there is one.
    fn countdown_for(&self, c: &Call<'_>) {
        let (sw, v) = (c.sw, c.v);
        if v["title"].to_string().contains("{timer:countdown}")
            && !sw.timer_names().iter().any(|n| n == "countdown")
            && sw
                .timer(
                    "countdown",
                    TimerAction::Set(TimerMode::Down(Duration::from_secs(300))),
                )
                .is_ok()
        {
            self.save_timers();
        }
    }

    /// An input's filters, as a whole, in order (§S.17).
    pub(super) fn cmd_filters(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, id) = (c.sw, c.id("id")?);
        // (Those sent back as the state shows them: a mask's address whole again.)
        let mut v = c.v["filters"].clone();
        whole_addresses(&mut v, &Value::Array(sw.filters_to_keep(id)))?;
        let f = crate::filter::items_from_json(&v)?;
        let masks = f.iter().filter_map(|i| match &i.filter {
            crate::filter::Filter::Mask { file, .. } => Some(file.as_str()),
            _ => None,
        });
        self.media.files.ask_again(masks);
        self.set_kept("filters", id, || sw.set_filters(id, f))
            .map_err(|e| hide_in_text(&e, &v))
    }

    /// A camera's control (§S.21): {"id", "control": "network" | {"visca": ip|tcp|
    /// udp, "address", "reply_timeout_ms"} | null}.
    pub(super) fn cmd_camera(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let control = match &v["control"] {
            Value::Null => None,
            c => Some(crate::ptz::Control::from_json(c)?),
        };
        let id = c.id("id")?;
        self.set_kept("camera", id, || sw.set_camera(id, control))
    }

    /// A camera moved: {"id" (the camera or a preset input), "move": drive|zoom|
    /// stop|home|autofocus|focus|recall|store, "pan", "tilt", "speed", "preset"}.
    pub(super) fn cmd_ptz(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.ptz(c.id("id")?, crate::ptz::Move::from_json(c.v)?))
    }

    /// A virtual shot moved: {"id", "view": {"x", "y", "zoom"}, "seconds"}.
    pub(super) fn cmd_virtual_view(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        sw.virtual_view(c.id("id")?, view_from_json(&v["view"]), c.f("seconds", 0.0))?;
        self.save_sources();
        Ok(json!({}))
    }

    /// A slideshow moved on: {"id", "action": next|previous|play|pause|goto, "n"}.
    pub(super) fn cmd_slideshow(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let action = match v["action"].as_str().unwrap_or("") {
            "next" => SlideAction::Next,
            "previous" => SlideAction::Previous,
            "play" => SlideAction::Play,
            "pause" => SlideAction::Pause,
            "goto" => {
                SlideAction::Goto(v["n"].as_u64().ok_or("n: a picture's place, from 0")? as usize)
            }
            _ => return Err("action: next, previous, play, pause or goto".into()),
        };
        let id = c.id("id")?;
        // By hand: its pictures marked bad are tried anew.
        #[cfg(feature = "ffmpeg")]
        if matches!(action, SlideAction::Play | SlideAction::Goto(_))
            && self.media.files.clips.any_bad()
        {
            let st = sw.state_to_keep();
            let mut inputs = st["inputs"].as_array().into_iter().flatten();
            if let Some(i) = inputs.find(|i| i["id"] == id) {
                let (_, pictures) = MediaFiles::names_in(&i["source"]);
                self.media.files.ask_again(pictures);
            }
        }
        done(sw.slideshow(id, action))
    }

    /// The slideshow or list on program, else on preview, else the first, moved on:
    /// {"action": next|previous|play|pause|goto (|restart, a list's), "n"}.
    pub(super) fn cmd_slide(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        #[cfg(feature = "ffmpeg")]
        let lists: Vec<u32> = self.media.lists.lock_ok().keys().copied().collect();
        #[cfg(not(feature = "ffmpeg"))]
        let lists: Vec<u32> = Vec::new();
        let (id, list) = rules::pick_slides(&sw.state(), &lists).ok_or("no slideshow or list")?;
        let mut body = v.clone();
        body["id"] = json!(id);
        let cmd = if list { "list" } else { "slideshow" };
        self.command_inner(cmd, &body)?;
        Ok(json!({"id": id, "kind": cmd}))
    }

    /// An input kept receiving while not in use (§S.3).
    pub(super) fn cmd_keep_active(&self, c: &Call<'_>) -> Result<Value, String> {
        let (id, on) = (c.id("id")?, c.v["on"].as_bool().unwrap_or(true));
        self.set_kept("keep_active", id, || c.sw.keep_active(id, on))
    }

    /// An input removed, with its player, list or stream.
    pub(super) fn cmd_remove_input(&self, c: &Call<'_>) -> Result<Value, String> {
        let sw = c.sw;
        let i = c.id("id")?;
        // (One still to be made: first, so a try under way knows it is gone.)
        self.unrestored.lock_ok().retain(|u| u.id != i);
        self.changes.forget(i);
        let r = sw.remove_input(i);
        // Taken out, then dropped with no lock held: a stream input's drop joins
        // its supervisor, and every client's state waited on the lock meanwhile.
        #[cfg(feature = "ffmpeg")]
        let gone = (
            self.media.players.lock_ok().remove(&i),
            self.media.looping.lock_ok().remove(&i),
            self.media.lists.lock_ok().remove(&i),
        );
        let stream = self.media.streams_in.lock_ok().remove(&i);
        // (Saved first: a player takes a moment to stop.)
        self.save_scenes();
        self.save_sources();
        #[cfg(feature = "ffmpeg")]
        let_go(gone, sw.alive(), PLAYER_END_WAIT);
        drop(stream);
        done(r)
    }

    /// An input's label.
    pub(super) fn cmd_rename_input(&self, c: &Call<'_>) -> Result<Value, String> {
        let r =
            c.sw.rename_input(c.id("id")?, c.v["label"].as_str().unwrap_or(""));
        self.save_scenes();
        self.save_sources();
        done(r)
    }

    /// An input's delays: {"id", "picture_ms": 0 to 2000, "sound_ms": −500 to 2000}; one
    /// not given stays as it is.
    pub(super) fn cmd_input_delay(&self, c: &Call<'_>) -> Result<Value, String> {
        let id = c.id("id")?;
        let (picture, sound) = c.sw.input_delays_now(id)?;
        let ms = |k: &str, now: i64, least: i64, most: i64| match &c.v[k] {
            Value::Null => Ok(now),
            v => v
                .as_i64()
                .map(|x| x.clamp(least, most))
                .ok_or(format!("{k}: {least} to {most}")),
        };
        if c.v["picture_ms"].is_null() && c.v["sound_ms"].is_null() {
            return Err("picture_ms (0 to 2000) or sound_ms (-500 to 2000)".into());
        }
        let picture = ms("picture_ms", i64::from(picture), 0, 2000)? as u32;
        let sound = ms("sound_ms", i64::from(sound), -500, 2000)? as i32;
        self.set_kept("delay", id, || c.sw.input_delays(id, picture, sound))
    }

    /// Whether an input's pictures are deinterlaced: {"id", "deinterlace": "auto" | "off" |
    /// "on", "order": "auto" | "top" | "bottom"}; one not given stays as it is.
    pub(super) fn cmd_input_fields(&self, c: &Call<'_>) -> Result<Value, String> {
        let id = c.id("id")?;
        let mut f = c.sw.input_fields_now(id)?;
        let (how, order) = (&c.v["deinterlace"], &c.v["order"]);
        if how.is_null() && order.is_null() {
            return Err("deinterlace (auto, off or on) or order (auto, top or bottom)".into());
        }
        if !how.is_null() {
            f.deinterlace = how
                .as_str()
                .and_then(crate::Deinterlace::from_name)
                .ok_or("deinterlace: auto, off or on")?;
        }
        if !order.is_null() {
            f.order = order
                .as_str()
                .and_then(crate::FieldOrder::from_name)
                .ok_or("order: auto, top or bottom")?;
        }
        self.set_kept("fields", id, || c.sw.input_fields(id, f))
    }
}

#[cfg(all(test, feature = "ffmpeg"))]
mod tests {
    use super::*;

    /// A player that ends only when its file answers.
    struct Hangs(std::sync::mpsc::Receiver<()>);

    impl Drop for Hangs {
        fn drop(&mut self) {
            let _ = self.0.recv();
        }
    }

    /// One whose file doesn't answer isn't waited for past the limit; the engine hasn't
    /// ended until it has.
    #[test]
    fn a_player_that_hangs_isnt_waited_for() {
        let (answer, waits) = std::sync::mpsc::channel();
        let alive = crate::engine::Alive::default();
        let end = alive.end();
        let begun = std::time::Instant::now();
        let_go(Hangs(waits), alive, Duration::from_millis(50));
        assert!(begun.elapsed() >= Duration::from_millis(50));
        assert!(!end.ended(), "it still ends");
        drop(answer);
        assert!(end.wait(Duration::from_secs(20)));
    }
}
