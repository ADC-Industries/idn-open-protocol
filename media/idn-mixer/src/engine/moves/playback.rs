//! Moves played back: read for a recording, followed with the soundcheck, and in exports.

use super::*;

/// The desk's own settings now: while an export plays its moves on the desk, those it is
/// given back at the end.
pub(in crate::engine) fn own_settings(sh: &Shared) -> Arc<Settings> {
    let own = || sh.moves.own.lock_ok().clone();
    own().unwrap_or_else(|| {
        let now = sh.desk.lock_ok().settings_arc();
        // (An export may have begun its moves since.)
        own().unwrap_or(now)
    })
}

/// Moves applied to the desk as any change is (gains ramp as for a hand's), not taken
/// for new moves; the plugins brought in line when they touch an insert.
pub(super) fn replay(sh: &Shared, patches: &[Value]) -> Result<(), String> {
    if patches.is_empty() {
        return Ok(());
    }
    let inserts = patches
        .iter()
        .flat_map(mv::leaves)
        .any(|(k, _)| k.iter().any(|x| x == "inserts"));
    REPLAYING.with(|r| r.set(true));
    let done = change_settings(sh, false, |s| mv::apply_to(s, patches));
    REPLAYING.with(|r| r.set(false));
    done?;
    if inserts {
        sync_plugins(sh, false);
    }
    sh.version.bump();
    Ok(())
}

/// The desk set as the moves have it at sample `at`, on the leaves they set (the others
/// stay as they are), but those left to the hand.
pub(super) fn set_whole(sh: &Shared, p: &Player, at: u64, ignore: &[Select]) -> Result<(), String> {
    let target = p.at(at);
    let now = sh.desk.lock_ok().settings_arc();
    let now = mv::value_of(&now)?;
    let keep = |k: &[String]| p.automated(k) && mv::replayable(k) && !mv::ignored(ignore, k);
    match mv::toward(&now, &target, keep) {
        Some(patch) => replay(sh, &[patch]),
        None => Ok(()),
    }
}

/// The moves after sample `after` up to `upto`, but those left to the hand (and those
/// `hold` says).
pub(super) fn due(
    p: &Player,
    after: u64,
    upto: u64,
    ignore: &[Select],
    hold: impl Fn(&[String], u64) -> bool,
) -> Vec<Value> {
    p.due(after, upto)
        .iter()
        .filter_map(|m| {
            mv::filter(&m.set, |k| {
                mv::replayable(k) && !mv::ignored(ignore, k) && !hold(k, m.at)
            })
        })
        .collect()
}

/// The recording in `dir`'s moves for playback: `None` when it has none. Its base: its
/// `desk.json`, else the desk's settings as it was loaded (else now). Read through the
/// edit list `list` (§M.37) on what is recorded, when given; else as recorded.
pub(super) fn load_player(
    sh: &Shared,
    dir: &Path,
    list: Option<(&EditList, &Lengths)>,
) -> Result<Option<Player>, String> {
    let recorded = Log::load(dir, sh.rate).map_err(|e| format!("{}: {e}", mv::FILE))?;
    let open = sh.moves.version.lock_ok().clone();
    let version = match open {
        Some((n, _)) => match version_found(sh, dir, &n) {
            Some(s) => Version::load(places(sh, dir).dir(s), &n, sh.rate)
                .map_err(|e| format!("mix version {n}: {e}"))?,
            None => None,
        },
        None => None,
    };
    if recorded.is_none() && version.is_none() {
        return Ok(None);
    }
    let mut log = recorded.unwrap_or_else(|| Log::new(sh.rate));
    if log.rate != sh.rate && log.rate > 0 {
        let (from, to) = (u128::from(log.rate), u128::from(sh.rate));
        for m in &mut log.moves {
            m.at = u64::try_from(u128::from(m.at) * to / from).unwrap_or(u64::MAX);
        }
        log.rate = sh.rate;
    }
    let file = log.base_file().to_owned();
    let base = match idn_common::fsutil::read_capped(&dir.join(&file), BASE_MAX) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{file}: {e}"))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let kept = sh.moves.fallback.lock_ok().clone();
            match kept.filter(|(d, _)| d == dir) {
                Some((_, v)) => v,
                None => mv::value_of(&own_settings(sh))?,
            }
        }
        Err(e) => return Err(format!("{file}: {e}")),
    };
    // Through an edit list (§M.37) the moves are placed on its timeline: the recorded
    // ones through its lanes; a version made with that list open is on the timeline
    // already, any other is read through the lanes as the recorded moves are.
    let warp = crate::record::edit::warp::warp;
    let log = match (version.map(|v| v.at_rate(sh.rate)), list) {
        (Some(v), Some((l, g))) if v.edit.as_deref() == Some(l.edit.as_str()) => {
            v.over(&base, &warp(&base, &log, l, g))
        }
        (Some(v), Some((l, g))) => warp(&base, &v.over(&base, &log), l, g),
        (Some(v), None) => v.over(&base, &log),
        (None, Some((l, g))) => warp(&base, &log, l, g),
        (None, None) => log,
    };
    Ok(Some(Player::new(base, &log)))
}

/// The recording in `dir`'s moves for the playback: through the edit list open on it.
pub(super) fn load_playing(sh: &Shared, dir: &Path) -> Result<Option<Player>, String> {
    let list = super::edit::open_on_dir(sh, dir);
    load_player(sh, dir, list.as_ref().map(|(l, g)| (l, g)))
}

/// The moves played back are read again (an edit list changed where they fall).
pub(in crate::engine) fn placed_again(sh: &Shared) {
    sh.moves.generation.fetch_add(1, Ordering::AcqRel);
}

/// The size of the recorded moves' file in `dir` (0: none).
pub(super) fn recorded_size(dir: &Path) -> u64 {
    std::fs::metadata(dir.join(mv::FILE)).map_or(0, |m| m.len())
}

/// `moves_failed` for `recording`.
pub(super) fn failed(events: &idn_web::problems::Events, recording: &str, e: &str) {
    events.emit(
        "moves_failed",
        "warning",
        &format!("Mix moves of {recording}: {e}"),
        json!({"recording": recording, "error": e}),
    );
}

/// The folder's name, as the recordings list it.
pub(super) fn name_of(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The playback's place.
#[derive(Default)]
pub(super) struct Follow {
    /// The recording loaded, its moves' generation and its moves.
    pub(super) loaded: Option<(PathBuf, u64, Option<Player>)>,
    /// The sample the desk was last brought to (`None`: set it whole next).
    pub(super) last: Option<u64>,
    /// A failure said since the load.
    pub(super) said: bool,
    /// The recorded moves' file: when it was last looked at, and its size then.
    pub(super) grown: Option<(Instant, u64)>,
}

/// The playback's thread: follows the soundcheck's place until the desk goes.
pub(super) fn follow(weak: &Weak<Shared>) {
    let mut f = Follow::default();
    loop {
        {
            let Some(sh) = weak.upgrade() else {
                return;
            };
            if sh.moves.stop.load(Ordering::Acquire) || sh.stop.load(Ordering::Relaxed) {
                return;
            }
            follow_once(&sh, &mut f);
        }
        std::thread::sleep(FOLLOW_EVERY);
    }
}

/// One look at the soundcheck: the moves come due since the last applied; after a
/// locate, a loop's turn or a jump, the desk set whole as they have it there.
pub(super) fn follow_once(sh: &Shared, f: &mut Follow) {
    let m = &sh.moves;
    let Some((name, dir)) = m.source.lock_ok().clone() else {
        f.loaded = None;
        m.loaded.store(0, Ordering::Relaxed);
        return;
    };
    let generation = m.generation.load(Ordering::Acquire);
    if f.loaded
        .as_ref()
        .is_none_or(|(d, g, _)| *d != dir || *g != generation)
    {
        f.said = false;
        let player = load_playing(sh, &dir).unwrap_or_else(|e| {
            failed(&sh.events, &name, &e);
            f.said = true;
            None
        });
        m.loaded.store(
            player.as_ref().map_or(0, |p| p.len() as u64),
            Ordering::Relaxed,
        );
        f.grown = Some((Instant::now(), recorded_size(&dir)));
        f.loaded = Some((dir, generation, player));
        f.last = None;
        sh.version.bump();
    } else if f.grown.is_none_or(|(t, _)| t.elapsed() >= GROWN_EVERY) {
        // A recording still being made: its recorded moves read again as they grow. The
        // place stays (the new moves are ahead of it), so nothing is set whole.
        let size = recorded_size(&dir);
        let was = f.grown.map_or(size, |(_, s)| s);
        f.grown = Some((Instant::now(), size));
        if size != was
            && crate::record::being_made(&dir)
            && let Ok(player) = load_playing(sh, &dir)
            && let Some(l) = f.loaded.as_mut()
        {
            m.loaded.store(
                player.as_ref().map_or(0, |p| p.len() as u64),
                Ordering::Relaxed,
            );
            l.2 = player;
            sh.version.bump();
        }
    }
    let _turn = m.turn.lock_ok();
    if !m.play.load(Ordering::Acquire) || m.exporting.load(Ordering::Acquire) {
        f.last = None;
        return;
    }
    let Some(p) = f
        .loaded
        .as_ref()
        .and_then(|l| l.2.as_ref())
        .filter(|p| !p.is_empty())
    else {
        return;
    };
    let Some(pos) = soundcheck_at(sh) else {
        return;
    };
    let ignore = m.ignore.lock_ok().clone();
    let jump = JUMP_S * u64::from(sh.rate);
    let done = match f.last {
        Some(l) if pos == l => return,
        Some(l) if pos > l && pos - l <= jump => {
            let touched = m.touched.lock_ok().clone();
            let patches = due(p, l, pos, &ignore, |k, at| held(&touched, k, at, sh.rate));
            replay(sh, &patches)
        }
        _ => set_whole(sh, p, pos, &ignore),
    };
    f.last = Some(pos);
    if let Err(e) = done
        && !f.said
    {
        f.said = true;
        failed(&sh.events, &name, &e);
    }
}

/// An offline desk's moves played back: its thread started.
pub(in crate::engine) fn start(sh: &Arc<Shared>) {
    if !sh.cfg.offline {
        return;
    }
    let weak = Arc::downgrade(sh);
    match std::thread::Builder::new()
        .name("idn-mixer-moves".into())
        .spawn(move || follow(&weak))
    {
        Ok(t) => *sh.moves.follower.lock_ok() = Some(t),
        Err(e) => idn_open_protocol::log::log(&format!("mixer: mix moves: no playback ({e})")),
    }
}

/// An export's moves (§M.35): the desk set as they have it at the pass's start, then
/// their moves before each block; the desk's settings given back when it is dropped.
pub(in crate::engine) struct ExportMoves<'a> {
    pub(super) sh: &'a Shared,
    pub(super) player: Player,
    pub(super) ignore: Vec<Select>,
    pub(super) last: u64,
    pub(super) saved: Arc<Settings>,
    pub(super) recording: String,
    pub(super) said: bool,
}

impl<'a> ExportMoves<'a> {
    /// For a pass over the recording in `dir` from sample `from`, through the edit list
    /// the export is made through (`list`, on what is recorded; `None`: as recorded),
    /// whichever is open: `None` when the moves are not played (or it has none).
    pub(in crate::engine) fn start(
        sh: &'a Shared,
        dir: &Path,
        from: u64,
        list: Option<(&EditList, &Lengths)>,
    ) -> Option<ExportMoves<'a>> {
        let m = &sh.moves;
        if !sh.cfg.offline || !m.play.load(Ordering::Acquire) {
            return None;
        }
        let recording = name_of(dir);
        let player = match load_player(sh, dir, list) {
            Ok(Some(p)) if !p.is_empty() => p,
            Ok(_) => return None,
            Err(e) => {
                failed(&sh.events, &recording, &e);
                return None;
            }
        };
        {
            let _turn = m.turn.lock_ok();
            m.exporting.store(true, Ordering::Release);
        }
        let saved = sh.desk.lock_ok().settings_arc();
        *m.own.lock_ok() = Some(saved.clone());
        let mut x = ExportMoves {
            sh,
            player,
            ignore: m.ignore.lock_ok().clone(),
            last: from,
            saved,
            recording,
            said: false,
        };
        let r = set_whole(sh, &x.player, from, &x.ignore);
        x.check(r);
        Some(x)
    }

    /// The moves due by sample `pos` (a block's start) applied.
    pub(in crate::engine) fn before_block(&mut self, pos: u64) {
        if pos <= self.last {
            return;
        }
        let patches = due(&self.player, self.last, pos, &self.ignore, |_, _| false);
        self.last = pos;
        let r = replay(self.sh, &patches);
        self.check(r);
    }

    pub(super) fn check(&mut self, r: Result<(), String>) {
        if let Err(e) = r
            && !self.said
        {
            self.said = true;
            failed(&self.sh.events, &self.recording, &e);
        }
    }
}

impl Drop for ExportMoves<'_> {
    fn drop(&mut self) {
        let saved = self.saved.clone();
        REPLAYING.with(|r| r.set(true));
        let _ = change_settings(self.sh, false, |s| {
            *s = (*saved).clone();
            Ok(())
        });
        REPLAYING.with(|r| r.set(false));
        *self.sh.moves.own.lock_ok() = None;
        sync_plugins(self.sh, false);
        self.sh.version.bump();
        self.sh.moves.exporting.store(false, Ordering::Release);
    }
}
