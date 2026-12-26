//! The screen's state as the desktop display's screen process keeps it (idn-display.md
//! §D.8.2, §D.8.4): what it shows (`idle`, `connecting`, `playing`, `lost`, `fallback`;
//! `hidden` while the feed comes and the app, in the background, has no Surface for it),
//! why, and when the fallback goes up. When is decided by the desktop's own rules
//! ([`idn_display_proto::fallback`]): `after_s` counts from when the feed was set until it
//! has played, so a feed that never connects falls back too. What the application draws
//! itself (its cards, the logo, the slideshow) it learns from the [`AppEvent`]s; the
//! picture itself is the decoder's.

use idn_display_proto::fallback::{Track, decide, fallback_shows};
use idn_display_proto::proto::{Fallback, Idle, Settings, Showing, State, Status};
use idn_display_proto::view::{self, View};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// What the app shows over (or instead of) the picture, and where the picture goes.
/// (Each variant's `t` is in [`crate::events::EVENTS`].)
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum AppEvent {
    /// What is on the screen now: `feed` (the decoder's picture), `last` (its last one,
    /// held), `logo` (`logo`, a full path, or none: the app's own), `black`, or a
    /// `slideshow` (the folder's pictures in turn, each `slide_s`), or `test_pattern`.
    Show {
        showing: Showing,
        #[serde(skip_serializing_if = "Option::is_none")]
        logo: Option<PathBuf>,
        #[serde(skip_serializing_if = "Option::is_none")]
        slideshow: Option<PathBuf>,
        slide_s: u32,
        /// The screen's turn (clockwise: 0, 90, 180, 270): the app turns what it draws
        /// in the picture's place (the logo, the slides, the test pattern) by it.
        rotation: u16,
        /// Why (the feed lost, the reconnect cap reached …).
        reason: String,
    },
    /// The screen's number and name, large, for `seconds`.
    Identify { lines: Vec<String>, seconds: f64 },
    /// Where the picture goes on the screen, in the screen's pixels: `clip` is the part of
    /// the screen it shows on (left, top, width, height), `picture` the place the whole
    /// picture would take, turned (the same, or larger for a wall's tile or overscan),
    /// `rotation` the turn the decoder gives it, in degrees clockwise (already on the
    /// Surface: the view itself is never turned). The app lays its SurfaceView out at
    /// `picture`, clipped to `clip`. `None` of it: a tile the picture doesn't reach
    /// (`clip` empty).
    Place {
        clip: [f32; 4],
        picture: [f32; 4],
        rotation: u16,
    },
    /// What the screen shows, `width` pixels wide, wanted as a JPEG
    /// (`IdnDisplay.thumbnail`).
    #[serde(rename = "thumbnail_wanted")]
    Thumbnail { id: u64, width: u32 },
}

/// The screen: its feed, settings, state, and the events for the app.
pub struct Screen {
    feed: String,
    settings: Settings,
    state: State,
    showing: Showing,
    reason: String,
    /// Why the feed's pictures went last (the reason while connecting, lost or fallen
    /// back).
    why: String,
    since: Instant,
    /// The feed followed for the fallback (§D.8.4): since when its pictures are missing,
    /// whether it played, whether the reconnect cap was reached.
    track: Track,
    attempts: u64,
    test_pattern: bool,
    /// The feed's picture size as received, once known, and the turn the decoder shows
    /// it with (for [`AppEvent::Place`]).
    picture: Option<((u32, u32), u16)>,
    surface: (u32, u32),
    /// The folders the fallback's files are looked for in: the media cache, then the
    /// state folder.
    folders: Vec<PathBuf>,
    events: Vec<AppEvent>,
    last_show: Option<AppEvent>,
    last_place: Option<AppEvent>,
    /// The app has no Surface for the picture (it is in the background).
    hidden: bool,
    /// While hidden: the feed's pictures come, though none is shown.
    unseen: bool,
    /// The state and what is shown, as last decided (none: decided and shown again).
    decided: Option<(State, Showing)>,
}

/// The reason once the reconnect cap is reached.
const GAVE_UP: &str = "gave up: the reconnect cap was reached";

impl Screen {
    pub fn new(surface: (u32, u32), folders: Vec<PathBuf>) -> Screen {
        let mut s = Screen {
            feed: String::new(),
            settings: Settings::default(),
            state: State::Idle,
            showing: Showing::Black,
            reason: String::new(),
            why: String::new(),
            since: Instant::now(),
            track: Track::default(),
            attempts: 0,
            test_pattern: false,
            picture: None,
            surface,
            folders,
            events: Vec::new(),
            last_show: None,
            last_place: None,
            hidden: false,
            unseen: false,
            decided: None,
        };
        s.update(Instant::now());
        s
    }

    pub fn feed(&self) -> &str {
        &self.feed
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The sync group to receive in: a wall's, else none.
    pub fn sync_group(&self) -> Option<String> {
        self.settings
            .view
            .wall
            .as_ref()
            .map(|w| view::sync_group(w, &self.feed))
    }

    /// The turn the settings ask for, clockwise: 0, 90, 180 or 270 (anything else: 0, as
    /// [`view::place`] takes it).
    pub fn rotation(&self) -> u16 {
        match self.settings.view.rotation {
            r @ (90 | 180 | 270) => r,
            _ => 0,
        }
    }

    /// Whether the feed is still to be reached: set, and the cap not reached.
    pub fn wants_feed(&self) -> bool {
        !self.feed.is_empty() && !self.track.gave_up
    }

    /// A new feed (empty: none). The picture before it stays until the new one's first;
    /// the fallback's `after_s` counts from now until the new one plays.
    pub fn set_feed(&mut self, source: &str) {
        self.set_feed_at(source, Instant::now());
    }

    /// As [`set_feed`](Self::set_feed), set at `now`.
    fn set_feed_at(&mut self, source: &str, now: Instant) {
        self.feed = source.trim().to_owned();
        self.attempts = 0;
        self.unseen = false;
        self.why.clear();
        if self.feed.is_empty() {
            self.track = Track::default();
            self.picture = None;
        } else {
            self.track.restart(now);
        }
        self.decided = None;
        self.update(now);
    }

    pub fn set_settings(&mut self, settings: Settings) {
        self.settings = settings;
        self.place();
        // The fallback's look may have changed.
        self.decided = None;
        self.update(Instant::now());
    }

    pub fn set_surface(&mut self, size: (u32, u32)) {
        self.surface = size;
        self.place();
    }

    pub fn identify(&mut self, lines: Vec<String>, seconds: f64) {
        self.events.push(AppEvent::Identify {
            lines,
            seconds: seconds.clamp(0.0, 3600.0),
        });
    }

    pub fn thumbnail(&mut self, id: u64, width: u32) {
        self.events.push(AppEvent::Thumbnail {
            id,
            width: width.clamp(16, 3840),
        });
    }

    pub fn test_pattern(&mut self, on: bool) {
        self.test_pattern = on;
        // Shown again: the test pattern, or what is decided without it.
        self.decided = None;
        self.update(Instant::now());
    }

    /// A picture of the feed is on the screen (`size` its picture's as received, `turn`
    /// the decoder's): it plays.
    pub fn picture(&mut self, size: (u32, u32), turn: u16) {
        let resized = self.hold(size, turn);
        let back = self.track.out_since.is_some() || !self.track.played;
        if back {
            self.track.back();
        }
        if resized || back {
            self.update(Instant::now());
        }
    }

    /// A picture is on the screen that isn't the feed's (the feed before it, still shown
    /// while the new one connects): held, but the new feed hasn't played.
    pub fn held_picture(&mut self, size: (u32, u32), turn: u16) {
        if self.hold(size, turn) {
            self.update(Instant::now());
        }
    }

    /// A picture of `size` turned `turn` on the screen: laid out again when either is new
    /// (true).
    fn hold(&mut self, size: (u32, u32), turn: u16) -> bool {
        if self.picture == Some((size, turn)) {
            return false;
        }
        self.picture = Some((size, turn));
        self.place();
        true
    }

    /// Whether there is a Surface to draw on now (`on`): none while the app is in the
    /// background. The feed playing then is `hidden` until it is back; one that came
    /// meanwhile and was never seen is reached as a new one from then on (its first
    /// picture is the feed's next keyframe).
    pub fn surface(&mut self, on: bool, now: Instant) {
        if self.hidden != on {
            return;
        }
        self.hidden = !on;
        if on {
            if std::mem::take(&mut self.unseen) && !self.track.played {
                self.track.restart(now);
            }
        } else {
            self.unseen = !self.feed.is_empty() && self.track.out_since.is_none();
        }
        self.update(now);
    }

    /// A picture of the feed came (not that it is shown): with no Surface, that is what
    /// tells a feed that comes from one that is gone.
    pub fn received(&mut self, now: Instant) {
        if !self.hidden || self.unseen || !self.wants_feed() {
            return;
        }
        self.unseen = true;
        if self.track.played {
            self.track.back();
        }
        self.update(now);
    }

    /// The feed went away (`reason`); being reached again. (A feed that hasn't come yet
    /// keeps counting from when it was set.)
    pub fn lost(&mut self, reason: &str) {
        self.lost_at(reason, Instant::now());
    }

    /// As [`lost`](Self::lost), at `now`.
    fn lost_at(&mut self, reason: &str, now: Instant) {
        if self.feed.is_empty() {
            return;
        }
        reason.clone_into(&mut self.why);
        if std::mem::take(&mut self.unseen) && !self.track.played {
            // It came, unseen: missing from now, not from when it was set.
            self.track.restart(now);
        }
        self.track.out(now);
        self.update(now);
    }

    /// Why the feed being reached hasn't come yet (`reason`), while the one before it may
    /// still show: said in the status, no picture gone by it.
    pub fn not_yet(&mut self, reason: &str) {
        if self.feed.is_empty() {
            return;
        }
        reason.clone_into(&mut self.why);
        self.update(Instant::now());
    }

    /// Attempts to reach the feed since it was lost (the input's retries).
    pub fn attempts(&mut self, n: u64) {
        self.attempts = n;
        if self.track.attempts(n, &self.settings.fallback) {
            self.update(Instant::now());
        }
    }

    /// The time passing: the fallback after `after_s` without the feed's pictures.
    pub fn tick(&mut self, now: Instant) {
        self.update(now);
    }

    /// The state alone (the player asks every turn; [`status`](Self::status) builds the
    /// whole report).
    pub fn state(&self) -> State {
        self.state
    }

    /// What is shown, alone.
    pub fn showing(&self) -> Showing {
        self.showing
    }

    pub fn status(&self) -> Status {
        Status {
            state: self.state,
            showing: self.showing,
            reason: self.reason.clone(),
            routed_to: None,
            attempts: self.attempts,
            gave_up: self.track.gave_up,
            for_s: (self.since.elapsed().as_secs_f64() * 10.0).round() / 10.0,
            stats: Default::default(),
        }
    }

    /// The events since the last call, in order.
    pub fn take_events(&mut self) -> Vec<AppEvent> {
        std::mem::take(&mut self.events)
    }

    /// The state and what is shown decided again at `now` (§D.8.4), the app told when
    /// either changes. No feed: the fallback if the settings say so, else black (an
    /// Android device has no desktop to show; the app may draw its own card over it).
    fn update(&mut self, now: Instant) {
        let (state, showing) = if self.feed.is_empty() {
            let showing = match self.settings.idle {
                Idle::Fallback => fallback_shows(&self.settings.fallback, false),
                Idle::Desktop => Showing::Black,
            };
            (State::Idle, showing)
        } else if self.unseen {
            (State::Hidden, Showing::Black)
        } else {
            let seen = self.track.seen(true, self.picture.is_some(), now);
            decide(&self.settings.fallback, &seen)
        };
        // (Run at every turn with a feed: a string made only when the reason or what
        // shows changes.)
        let reason = match state {
            State::Idle | State::Playing | State::Hidden => "",
            State::Fallback if self.track.gave_up => GAVE_UP,
            State::Connecting | State::Lost | State::Fallback => self.why.as_str(),
        };
        if self.state != state {
            self.since = Instant::now();
        }
        self.state = state;
        if self.reason != reason {
            reason.clone_into(&mut self.reason);
        }
        if self.decided != Some((state, showing)) {
            self.decided = Some((state, showing));
            if state == State::Hidden {
                // Nothing for the app to draw: what it is told stays until its Surface is
                // back.
                self.showing = showing;
                return;
            }
            let why = if state == State::Idle {
                "no feed".to_owned()
            } else {
                self.reason.clone()
            };
            self.show(showing, &why);
        }
    }

    fn show(&mut self, showing: Showing, reason: &str) {
        let (showing, reason) = if self.test_pattern {
            (Showing::TestPattern, "test pattern")
        } else {
            (showing, reason)
        };
        self.showing = showing;
        let f = &self.settings.fallback;
        let ev = AppEvent::Show {
            showing,
            logo: (showing == Showing::Logo).then(|| self.logo(f)).flatten(),
            slideshow: (showing == Showing::Slideshow)
                .then(|| self.find(&f.slideshow))
                .flatten(),
            slide_s: f.slide_s,
            rotation: self.rotation(),
            reason: reason.to_owned(),
        };
        if self.last_show.as_ref() != Some(&ev) {
            self.last_show = Some(ev.clone());
            self.events.push(ev);
        }
    }

    /// The fallback's logo: its own, else the site's (`logo.png`, `logo.jpg`); none: the
    /// app's.
    fn logo(&self, f: &Fallback) -> Option<PathBuf> {
        if !f.logo.trim().is_empty() {
            return self.find(&f.logo);
        }
        ["logo.png", "logo.jpg"].iter().find_map(|n| self.find(n))
    }

    /// A file or folder by its name in the media cache or the state folder, or by its
    /// full path inside one of them (the display service sends the files it checked as
    /// full paths); anything outside them, or a name that climbs out, is never looked for.
    fn find(&self, name: &str) -> Option<PathBuf> {
        let name = name.trim();
        let given = Path::new(name);
        if name.is_empty() {
            return None;
        }
        if given.is_absolute() {
            // Never climbing out; then inside a folder as given, or resolved (an app may
            // not be allowed to resolve its own data folder's links, Android's
            // /data/user/0).
            if given
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
                || !given.exists()
            {
                return None;
            }
            let inside = |p: &Path| {
                self.folders
                    .iter()
                    .any(|d| p.starts_with(d) || d.canonicalize().is_ok_and(|d| p.starts_with(d)))
            };
            let real = given.canonicalize().unwrap_or_else(|_| given.to_owned());
            // (A link out of the folders resolves outside them: refused.)
            return inside(&real).then(|| given.to_owned());
        }
        if given
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return None;
        }
        self.folders
            .iter()
            .map(|d| d.join(given))
            .find(|p| p.exists())
    }

    /// The picture laid out with the turn it has on the Surface: a new turn asked for
    /// moves it once the decoder shows it (at the feed's next keyframe), not before.
    fn place(&mut self) {
        let Some((picture, turn)) = self.picture else {
            return;
        };
        let view = View {
            rotation: turn,
            ..self.settings.view.clone()
        };
        let ev = place_event(self.surface, picture, &view);
        if self.last_place.as_ref() != Some(&ev) {
            self.last_place = Some(ev.clone());
            self.events.push(ev);
        }
    }
}

/// Where the picture goes, as the app lays it out.
pub fn place_event(surface: (u32, u32), picture: (u32, u32), v: &View) -> AppEvent {
    match view::place(surface, picture, v) {
        Some(p) => {
            let [x, y, w, h] = p.viewport;
            let [u0, v0, u1, v1] = p.uv;
            // The whole (turned) picture's rectangle, of which `uv` is shown in the
            // viewport.
            let (pw, ph) = (w / (u1 - u0).max(1e-6), h / (v1 - v0).max(1e-6));
            AppEvent::Place {
                clip: [x, y, w, h],
                picture: [x - u0 * pw, y - v0 * ph, pw, ph],
                rotation: p.rotation,
            }
        }
        None => AppEvent::Place {
            clip: [0.0; 4],
            picture: [0.0; 4],
            rotation: 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_display_proto::proto::Show;
    use std::time::Duration;

    fn shows(s: &mut Screen) -> Vec<Showing> {
        s.take_events()
            .into_iter()
            .filter_map(|e| match e {
                AppEvent::Show { showing, .. } => Some(showing),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_lost_feed_holds_the_last_picture_then_the_fallback() {
        let mut s = Screen::new((1920, 1080), vec![]);
        assert_eq!(shows(&mut s), [Showing::Black]);
        s.set_feed("BOOTH (Program)");
        assert_eq!(s.status().state, State::Connecting);
        s.picture((1920, 1080), 0);
        assert_eq!(s.status().state, State::Playing);
        let ev = s.take_events();
        assert!(ev.contains(&AppEvent::Place {
            clip: [0.0, 0.0, 1920.0, 1080.0],
            picture: [0.0, 0.0, 1920.0, 1080.0],
            rotation: 0
        }));
        s.lost("gone");
        assert_eq!(s.status().state, State::Lost);
        assert_eq!(shows(&mut s), [Showing::Last]);
        // Not yet: 5 s by default.
        s.tick(Instant::now());
        assert_eq!(s.status().state, State::Lost);
        s.tick(Instant::now() + Duration::from_secs(6));
        assert_eq!(s.status().state, State::Fallback);
        assert_eq!(shows(&mut s), [Showing::Logo]);
        // Back: the feed again.
        s.picture((1920, 1080), 0);
        assert_eq!(shows(&mut s), [Showing::Feed]);
    }

    /// Changing feeds, the reason the new one doesn't come is in the status with the old one's
    /// picture held; a feed that plays (received again on another path) goes on.
    #[test]
    fn a_new_feed_says_why_it_has_not_come() {
        let mut s = Screen::new((1920, 1080), vec![]);
        s.not_yet("no feed");
        assert_eq!(s.status().reason, "");
        s.set_feed("BOOTH (Program)");
        s.picture((1920, 1080), 0);
        s.not_yet("refused");
        let now = s.status();
        assert_eq!((now.state, now.reason.as_str()), (State::Playing, ""));
        s.set_feed("BOOTH (Other)");
        s.not_yet("refused");
        let now = s.status();
        assert_eq!(now.state, State::Connecting);
        assert_eq!(now.reason, "refused");
        assert_eq!(now.showing, Showing::Last);
    }

    #[test]
    fn a_feed_that_never_connects_falls_back_after_after_s_from_when_it_was_set() {
        // The desktop's case (idn-display's fallback tests): set, never found.
        let mut s = Screen::new((1920, 1080), vec![]);
        let t0 = Instant::now();
        s.set_feed_at("NOWHERE (Nothing)", t0);
        assert_eq!(s.status().state, State::Connecting);
        // Failing to reach it doesn't start the count again.
        s.lost_at("can't receive: no such source", t0 + Duration::from_secs(3));
        s.tick(t0 + Duration::from_millis(4900));
        assert_eq!(s.status().state, State::Connecting);
        assert_eq!(shows(&mut s).last(), Some(&Showing::Black));
        s.tick(t0 + Duration::from_secs(5));
        assert_eq!(s.status().state, State::Fallback);
        assert_eq!(s.status().reason, "can't receive: no such source");
        assert_eq!(shows(&mut s), [Showing::Logo]);
    }

    #[test]
    fn a_feed_lost_after_playing_falls_back_after_after_s_from_the_loss() {
        let mut s = Screen::new((1920, 1080), vec![]);
        let t0 = Instant::now();
        s.set_feed_at("BOOTH (Program)", t0);
        s.picture((1920, 1080), 0);
        assert_eq!(s.status().state, State::Playing);
        let lost = t0 + Duration::from_secs(60);
        s.lost_at("gone", lost);
        assert_eq!(s.status().state, State::Lost);
        s.tick(lost + Duration::from_millis(4900));
        assert_eq!(s.status().state, State::Lost);
        assert_eq!(shows(&mut s).last(), Some(&Showing::Last));
        s.tick(lost + Duration::from_secs(5));
        assert_eq!(s.status().state, State::Fallback);
        assert_eq!(shows(&mut s), [Showing::Logo]);
    }

    #[test]
    fn a_feed_with_no_surface_is_hidden_until_the_surface_is_back() {
        let mut s = Screen::new((1920, 1080), vec![]);
        let t0 = Instant::now();
        let at = |n| t0 + Duration::from_secs(n);
        s.set_feed_at("BOOTH (Program)", t0);
        s.picture((1920, 1080), 0);
        s.take_events();
        // The app in the background: hidden, however long, nothing for the app to draw.
        s.surface(false, at(1));
        assert_eq!(s.state(), State::Hidden);
        assert_eq!(s.showing(), Showing::Black);
        s.received(at(2));
        s.tick(at(600));
        assert_eq!(s.state(), State::Hidden);
        assert!(s.take_events().is_empty());
        // Back: the feed again, at once.
        s.surface(true, at(601));
        assert_eq!((s.state(), s.showing()), (State::Playing, Showing::Feed));
        assert!(s.take_events().is_empty(), "the app was told no different");
        // Lost while hidden: lost, then the fallback, as ever; back while hidden: hidden.
        s.surface(false, at(700));
        s.lost_at("gone", at(701));
        assert_eq!(s.state(), State::Lost);
        s.tick(at(706));
        assert_eq!(s.state(), State::Fallback);
        s.received(at(710));
        assert_eq!(s.state(), State::Hidden);
        assert_eq!(shows(&mut s).last(), Some(&Showing::Logo));
        s.surface(true, at(711));
        assert_eq!(s.state(), State::Playing);
        assert_eq!(shows(&mut s), [Showing::Feed]);
    }

    #[test]
    fn a_feed_first_received_with_no_surface_connects_once_it_is_back() {
        let mut s = Screen::new((1920, 1080), vec![]);
        let t0 = Instant::now();
        let at = |n| t0 + Duration::from_secs(n);
        s.surface(false, t0);
        assert_eq!(s.state(), State::Idle);
        s.set_feed_at("BOOTH (Program)", t0);
        assert_eq!(s.state(), State::Connecting);
        s.received(at(1));
        s.tick(at(60));
        assert_eq!(s.state(), State::Hidden);
        // Never seen: connecting until its first picture, `after_s` from now.
        s.surface(true, at(61));
        assert_eq!(s.state(), State::Connecting);
        s.tick(at(65));
        assert_eq!(s.state(), State::Connecting);
        s.picture((1920, 1080), 0);
        assert_eq!(s.state(), State::Playing);
        // One that goes before it is ever seen is missing from then.
        s.surface(false, at(70));
        s.set_feed_at("CAM-1 (Camera)", at(70));
        s.received(at(71));
        s.lost_at("gone", at(100));
        assert_eq!(s.state(), State::Connecting);
        s.tick(at(105));
        assert_eq!(s.state(), State::Fallback);
    }

    #[test]
    fn the_test_pattern_goes_and_what_was_shown_comes_back() {
        let mut s = Screen::new((1920, 1080), vec![]);
        s.set_feed("BOOTH (Program)");
        s.picture((1920, 1080), 0);
        s.take_events();
        s.test_pattern(true);
        assert_eq!(shows(&mut s), [Showing::TestPattern]);
        s.test_pattern(false);
        assert_eq!(shows(&mut s), [Showing::Feed]);
    }

    #[test]
    fn the_reconnect_cap_gives_up() {
        let mut s = Screen::new((1920, 1080), vec![]);
        let mut st: Settings =
            serde_json::from_str(r#"{"fallback": {"reconnect_cap": 3}}"#).unwrap();
        st.fallback.show = Show::Black;
        s.set_settings(st);
        s.set_feed("X (Y)");
        s.attempts(2);
        assert!(s.wants_feed());
        s.attempts(3);
        assert!(!s.wants_feed());
        assert!(s.status().gave_up);
        assert_eq!(s.status().state, State::Fallback);
        // A new feed starts again.
        s.set_feed("X (Y)");
        assert!(s.wants_feed());
    }

    #[test]
    fn the_logo_is_found_in_the_folders_and_never_outside_them() {
        let d = std::env::temp_dir().join(format!("idn-android-logo-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("logo.png"), b"x").unwrap();
        let s = Screen::new((1, 1), vec![d.clone()]);
        assert_eq!(s.logo(&Fallback::default()), Some(d.join("logo.png")));
        assert_eq!(s.find("../logo.png"), None);
        assert_eq!(s.find("/etc/passwd"), None);
        // The service's full paths, inside the folders: taken; outside: not.
        let real = d.join("logo.png").canonicalize().unwrap();
        assert_eq!(s.find(&real.to_string_lossy()), Some(real.clone()));
        let f = Fallback {
            logo: real.to_string_lossy().into_owned(),
            ..Default::default()
        };
        assert_eq!(s.logo(&f), Some(real));
        assert_eq!(s.find(&d.join("../x").to_string_lossy()), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_turned_picture_is_laid_out_with_its_sides_swapped() {
        let turned = |r| View {
            rotation: r,
            ..Default::default()
        };
        // A landscape picture a quarter turn on a portrait screen: it fills it.
        for r in [90, 270] {
            assert_eq!(
                place_event((1080, 1920), (1920, 1080), &turned(r)),
                AppEvent::Place {
                    clip: [0.0, 0.0, 1080.0, 1920.0],
                    picture: [0.0, 0.0, 1080.0, 1920.0],
                    rotation: r
                }
            );
        }
        // On a landscape screen: upright, fitted, bars left and right.
        assert_eq!(
            place_event((1920, 1080), (1920, 1080), &turned(90)),
            AppEvent::Place {
                clip: [656.25, 0.0, 607.5, 1080.0],
                picture: [656.25, 0.0, 607.5, 1080.0],
                rotation: 90
            }
        );
        // Upside down: the same place.
        assert_eq!(
            place_event((1920, 1080), (1920, 1080), &turned(180)),
            AppEvent::Place {
                clip: [0.0, 0.0, 1920.0, 1080.0],
                picture: [0.0, 0.0, 1920.0, 1080.0],
                rotation: 180
            }
        );
        // A wall's tile, turned: the whole turned picture over two portrait screens
        // side by side, this one the right half.
        let v: View = serde_json::from_value(serde_json::json!({
            "rotation": 90,
            "wall": {"rows": 1, "cols": 2, "row": 0, "col": 1}
        }))
        .unwrap();
        let AppEvent::Place { clip, picture, .. } = place_event((1080, 1920), (1920, 2160), &v)
        else {
            panic!()
        };
        assert_eq!(clip, [0.0, 0.0, 1080.0, 1920.0]);
        assert_eq!(picture, [-1080.0, 0.0, 2160.0, 1920.0]);
    }

    #[test]
    fn a_new_turn_moves_the_picture_once_the_decoder_shows_it() {
        let mut s = Screen::new((1080, 1920), vec![]);
        s.set_feed("BOOTH (Program)");
        s.picture((1920, 1080), 0);
        s.take_events();
        let mut st = Settings::default();
        st.view.rotation = 90;
        s.set_settings(st);
        assert_eq!(s.rotation(), 90);
        // The app's own pictures turn at once; the feed's stays where it is…
        let ev = s.take_events();
        assert!(
            ev.iter()
                .any(|e| matches!(e, AppEvent::Show { rotation: 90, .. })),
            "{ev:?}"
        );
        assert!(!ev.iter().any(|e| matches!(e, AppEvent::Place { .. })));
        s.picture((1920, 1080), 0);
        assert!(s.take_events().is_empty());
        // …until the decoder turns it.
        s.picture((1920, 1080), 90);
        assert_eq!(
            s.take_events(),
            [AppEvent::Place {
                clip: [0.0, 0.0, 1080.0, 1920.0],
                picture: [0.0, 0.0, 1080.0, 1920.0],
                rotation: 90
            }]
        );
        // A turn the API never allows counts as none.
        let mut st = Settings::default();
        st.view.rotation = 45;
        s.set_settings(st);
        assert_eq!(s.rotation(), 0);
    }

    #[test]
    fn a_wall_tile_lays_the_whole_picture_out_larger_than_the_screen() {
        let v: View = serde_json::from_value(serde_json::json!({
            "wall": {"rows": 1, "cols": 2, "row": 0, "col": 1}
        }))
        .unwrap();
        let AppEvent::Place { clip, picture, .. } = place_event((1920, 1080), (3840, 1080), &v)
        else {
            panic!()
        };
        assert_eq!(clip, [0.0, 0.0, 1920.0, 1080.0]);
        // The right half on this screen: the picture starts one screen to the left.
        assert_eq!(picture, [-1920.0, 0.0, 3840.0, 1080.0]);
    }
}
