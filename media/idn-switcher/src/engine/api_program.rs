//! The switcher's API for the program bus: cuts, transitions, stingers, fade to black,
//! scenes and their layers, global layers, desks, outputs and the multiview, edits.

use super::*;
use idn_common::sync::CondvarOk as _;

/// How long turning the multiview's output off waits for the frame clock to let go of
/// its copy (a picture being sent), so that the closing doesn't run on the frame clock.
const MULTIVIEW_CLOSE_WAIT: Duration = Duration::from_secs(1);

impl Switcher {
    /// Swaps program and preview at once (finishing a transition under way).
    pub fn cut(&self) -> Result<(), String> {
        self.edit(|s| {
            complete(s);
            Ok(())
        })
    }

    /// Runs the transition from where it is to the end.
    pub fn auto(&self) -> Result<(), String> {
        let mut clip = None;
        self.edit(|s| {
            if let Kind::Stinger(n) = s.kind {
                let st = stinger_of(s, n).ok_or(format!("stinger {n} is empty"))?;
                if !s.running && s.position <= 0.0 {
                    s.cut_done = false;
                    clip = Some(st.input);
                }
                s.running = true;
            } else if s.kind == Kind::Cut || s.duration <= 0.0 {
                complete(s);
            } else {
                s.running = true;
            }
            Ok(())
        })?;
        // A file clip plays from its start.
        if let Some(input) = clip {
            let hook = self.shared.media.on_stinger.lock_ok().clone();
            if let Some(f) = hook {
                f(input);
            }
        }
        Ok(())
    }

    /// Sets the transition's position by hand (the T-bar): 1.0 completes it.
    pub fn tbar(&self, position: f32) -> Result<(), String> {
        self.edit(|s| {
            // A transition started by hand starts afresh (only `auto` cleared it).
            if !s.running && s.position <= 0.0 && position > 0.0 {
                s.cut_done = false;
            }
            s.running = false;
            if position >= 1.0 {
                complete(s);
            } else {
                s.position = position.max(0.0);
                // Back at rest: a stinger's swap at its cut stands as a cut; left marked,
                // the next CUT did nothing and the next mix snapped back.
                if s.position <= 0.0 {
                    s.cut_done = false;
                }
            }
            Ok(())
        })
    }

    /// The next transition: its kind and duration in seconds (0.1–10).
    pub fn transition(&self, kind: Kind, duration: f32) -> Result<(), String> {
        if let Kind::Luma { pattern, .. } = kind {
            self.slot(pattern)?;
        }
        self.edit(|s| {
            s.kind = kind;
            s.duration = duration.clamp(0.1, 10.0);
            Ok(())
        })
    }

    /// Puts a scene straight on program (a cut; preview stays, unless it was this scene:
    /// then the old program goes to preview, as a cut would). Only scenes go on the buses
    /// (§S.3): an input is put in a scene first.
    pub fn program(&self, id: u32) -> Result<(), String> {
        self.bus_scene(id)?;
        self.edit(|s| {
            put_on_program(s, id);
            Ok(())
        })
    }

    /// Puts a scene on preview (only scenes go on the buses, §S.3).
    pub fn preview(&self, id: u32) -> Result<(), String> {
        self.bus_scene(id)?;
        self.edit(|s| {
            put_on_preview(s, id);
            Ok(())
        })
    }

    /// `id` as a bus takes it: a scene; an input that isn't one is refused (§S.3).
    pub(super) fn bus_scene(&self, id: u32) -> Result<(), String> {
        let slot = self.slot(id)?;
        if matches!(slot.source(), Source::Scene) {
            Ok(())
        } else {
            Err(format!(
                "input {id} is not a scene: only scenes go on program, preview and the mixes (put it in a scene)"
            ))
        }
    }

    /// Sets stinger slot `n` (1–8): its clip input, length and cut point (seconds), or
    /// empties it (`None`).
    pub fn stinger(&self, n: usize, slot: Option<Stinger>) -> Result<(), String> {
        if !(1..=STINGERS).contains(&n) {
            return Err(format!("stingers are 1 to {STINGERS}"));
        }
        if let Some(st) = slot {
            self.slot(st.input)?;
            if !(0.1..=10.0).contains(&st.duration) {
                return Err("duration: 0.1 to 10 s".into());
            }
            if !(0.0..=st.duration).contains(&st.cut) {
                return Err("cut: within the duration".into());
            }
        }
        self.edit(|s| {
            s.stingers[n - 1] = slot;
            Ok(())
        })
    }

    /// Fade to black, or back.
    pub fn ftb(&self) -> Result<(), String> {
        self.edit(|s| {
            let on = !s.ftb;
            set_ftb(s, on);
            Ok(())
        })
    }

    /// Nothing on program and preview: a start shows black until someone chooses (the
    /// scenes put back from the saved files don't fill the buses as newly added ones do).
    pub(crate) fn empty_buses(&self) {
        let _ = self.edit(|s| {
            (s.program, s.preview) = (None, None);
            Ok(())
        });
    }

    /// Faded to black at once, with no fade (at a start whose program was).
    pub(crate) fn black_at_once(&self) {
        let _ = self.edit(|s| {
            set_ftb(s, true);
            s.ftb_level = 1.0;
            Ok(())
        });
    }

    /// A scene's layers (`None` if the input isn't a scene).
    pub fn scene(&self, id: u32) -> Option<Vec<crate::scene::Item>> {
        self.shared.layers.scenes.lock_ok().get(&id).cloned()
    }

    /// Replaces a scene's layers (§S.12), as a whole: bottom to top, at most
    /// [`crate::scene::MAX_ITEMS`]. A layer whose `id` it already has keeps it (send back
    /// the list as read); a new one gets a new id. A layer with `global` set is that global
    /// layer's copy: all but its id and visibility come from the definition. Every layer's
    /// input must exist; no scene may come to contain itself, and scenes nest at most
    /// [`crate::scene::MAX_DEPTH`] deep. (A layer the scene has whose input was removed since
    /// may stay, by its id: it shows nothing.)
    pub fn scene_items(&self, id: u32, items: Vec<crate::scene::Item>) -> Result<(), String> {
        let had = self.scene(id).unwrap_or_default();
        self.put_scene_items(id, items, |it| {
            had.iter().any(|h| h.id == it.id && h.source == it.source)
        })
    }

    /// As [`scene_items`](Self::scene_items), for layers the scene had before (an undo's):
    /// any may be of an input removed since.
    pub(crate) fn scene_items_back(
        &self,
        id: u32,
        items: Vec<crate::scene::Item>,
    ) -> Result<(), String> {
        self.put_scene_items(id, items, |_| true)
    }

    /// Replaces a scene's layers; `had` says which may be of an input that isn't here.
    fn put_scene_items(
        &self,
        id: u32,
        mut items: Vec<crate::scene::Item>,
        had: impl Fn(&crate::scene::Item) -> bool,
    ) -> Result<(), String> {
        let slot = self.slot(id)?;
        if !matches!(slot.source(), Source::Scene) {
            return Err(format!("input {id} is not a scene"));
        }
        if items.len() > crate::scene::MAX_ITEMS {
            return Err(format!(
                "a scene has at most {} layers",
                crate::scene::MAX_ITEMS
            ));
        }
        {
            let globals = self.shared.layers.globals.lock_ok();
            for it in items.iter_mut() {
                if let Some(g) = it.global {
                    let def = globals.get(&g).ok_or(format!("no global layer {g}"))?;
                    crate::scene::apply_global(it, def);
                }
            }
        }
        {
            let inputs = self.shared.inputs.lock_ok();
            for it in &items {
                if let crate::scene::ItemSource::Input(src) = it.source
                    && !inputs.contains_key(&src)
                    && !had(it)
                {
                    return Err(format!("no input {src}"));
                }
            }
        }
        let mut scenes = self.shared.layers.scenes.lock_ok();
        crate::scene::assign_ids(scenes.get(&id).map_or(&[][..], |v| v), &mut items);
        let mut trial = (**scenes).clone();
        trial.insert(id, items.clone());
        crate::scene::check_nesting(&trial)?;
        // A layer gone (or its visibility set here) stops fading: one kept fading the
        // other way showed on, then popped.
        self.shared
            .layers
            .layer_fades
            .lock_ok()
            .retain(|(s, l), f| {
                *s != id
                    || items
                        .iter()
                        .any(|it| it.id == *l && f32::from(u8::from(it.visible)) == f.to)
            });
        *scenes = Arc::new(trial);
        drop(scenes);
        self.edit(|_| Ok(()))
    }

    /// The level of a layer of scene `id`'s sound (§S.12): its volume in dB (−60 to +12)
    /// and whether it is muted, either or both; heard at once, ramped. The layer by its
    /// place or its id.
    pub fn scene_item_sound(
        &self,
        id: u32,
        layer: crate::scene::LayerRef,
        volume_db: Option<f32>,
        muted: Option<bool>,
    ) -> Result<(), String> {
        {
            let mut scenes = self.shared.layers.scenes.lock_ok();
            let items = Arc::make_mut(&mut *scenes)
                .get_mut(&id)
                .ok_or(format!("input {id} is not a scene"))?;
            let k = layer.find(items).ok_or(match layer {
                crate::scene::LayerRef::Index(_) => format!(
                    "the scene has layers 0 to {}",
                    items.len().saturating_sub(1)
                ),
                crate::scene::LayerRef::Id(l) => format!("the scene has no layer {l}"),
            })?;
            let it = &mut items[k];
            if let Some(v) = volume_db.filter(|v| v.is_finite()) {
                it.volume_db = v.clamp(-60.0, 12.0);
            }
            if let Some(m) = muted {
                it.muted = m;
            }
        }
        self.edit(|_| Ok(()))
    }

    /// Shows or hides one layer of a scene (§S.12), by its id, fading over the layer's
    /// `fade` seconds (a fade under way turns back from where it is). Live, as a cut is:
    /// not a setup edit.
    pub fn scene_layer_visible(&self, scene: u32, layer: u32, on: bool) -> Result<(), String> {
        layer_visible(&self.shared, scene, layer, on, None)?;
        self.edit(|_| Ok(()))
    }

    /// Shows or hides global layer `global` in every scene that has it (each copy with its
    /// fade): the visible captions turned on with the closed captions (one CC button).
    /// How many copies changed.
    pub fn global_layer_visible(&self, global: u32, on: bool) -> Result<usize, String> {
        if !self.shared.layers.globals.lock_ok().contains_key(&global) {
            return Err(format!("no global layer {global}"));
        }
        let copies: Vec<(u32, u32)> = self
            .shared
            .layers
            .scenes
            .lock_ok()
            .iter()
            .flat_map(|(s, items)| {
                items
                    .iter()
                    .filter(|i| i.global == Some(global))
                    .map(move |i| (*s, i.id))
            })
            .collect();
        for &(scene, layer) in &copies {
            layer_visible(&self.shared, scene, layer, on, None)?;
        }
        self.edit(|_| Ok(()))?;
        Ok(copies.len())
    }

    /// As [`Switcher::scene_layer_visible`], over `fade` seconds this once (0: a cut)
    /// instead of the layer's own.
    pub fn scene_layer_visible_fade(
        &self,
        scene: u32,
        layer: u32,
        on: bool,
        fade: f32,
    ) -> Result<(), String> {
        layer_visible(&self.shared, scene, layer, on, Some(fade))?;
        self.edit(|_| Ok(()))
    }

    /// The global layers' definitions (§S.5), in their order.
    pub fn global_layers(&self) -> Vec<crate::scene::Item> {
        self.shared
            .layers
            .globals
            .lock_ok()
            .values()
            .cloned()
            .collect()
    }

    /// Defines a global layer (§S.5) — a logo, captions — or changes one: `def.id` 0 (or
    /// an id not in use) makes a new one (with that id, or the next), else it replaces
    /// that one's definition, and every scene's copy of it takes the change but keeps its
    /// place and visibility there. A new one is added to every scene made from now on
    /// (shown as `def.visible` says), and with `to_scenes` to every scene there is too, on
    /// top (where a scene has room). Its id.
    pub fn set_global_layer(
        &self,
        mut def: crate::scene::Item,
        to_scenes: bool,
    ) -> Result<u32, String> {
        let sh = &self.shared;
        if def.global.is_some() {
            return Err("a global layer can't be a copy of another".into());
        }
        if let crate::scene::ItemSource::Input(src) = def.source {
            let slot = self.slot(src)?;
            if matches!(slot.source(), Source::Scene) {
                // (A scene in every scene would hold itself.)
                return Err("a global layer shows an input, not a scene".into());
            }
        }
        if def.id > crate::scene::MAX_LAYER_ID {
            return Err(format!(
                "a global layer's id: 1 to {} (0: a new one)",
                crate::scene::MAX_LAYER_ID
            ));
        }
        let mut globals = sh.layers.globals.lock_ok();
        let new = def.id == 0 || !globals.contains_key(&def.id);
        if new && globals.len() >= MAX_GLOBAL_LAYERS {
            return Err(format!("at most {MAX_GLOBAL_LAYERS} global layers"));
        }
        if def.id == 0 {
            let next = sh.layers.next_global.fetch_add(1, Ordering::Relaxed);
            // Past the highest id (one was given as it): the lowest free one, else this
            // one could never be named again.
            def.id = if next <= u64::from(crate::scene::MAX_LAYER_ID) {
                next as u32
            } else {
                (1..=crate::scene::MAX_LAYER_ID)
                    .find(|i| !globals.contains_key(i))
                    .unwrap_or(1)
            };
        } else {
            sh.layers
                .next_global
                .fetch_max(u64::from(def.id) + 1, Ordering::Relaxed);
        }
        let id = def.id;
        globals.insert(id, def.clone());
        drop(globals);
        let mut scenes = sh.layers.scenes.lock_ok();
        for items in Arc::make_mut(&mut *scenes).values_mut() {
            let mut has = false;
            for it in items.iter_mut().filter(|i| i.global == Some(id)) {
                crate::scene::apply_global(it, &def);
                has = true;
            }
            if new && to_scenes && !has && items.len() < crate::scene::MAX_ITEMS {
                let mut it = crate::scene::Item {
                    visible: def.visible,
                    ..Default::default()
                };
                crate::scene::apply_global(&mut it, &def);
                it.id = 0;
                let old = items.clone();
                items.push(it);
                crate::scene::assign_ids(&old, items);
            }
        }
        drop(scenes);
        self.edit(|_| Ok(()))?;
        Ok(id)
    }

    /// Removes a global layer (§S.5): its definition, and its copy from every scene.
    pub fn remove_global_layer(&self, id: u32) -> Result<(), String> {
        let sh = &self.shared;
        sh.layers
            .globals
            .lock_ok()
            .remove(&id)
            .ok_or(format!("no global layer {id}"))?;
        let mut scenes = sh.layers.scenes.lock_ok();
        for items in Arc::make_mut(&mut *scenes).values_mut() {
            items.retain(|i| i.global != Some(id));
        }
        drop(scenes);
        self.edit(|_| Ok(()))
    }

    /// The multiview's layout (§S.7): its tiles as set, or the default for the inputs
    /// there are now.
    pub fn multiview_layout(&self) -> Vec<crate::multiview::TileSpec> {
        let inputs = self.shared.inputs.lock_ok().clone();
        layout_of(&self.shared, &inputs)
    }

    /// Sets the multiview's layout (§S.7): its tiles, in drawing order (at most
    /// [`crate::multiview::MAX_TILES`]); `None`: the default (preview and program across
    /// the top, every input and scene below, growing as there are more). A tile's input,
    /// scene or mix must exist.
    pub fn set_multiview_layout(
        &self,
        tiles: Option<Vec<crate::multiview::TileSpec>>,
    ) -> Result<(), String> {
        use crate::multiview::TileKind;
        if let Some(t) = &tiles {
            if t.len() > crate::multiview::MAX_TILES {
                return Err(format!(
                    "a multiview has at most {} tiles",
                    crate::multiview::MAX_TILES
                ));
            }
            let s = self.shared.state.lock_ok().clone();
            for tile in t {
                match tile.kind {
                    TileKind::Input(i) => {
                        self.slot(i)?;
                    }
                    TileKind::Scene(i) => {
                        if !matches!(self.slot(i)?.source(), Source::Scene) {
                            return Err(format!("input {i} is not a scene"));
                        }
                    }
                    TileKind::Mix(m) if !s.mixes.contains_key(&m) => {
                        return Err(format!("no mix {m}"));
                    }
                    _ => {}
                }
            }
        }
        *self.shared.mv.multiview_layout.lock_ok() = tiles;
        self.edit(|_| Ok(()))
    }

    /// Sends the multiview on the network as `name Multiview` (§S.7), or stops it — at
    /// run time; the API's multiview picture works either way.
    pub fn multiview_output(&self, on: bool) -> Result<(), String> {
        let sh = &self.shared;
        let mut old = None;
        if on && sh.mv.multiview_out.lock_ok().is_none() {
            // Made (its network set-up) outside the lock, which the frame clock takes
            // every frame; one made by a call at the same time is kept.
            // (The publisher held until the output is in its place.)
            let publisher = sh.outs.publisher.lock_ok();
            let o = Output::new(
                &publisher,
                OutputConfig::new(&extra_source_name(&sh.cfg.name, MULTIVIEW_OUTPUT)),
            )
            .map_err(|e| format!("the multiview's output: {e}"))?;
            o.set_frame_rate(multiview_rate(sh.cfg.fps));
            let mut out = sh.mv.multiview_out.lock_ok();
            if out.is_none() {
                *out = Some(Arc::new(o));
            } else {
                old = Some(Arc::new(o));
            }
        } else if !on {
            // Taken out under the lock and dropped (withdrawn from the network, its
            // receivers told) after it: the frame clock takes the lock every frame, and
            // the departures and the worker's join stalled it.
            old = sh.mv.multiview_out.lock_ok().take();
        }
        if let Some(o) = &old {
            // The frame clock holds a copy while it sends a picture: waited for, so that
            // the last copy (and the closing) is this one, not the frame clock's.
            let t = Instant::now();
            while Arc::strong_count(o) > 1 && t.elapsed() < MULTIVIEW_CLOSE_WAIT {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        drop(old);
        self.edit(|_| Ok(()))
    }

    /// Announces the program on the network or takes it out of source lists
    /// ([`SwitcherConfig::publish_program`]); it keeps running either way (recordings,
    /// streams, receivers already connected).
    pub fn publish_program(&self, on: bool) -> Result<(), String> {
        self.shared.outs.program_out.set_listed(on);
        self.edit(|_| Ok(()))
    }

    /// Recalls snapshot `snapshot` on the desk `desk` (its source name, "HOST (Mixer)")
    /// over the switcher's connection to it (§S.27): `<idn_desk_snapshot name/>`, which
    /// the desk takes from devices of its site (idn-mixer §M.21).
    pub fn desk_snapshot(&self, desk: &str, snapshot: &str) -> Result<(), String> {
        send_desk_snapshot(&self.shared, desk, snapshot)
    }

    /// The desks (mixers) on the network, by source name, and whether each was heard in
    /// the last 5 s (§S.27), found on the network (mDNS or the Discovery Server).
    pub fn desks(&self) -> Vec<(String, bool)> {
        self.shared
            .routing
            .desks
            .lock_ok()
            .iter()
            .map(|(n, (_, at))| (n.clone(), heard_lately(*at)))
            .collect()
    }

    /// The program output (to attach streams and recordings, `idn-ffmpeg`'s gateway).
    pub fn program_output(&self) -> &Output {
        &self.shared.outs.program_out
    }

    /// How late the program's pictures are by the switcher's own plan: beside what is measured
    /// of its output from there on. As the state's `program_delay`.
    pub fn planned_delay(&self) -> PlannedDelay {
        *self.shared.clock.planned.lock_ok()
    }

    /// Every output, for screens and other local viewers (Wave 3, idn-display): what it
    /// is (`program`, `preview`, `multiview`, `monitor`, `mix`), its full name and its
    /// port on this machine.
    pub fn outputs(&self) -> Vec<(&'static str, String, u16)> {
        let sh = &self.shared;
        let mut v = vec![(
            "program",
            sh.outs.program_out.name().to_owned(),
            sh.outs.program_out.port(),
        )];
        if let Some(o) = &sh.outs.preview_out {
            v.push(("preview", o.name().to_owned(), o.port()));
        }
        if let Some(o) = sh.mv.multiview_out.lock_ok().as_ref() {
            v.push(("multiview", o.name().to_owned(), o.port()));
        }
        for o in sh.outs.mix_outs.lock_ok().values() {
            v.push(("mix", o.name().to_owned(), o.port()));
        }
        v.push((
            "monitor",
            sh.monitor.monitor_net.name().to_owned(),
            sh.monitor.monitor_net.port(),
        ));
        v
    }

    /// The full names that are this switcher's own: every output's ([`outputs`](Self::outputs))
    /// and those of its preview, multiview and monitor, sent now or not.
    pub fn own_names(&self) -> Vec<String> {
        let sh = &self.shared;
        let own = &sh.cfg.name;
        let publisher = sh.outs.publisher.lock_ok().clone();
        std::iter::once(own.clone())
            .chain(EXTRA_OUTPUTS.iter().map(|o| extra_source_name(own, o)))
            .map(|n| publisher.full_name(&n))
            .chain(
                sh.outs
                    .mix_outs
                    .lock_ok()
                    .values()
                    .map(|o| o.name().to_owned()),
            )
            .collect()
    }

    /// Waits until the version ([`version`](Self::version)) moves past `after` (or
    /// `timeout`): any change, the timers' seconds moving on included; the version then.
    pub fn wait_change(&self, after: u64, timeout: Duration) -> u64 {
        let ticks = &self.shared.titling.timer_ticks;
        let s = self.shared.state.lock_ok();
        // (A poisoned lock taken as it is, as everywhere: a panic elsewhere doesn't
        // take every long poll down with it.)
        let (s, _) = self.shared.changed.wait_timeout_while_ok(s, timeout, |s| {
            s.version + ticks.load(Ordering::Relaxed) <= after
        });
        s.version + ticks.load(Ordering::Relaxed)
    }

    /// The version of the state's real changes: as [`version`](Self::version), but the
    /// timers' seconds moving on don't count. For watchers that act on what changed
    /// (keeping the setup saved, publishing to a broker), which would otherwise build the
    /// whole state again each second while a timer runs. A UI that shows timers uses
    /// [`version`](Self::version) and [`wait_change`](Self::wait_change). Its numbers are
    /// its own: not comparable with [`version`](Self::version)'s.
    pub fn state_version(&self) -> u64 {
        self.shared.state.lock_ok().version
    }

    /// Waits until the state really changes past `after` ([`state_version`](
    /// Self::state_version); the timers' seconds don't count), or `timeout`; the state
    /// version then.
    pub fn wait_state_change(&self, after: u64, timeout: Duration) -> u64 {
        let s = self.shared.state.lock_ok();
        let (s, _) = self
            .shared
            .changed
            .wait_timeout_while_ok(s, timeout, |s| s.version <= after);
        s.version
    }

    /// The compositor's chroma setting (§S.2a): `auto` (4:2:0 while every live video input
    /// is 4:2:0), 4:2:2 always or 4:2:0 always (a chroma or colour key in use still takes
    /// 4:2:2); `graphics_422` makes a graphic, title or still on air
    /// take 4:2:2 too; `hold_s` (0–60) is how long 4:2:0 must be wanted before it is
    /// taken. Changes only what is given.
    pub fn set_compositor_chroma(
        &self,
        setting: Option<crate::chroma::ChromaSetting>,
        graphics_422: Option<bool>,
        hold_s: Option<f32>,
    ) -> Result<(), String> {
        if let Some(h) = hold_s
            && !(0.0..=60.0).contains(&h)
        {
            return Err(format!("hold_s: 0 to 60 seconds, not {h}"));
        }
        self.edit(|s| {
            let c = &mut s.chroma;
            if let Some(v) = setting {
                c.setting = v;
            }
            if let Some(v) = graphics_422 {
                c.graphics_422 = v;
            }
            if let Some(v) = hold_s {
                c.hold_s = v;
            }
            Ok(())
        })
    }

    /// What the frame clock follows: `own` keeps it on this machine's
    /// own clock; else (`auto`) it follows the site's time while the machine's site clock
    /// is usable. Taken up by the next frame, without a frame lost.
    pub fn set_frame_clock(&self, own: bool) -> Result<(), String> {
        self.shared.clock.own_clock.store(own, Ordering::Relaxed);
        self.edit(|_| Ok(()))
    }

    /// The frame clock's setting ([`set_frame_clock`](Self::set_frame_clock)): `own`?
    pub fn frame_clock_own(&self) -> bool {
        self.shared.clock.own_clock.load(Ordering::Relaxed)
    }

    /// The frame synchroniser on or off (§S.2, frame synchroniser): on, an input on the
    /// site clock at the program's rate whose pictures come at the frame clock's moments
    /// has them held half a frame. Taken up by each such input's next picture.
    pub fn set_frame_sync(&self, on: bool) -> Result<(), String> {
        self.shared.clock.frame_sync.store(on, Ordering::Relaxed);
        self.edit(|_| Ok(()))
    }

    /// The frame synchroniser's setting ([`set_frame_sync`](Self::set_frame_sync)).
    pub fn frame_sync(&self) -> bool {
        self.shared.clock.frame_sync.load(Ordering::Relaxed)
    }

    /// The memory delayed pictures may take, and who pays where that isn't enough: the delay
    /// (it shows fewer pictures) or the program (its frames may be late). Changes only what is
    /// given, at once: with more room, an input that showed fewer pictures keeps all again as far
    /// as they fit; with less, what is too much is read from the GPU, or fewer are kept. A figure
    /// past what this machine or its GPU has is refused.
    pub fn set_delay_memory(&self, change: DelayMemory) -> Result<(), String> {
        self.change_delay_memory(change, false)
    }

    /// [`set_delay_memory`](Self::set_delay_memory) with what was `saved` by an earlier run:
    /// nothing is refused, and nothing in force past what there is here.
    pub(crate) fn take_delay_memory(&self, saved: DelayMemory) {
        let _ = self.change_delay_memory(saved, true);
    }

    fn change_delay_memory(&self, change: DelayMemory, saved: bool) -> Result<(), String> {
        let _more = self.shared.comp.limits.change(change, saved)?;
        #[cfg(feature = "gpu")]
        self.shared.comp.kept_on_gpu.changed(_more);
        self.edit(|_| Ok(()))
    }

    /// What of it is set, for saving.
    pub fn delay_memory(&self) -> DelayMemory {
        self.shared.comp.limits.set()
    }

    /// The compositor's chroma setting as set (§S.2a), for saving.
    pub fn compositor_chroma(&self) -> crate::chroma::ChromaPrefs {
        self.shared.state.lock_ok().chroma
    }

    /// How the GPU compositor mixes the program (§S.9): `auto` (in linear light where the GPU
    /// keeps up with it, as measured), linear, or on the coded samples; `knee` (0–1) and
    /// `peak_nits` (203–10000) are how light above the SDR white is brought under it in linear
    /// mixing. Changes only what is given. What a transition looks like doesn't change on air:
    /// another way of mixing waits until nothing is on the program (the state's `mixing` says
    /// so); `knee` and `peak_nits` are taken by the next frame. A `setting` given again gives a
    /// GPU that fell behind another chance.
    pub fn set_compositor_mixing(
        &self,
        setting: Option<crate::mixing::MixingSetting>,
        knee: Option<f32>,
        peak_nits: Option<f32>,
    ) -> Result<(), String> {
        self.edit(|s| {
            let mut m = s.mixing.with_shoulder(knee, peak_nits)?;
            if let Some(v) = setting {
                m.setting = v;
            }
            s.mixing = m;
            Ok(())
        })?;
        if setting.is_some() {
            self.shared.comp.mixing.lock_ok().chooser.set_anew();
        }
        Ok(())
    }

    /// The compositor's mixing as set (§S.9), for saving.
    pub fn compositor_mixing(&self) -> crate::mixing::MixingPrefs {
        self.shared.state.lock_ok().mixing
    }

    pub(super) fn edit(
        &self,
        f: impl FnOnce(&mut State) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut s = self.shared.state.lock_ok();
        f(&mut s)?;
        bump(&mut s, &self.shared.changed);
        Ok(())
    }
}

/// Shows or hides layer `layer` (its id) of scene `scene`, fading over its `fade` (a fade
/// under way turns back from where it is); the state not bumped.
pub(super) fn layer_visible(
    sh: &Shared,
    scene: u32,
    layer: u32,
    on: bool,
    fade: Option<f32>,
) -> Result<(), String> {
    let mut scenes = sh.layers.scenes.lock_ok();
    let items = Arc::make_mut(&mut *scenes)
        .get_mut(&scene)
        .ok_or(format!("input {scene} is not a scene"))?;
    let it = items
        .iter_mut()
        .find(|i| i.id == layer && layer != 0)
        .ok_or(format!("the scene has no layer {layer}"))?;
    let mut fades = sh.layers.layer_fades.lock_ok();
    let now = Instant::now();
    let level = match fades.get(&(scene, layer)).map(|f| f.level(now)) {
        Some((l, true)) => l,
        _ => f32::from(u8::from(it.visible)),
    };
    let to = f32::from(u8::from(on));
    it.visible = on;
    let secs = fade.map_or(it.fade, |f| {
        if f.is_finite() {
            f.clamp(0.0, crate::scene::MAX_FADE)
        } else {
            it.fade
        }
    });
    if secs > 0.0 && level != to {
        fades.insert(
            (scene, layer),
            LayerFade {
                from: level,
                to,
                start: now,
                secs: secs * (to - level).abs(),
            },
        );
    } else {
        fades.remove(&(scene, layer));
    }
    Ok(())
}

/// Recalls snapshot `snapshot` on desk `desk` over the switcher's connection to it.
pub(super) fn send_desk_snapshot(sh: &Shared, desk: &str, snapshot: &str) -> Result<(), String> {
    let desks = sh.routing.desks.lock_ok();
    // Names as people type them: any case, as receivers take sources.
    let (input, at) = desks
        .get(desk)
        .or_else(|| {
            desks
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(desk))
                .map(|(_, d)| d)
        })
        .ok_or_else(|| format!("no desk {desk:?} on the network"))?;
    if !heard_lately(*at) {
        return Err(format!("the desk {desk:?} isn't answering"));
    }
    input.send_metadata(&format!(
        "<idn_desk_snapshot name=\"{}\"/>",
        idn_open_protocol::control::escape_attr(snapshot)
    ));
    Ok(())
}
