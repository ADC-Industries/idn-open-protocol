//! The switcher's API for titles, their data, timers, slideshows and triggers.

use super::*;

impl Switcher {
    /// Whether a title's data source may be read here ([`crate::data::Source::check`]
    /// under [`SwitcherConfig::data_access`]): for an API client setting one. A source
    /// restored from before is held to the same rules when read.
    pub fn title_data_allowed(&self, src: &crate::data::Source) -> Result<(), String> {
        src.check(&self.shared.data_access())
    }

    /// Whether [`set_title_with`](Self::set_title_with) would take `title` with the
    /// `pictures` read for it: its size, and its other pictures read (they are kept for it).
    pub(crate) fn check_title(
        &self,
        title: &crate::title::Title,
        pictures: &TitlePictures,
    ) -> Result<(), String> {
        if title.layers.len() > crate::title::MAX_LAYERS {
            return Err(format!("at most {} layers", crate::title::MAX_LAYERS));
        }
        if title.fields.len() > crate::title::MAX_FIELDS {
            return Err(format!("at most {} fields", crate::title::MAX_FIELDS));
        }
        read_title_pictures(&self.shared, title, pictures)
    }

    /// The pictures of `title` that aren't read yet: [`set_title_with`](Self::set_title_with)
    /// without them reads them itself.
    pub(crate) fn title_pictures_unread(&self, title: &crate::title::Title) -> Vec<String> {
        let read = self.shared.titling.title_pictures.lock_ok();
        let names = title.pictures().into_iter();
        names
            .filter(|n| !read.contains_key(*n))
            .map(str::to_owned)
            .collect()
    }

    /// Sets a title's layers (§S.16), as a whole, and draws it (at the program's size; on a
    /// mix of another shape it is fitted like any input). The first title loads the fonts,
    /// which can take a moment on a machine with many.
    pub fn set_title(&self, id: u32, title: crate::title::Title) -> Result<(), String> {
        self.set_title_with(id, title, TitlePictures::new())
    }

    /// [`set_title`](Self::set_title) with `pictures` read for it already: none of those is
    /// read here.
    pub(crate) fn set_title_with(
        &self,
        id: u32,
        title: crate::title::Title,
        pictures: TitlePictures,
    ) -> Result<(), String> {
        let slot = self.slot(id)?;
        if !matches!(slot.source(), Source::Title) {
            return Err(format!("input {id} is not a title"));
        }
        if title.layers.len() > crate::title::MAX_LAYERS {
            return Err(format!("at most {} layers", crate::title::MAX_LAYERS));
        }
        if title.fields.len() > crate::title::MAX_FIELDS {
            return Err(format!("at most {} fields", crate::title::MAX_FIELDS));
        }
        let sh = &self.shared;
        // (Before any lock is held for it: a disk may take its time.)
        read_title_pictures(sh, &title, &pictures)?;
        // The data run replaced (`Some`: what was there), put back if the title is refused.
        let replaced = {
            // A new source is read soon; the same one keeps its rows and place.
            let mut data = sh.titling.title_data.lock_ok();
            match &title.data {
                Some(src) if data.get(&id).is_some_and(|d| &d.source == src) => None,
                Some(src) => Some(data.insert(
                    id,
                    DataRun {
                        source: src.clone(),
                        rows: Vec::new(),
                        row: 0,
                        advancing: true,
                        error: None,
                        read_at: None,
                        asked: false,
                        moved_at: Instant::now(),
                    },
                )),
                None => Some(data.remove(&id)),
            }
        };
        // One title's change at a time from here to letting go of unused pictures: one
        // can't drop a picture another has read for its drawing.
        let setting = sh.titling.title_set.lock_ok();
        {
            let mut read = sh.titling.title_pictures.lock_ok();
            for (file, p) in pictures {
                read.entry(file).or_insert(p);
            }
        }
        // Shown and put in its place together: a drawing of the old one that lands later
        // isn't shown.
        let drawn = match render_title(sh, &slot, &title) {
            Ok(d) => d,
            Err(e) => {
                // Refused (a picture that can't be read): the title on air keeps its data
                if let Some(old) = replaced {
                    let mut data = sh.titling.title_data.lock_ok();
                    match old {
                        Some(d) => {
                            data.insert(id, d);
                        }
                        None => {
                            data.remove(&id);
                        }
                    }
                }
                return Err(e);
            }
        };
        show_title(sh, &slot, drawn, |titles| {
            titles.insert(id, title);
            true
        });
        // Pictures no title shows any more are let go.
        let used: std::collections::BTreeSet<String> = sh
            .titling
            .titles
            .lock_ok()
            .values()
            .flat_map(|t| t.pictures().into_iter().map(str::to_owned))
            .collect();
        sh.titling
            .title_pictures
            .lock_ok()
            .retain(|p, _| used.contains(p));
        drop(setting);
        self.edit(|_| Ok(()))
    }

    /// Title `id` as it is kept, its addresses whole (`Null`: not a title). Never for a
    /// client.
    pub(crate) fn title_to_keep(&self, id: u32) -> serde_json::Value {
        let titles = self.shared.titling.titles.lock_ok();
        titles
            .get(&id)
            .map_or(serde_json::Value::Null, crate::title::Title::to_json)
    }

    /// Changes some of a title's fields (§S.19) — a name, a score — and draws it again;
    /// the others keep their values.
    pub fn set_title_fields(
        &self,
        id: u32,
        fields: BTreeMap<String, String>,
    ) -> Result<(), String> {
        self.change_title_fields(id, |f| f.extend(fields.clone()))
    }

    /// Adds `by` to a title's numeric field (a score; a field that isn't a number counts
    /// from 0): its new value.
    pub fn add_title_field(&self, id: u32, name: &str, by: f64) -> Result<String, String> {
        self.change_title_fields(id, |f| {
            let now = f
                .get(name)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(0.0);
            let v = now + by;
            let text = if v.fract() == 0.0 && v.abs() < 1e15 {
                format!("{}", v as i64)
            } else {
                format!("{}", (v * 1000.0).round() / 1000.0)
            };
            f.insert(name.to_owned(), text.clone());
            text
        })
    }

    /// Changes a title's fields with `change` and draws it: read, changed, drawn, and put
    /// back only if the title is still the one read, else done again from the new one. Two
    /// changes at once both count, and new layers set meanwhile are kept.
    fn change_title_fields<T>(
        &self,
        id: u32,
        change: impl Fn(&mut BTreeMap<String, String>) -> T,
    ) -> Result<T, String> {
        let slot = self.slot(id)?;
        let sh = &self.shared;
        loop {
            let was = sh
                .titling
                .titles
                .lock_ok()
                .get(&id)
                .cloned()
                .ok_or_else(|| format!("input {id} is not a title"))?;
            let mut title = was.clone();
            let out = change(&mut title.fields);
            if title.fields.len() > crate::title::MAX_FIELDS {
                return Err(format!("at most {} fields", crate::title::MAX_FIELDS));
            }
            let drawn = render_title(sh, &slot, &title)?;
            let put = show_title(sh, &slot, drawn, |titles| {
                let same = titles.get(&id) == Some(&was);
                if same {
                    titles.insert(id, title);
                }
                same
            });
            if put {
                self.edit(|_| Ok(()))?;
                return Ok(out);
            }
        }
    }

    /// Moves a title's data on a row (§S.20): next, previous, a row (from 0); play and pause
    /// its moving on by itself. Reading it again: [`Switcher::title_data_read`].
    pub fn title_row(&self, id: u32, action: SlideAction) -> Result<(), String> {
        {
            let mut data = self.shared.titling.title_data.lock_ok();
            let d = data
                .get_mut(&id)
                .ok_or_else(|| format!("input {id} is not a title with data"))?;
            let n = d.rows.len().max(1);
            match action {
                SlideAction::Next => d.row = (d.row + 1) % n,
                SlideAction::Previous => d.row = (d.row + n - 1) % n,
                SlideAction::Goto(i) if i < d.rows.len() => d.row = i,
                SlideAction::Goto(_) => return Err(format!("row: 0 to {}", n - 1)),
                SlideAction::Play => d.advancing = true,
                SlideAction::Pause => d.advancing = false,
            }
            d.moved_at = Instant::now();
        }
        redraw_title(&self.shared, id);
        self.edit(|_| Ok(()))
    }

    /// Reads a title's data again now (it is read every `every` seconds anyway).
    pub fn title_data_read(&self, id: u32) -> Result<(), String> {
        let mut data = self.shared.titling.title_data.lock_ok();
        let d = data
            .get_mut(&id)
            .ok_or_else(|| format!("input {id} is not a title with data"))?;
        (d.read_at, d.asked) = (None, true);
        Ok(())
    }

    /// The font families titles can use (loading the fonts if they aren't yet).
    pub fn font_families(&self) -> Vec<String> {
        let mut fonts = self.shared.titling.fonts.lock_ok();
        fonts
            .get_or_insert_with(crate::title::Fonts::new)
            .families()
    }

    /// Makes, starts, stops, resets or removes a timer (§S.19), shown in titles as
    /// `{timer:NAME}`. A timer reaching its end fires `TriggerEvent::TimerEnd`.
    pub fn timer(&self, name: &str, action: TimerAction) -> Result<(), String> {
        if name.is_empty() || name.len() > 64 || name.contains(['{', '}', ':']) {
            return Err("a timer's name: 1–64 characters, no braces or colons".into());
        }
        let mut timers = self.shared.titling.timers.lock_ok();
        match action {
            TimerAction::Set(mode) => {
                if timers.len() >= 32 && !timers.contains_key(name) {
                    return Err("at most 32 timers".into());
                }
                timers.insert(
                    name.to_owned(),
                    Timer {
                        mode,
                        since: None,
                        banked: Duration::ZERO,
                        ended: false,
                    },
                );
            }
            TimerAction::Remove => {
                timers.remove(name).ok_or("no such timer")?;
            }
            a => {
                let t = timers.get_mut(name).ok_or("no such timer")?;
                match a {
                    TimerAction::Start => {
                        t.since.get_or_insert_with(Instant::now);
                    }
                    TimerAction::Stop => {
                        t.banked = t.elapsed();
                        t.since = None;
                    }
                    _ => {
                        t.banked = Duration::ZERO;
                        t.since = None;
                        t.ended = false;
                    }
                }
            }
        }
        drop(timers);
        self.edit(|_| Ok(()))
    }

    /// Moves a slideshow input on: next, previous, a picture, play or pause.
    pub fn slideshow(&self, id: u32, action: SlideAction) -> Result<(), String> {
        slide(&self.shared, id, action)?;
        self.edit(|_| Ok(()))
    }

    /// The data feeds on the network (IDN Data's text-only sources, R.22), for a title's
    /// data. Needs the machine's Node.
    pub fn data_feeds(&self) -> Vec<String> {
        self.shared.sources.text_sources.lock_ok().clone()
    }

    /// Replaces the automatic triggers (vMix-style): actions run on events such as an input
    /// going on air or a transition finishing. Internal actions only — no shell. See
    /// [`Trigger`].
    pub fn set_triggers(&self, triggers: Vec<Trigger>) {
        let mut s = self.shared.state.lock_ok();
        s.triggers = triggers;
        bump(&mut s, &self.shared.changed);
    }
}
