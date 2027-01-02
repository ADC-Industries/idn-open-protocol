//! The service's commands (§D.8.3) run: feed, settings, identify, label, test pattern,
//! restart, the network API's switch.

use super::*;
use idn_display_proto::proto::Fallback;

impl Service {
    /// Runs a typed command for `by`.
    pub fn run_by(&self, c: Command, by: &str) -> Result<Value, Refusal> {
        if matches!(
            c,
            Command::Feed { .. }
                | Command::Settings { .. }
                | Command::Forget { .. }
                | Command::Label { .. }
        ) {
            self.screens_known()?;
        }
        // (The TV answers in up to a second: asked outside the lock.)
        if let Command::Tv {
            screen,
            power,
            input,
            volume,
            steps,
            mute,
        } = &c
        {
            let done = self.tv_command(screen, *power, *input, *volume, *steps, *mute);
            return done.map_err(Refusal::from);
        }
        // A fallback's files looked for outside the lock too (a media folder on a share that
        // stopped answering held up every other command and the state).
        if let Command::Settings {
            screen,
            fallback: Some(f),
            ..
        } = &c
        {
            self.resolve(&self.inner.lock_ok(), screen)?;
            self.fallback_there(f)?;
        }
        let mut g = self.inner.lock_ok();
        match c {
            Command::Feed { screen, source } => {
                let name = self.resolve(&g, &screen)?;
                let source = source.trim().to_owned();
                if source.len() > 256 || source.chars().any(char::is_control) {
                    return Err("source: a name (HOST (name)) or address:port".into());
                }
                let old = g.saved.get(&name).cloned();
                // (An entry made only for a change: the same value again added an empty
                // one for a screen that had none.)
                if old.as_ref().map_or("", |o| o.feed.as_str()) != source {
                    let e = g.saved.entry(name.clone()).or_default();
                    e.feed = source.clone();
                    e.feed_by = if by.is_empty() {
                        "local".into()
                    } else {
                        by.to_owned()
                    };
                    e.feed_at = idn_common::epoch::secs();
                    self.save_or_undo(&mut g, &name, old)?;
                    // A new feed: a screen waiting to be started again starts at once.
                    g.came_up(&name);
                    // An ended process's status was the old feed's: the new feed's first
                    // picture is `playing`, not `recovered`.
                    g.last.remove(&name);
                    g.list_soon();
                    self.bump(&mut g);
                } else if let Some(r) = g.running.get_mut(&name) {
                    // The same feed again: sent again, so a screen that gave up (its
                    // reconnect cap) tries again.
                    r.sent_feed = None;
                }
                Ok(json!({"screen": name, "feed": source}))
            }
            Command::Settings {
                screen,
                rotation,
                overscan,
                fit,
                audio,
                fallback,
                wall,
                mode,
                idle,
                cec,
                decode_limit,
                genlock,
            } => {
                let name = self.resolve(&g, &screen)?;
                let mut s = g
                    .saved
                    .get(&name)
                    .map(|x| x.settings.clone())
                    .unwrap_or_default();
                if let Some(r) = rotation {
                    s.view.rotation = r;
                }
                if let Some(o) = overscan {
                    s.view.overscan = o;
                }
                if let Some(f) = fit {
                    s.view.fit = f;
                }
                if let Some(a) = audio {
                    s.audio = a;
                }
                if let Some(f) = fallback {
                    s.fallback = f;
                }
                if let Some(w) = wall {
                    s.view.wall = w;
                }
                if let Some(m) = mode {
                    // One the screen offers (when it says which).
                    if let Some(m) = &m
                        && let Some(listed) = g.screens.iter().find(|x| x.name == name)
                        && !listed.modes.is_empty()
                        && !listed
                            .modes
                            .iter()
                            .any(|x| x.width == m.width && x.height == m.height)
                    {
                        return Err(format!(
                            "mode: {name} offers no {}×{} (see its modes)",
                            m.width, m.height
                        )
                        .into());
                    }
                    s.mode = m;
                }
                if let Some(i) = idle {
                    s.idle = i;
                }
                if let Some(c) = cec {
                    let c = c.trim();
                    s.cec = if c == "auto" { "" } else { c }.to_owned();
                }
                if let Some(d) = decode_limit {
                    s.decode_limit = d.trim().to_ascii_lowercase();
                }
                if let Some(l) = genlock {
                    s.genlock = l;
                }
                s.check()?;
                let old = g.saved.get(&name).cloned();
                // (An entry made only for a change, as for the feed.)
                if old.as_ref().map(|o| o.settings.clone()).unwrap_or_default() != s {
                    g.saved.entry(name.clone()).or_default().settings = s.clone();
                    self.save_or_undo(&mut g, &name, old)?;
                    // New settings: a screen waiting to be started again starts at once.
                    g.came_up(&name);
                    g.list_soon();
                    self.bump(&mut g);
                }
                Ok(json!({"screen": name, "settings": s}))
            }
            Command::Identify { screen, seconds } => {
                let secs = seconds.unwrap_or(5.0);
                if !(0.5..=600.0).contains(&secs) {
                    return Err("seconds: 0.5 to 600".into());
                }
                // (The screens listed again soon: one plugged in since shows up.)
                g.list_soon();
                let names: Vec<String> = match &screen {
                    ScreenRef::Name(s) if s == "all" => {
                        g.screens.iter().map(|s| s.name.clone()).collect()
                    }
                    r => vec![self.resolve(&g, r)?],
                };
                let until = Instant::now() + Duration::from_secs_f64(secs);
                for n in &names {
                    g.identify.insert(n.clone(), (until, secs));
                    let lines = self.identify_lines(&g, n);
                    // A screen already showing: at once (else when its process is up).
                    if let Some(r) = g.running.get_mut(n)
                        && r.ready.is_some()
                    {
                        let _ = r.link.send(&ToChild::Identify {
                            lines,
                            seconds: secs,
                        });
                    }
                }
                self.bump(&mut g);
                Ok(json!({"screens": names}))
            }
            Command::Forget { screen } => {
                let name = self.resolve(&g, &screen)?;
                let old = g.saved.remove(&name);
                if old.is_some() {
                    self.save_or_undo(&mut g, &name, old)?;
                    self.bump(&mut g);
                }
                Ok(json!({"screen": name}))
            }
            Command::Label { screen, label } => {
                let name = self.resolve(&g, &screen)?;
                let label = label.trim().to_owned();
                if label.chars().count() > 60 || label.chars().any(char::is_control) {
                    return Err("label: at most 60 characters".into());
                }
                let old = g.saved.get(&name).cloned();
                // (An entry made only for a change, as for the feed.)
                if old.as_ref().map_or("", |o| o.label.as_str()) != label {
                    g.saved.entry(name.clone()).or_default().label = label.clone();
                    self.save_or_undo(&mut g, &name, old)?;
                    self.bump(&mut g);
                }
                Ok(json!({"screen": name, "label": label}))
            }
            Command::TestPattern {
                screen,
                on,
                seconds,
            } => {
                if let Some(s) = seconds
                    && !(1.0..=3600.0).contains(&s)
                {
                    return Err("seconds: 1 to 3600 (none: until turned off)".into());
                }
                // (The screens listed again soon: one plugged in since shows up.)
                g.list_soon();
                let names: Vec<String> = match &screen {
                    ScreenRef::Name(s) if s == "all" => {
                        g.screens.iter().map(|s| s.name.clone()).collect()
                    }
                    r => vec![self.resolve(&g, r)?],
                };
                for n in &names {
                    if on {
                        let until = seconds.map(|s| Instant::now() + Duration::from_secs_f64(s));
                        g.test.insert(n.clone(), until);
                    } else {
                        g.test.remove(n);
                    }
                }
                self.bump(&mut g);
                Ok(json!({"screens": names, "on": on}))
            }
            Command::Restart { screen } => {
                let name = self.resolve(&g, &screen)?;
                // Its process ended; started again at the next look (its feed and
                // settings sent to the new one).
                // (Its last status kept, as for a process that ended: a feed lost before is
                // `recovered` once the new process plays it.)
                let was = match g.running.remove(&name) {
                    Some(r) => {
                        if let Some(st) = r.status {
                            g.last.insert(name.clone(), st);
                        }
                        true
                    }
                    None => false,
                };
                g.came_up(&name);
                self.event(&mut g, "restarted", &name, json!({"was_running": was}));
                self.bump(&mut g);
                Ok(json!({"screen": name, "was_running": was}))
            }
            Command::Lan { on } => {
                self.own_known(&mut g)?;
                if g.lan_off == !on {
                    return Ok(json!({"on": on}));
                }
                let body =
                    serde_json::to_vec_pretty(&ServiceFile { lan_off: !on }).unwrap_or_default();
                // Not saved: not changed, and said (answered OK, and back
                // as it was after a restart).
                if let Err(e) = idn_common::fsutil::write(self.dir.join(SERVICE_FILE), body) {
                    let e = format!("{}: {e}", self.dir.join(SERVICE_FILE).display());
                    eprintln!("idn-display: {e}");
                    return Err(e.into());
                }
                g.lan_off = !on;
                g.own_lost = None;
                self.bump(&mut g);
                Ok(json!({"on": on}))
            }
            Command::Tv { .. } => unreachable!("run above, outside the lock"),
        }
    }

    /// Whether a fallback given is one a screen can show: its values, and its files where
    /// they may be. (A saved one isn't looked at again: a logo gone since doesn't block a
    /// rotation. Looks at the disk: never with `inner` held.)
    fn fallback_there(&self, f: &Fallback) -> Result<(), String> {
        f.check()?;
        if !f.logo.trim().is_empty() {
            let p = self.files.allowed(&f.logo)?;
            if !p.is_file() || !crate::is_picture(&p) {
                return Err(format!(
                    "fallback: logo {}: a PNG or JPEG file",
                    p.display()
                ));
            }
        }
        if f.show == Show::Slideshow || !f.slideshow.trim().is_empty() {
            let p = self.files.allowed(&f.slideshow)?;
            if !p.is_dir() {
                return Err(format!("fallback: slideshow {}: a folder", p.display()));
            }
        }
        Ok(())
    }

    /// A screen's number (from 1, as listed) and name, for identify.
    pub(super) fn identify_lines(&self, g: &Inner, name: &str) -> Vec<String> {
        let n = g
            .screens
            .iter()
            .position(|s| s.name == name)
            .map_or("?".to_owned(), |k| (k + 1).to_string());
        let label = g
            .saved
            .get(name)
            .map(|s| s.label.clone())
            .unwrap_or_default();
        let mut lines = vec![n];
        if label.is_empty() {
            lines.push(name.to_owned());
        } else {
            lines.push(label);
            lines.push(name.to_owned());
        }
        // The machine and its addresses: which box this is, from across the room.
        let ips: Vec<String> = idn_open_protocol::discovery::ifaces::ipv4_multicast_interfaces()
            .into_iter()
            .filter(|i| !i.loopback)
            .map(|i| i.addr.to_string())
            .take(3)
            .collect();
        lines.push(if ips.is_empty() {
            idn_open_protocol::discovery::hostname()
        } else {
            format!(
                "{} {}",
                idn_open_protocol::discovery::hostname(),
                ips.join(" ")
            )
        });
        let saved = g.saved.get(name);
        let feed = saved.map(|s| s.feed.clone()).unwrap_or_default();
        // A wall's tile: its place and the wall's group, for whoever mounts and cables
        // the screens ("Wall R1 C2 of 2×3 · wall:BOOTH").
        if let Some(w) = saved.and_then(|s| s.settings.view.wall.as_ref()) {
            lines.push(format!(
                "Wall R{} C{} of {}×{} · {}",
                w.row + 1,
                w.col + 1,
                w.rows,
                w.cols,
                idn_display_proto::view::sync_group(w, &feed)
            ));
        }
        if !feed.is_empty() {
            lines.push(feed);
        }
        lines
    }
}
