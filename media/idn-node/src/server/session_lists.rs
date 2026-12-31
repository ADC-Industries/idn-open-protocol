//! What the desktop session tells the Node and the panel asks for: programs with sound, displays, encoders.

use super::requests::Req;
use super::*;

impl NodeCore {
    /// The panel shows "Programs' sound": the session runner (the session agent) is asked, through
    /// the status it polls, to list the programs with sound open, for the next minute.
    pub fn want_audio_apps(&self) {
        self.audio_apps.lock_ok().wanted_until = Some(Instant::now() + Duration::from_secs(60));
    }

    /// Whether the session runner is to list them now.
    pub fn audio_apps_wanted(&self) -> bool {
        self.audio_apps
            .lock_ok()
            .wanted_until
            .is_some_and(|t| Instant::now() < t)
    }

    /// The session runner's list.
    pub fn set_audio_apps(&self, list: Vec<(String, String, bool)>) {
        let mut a = self.audio_apps.lock_ok();
        a.list = list;
        a.at = Some(idn_common::epoch::secs());
    }

    /// The session runner's displays (`<display id name width height hz primary position
    /// connector/>`).
    pub fn set_displays(&self, list: Vec<Element>) {
        let mut a = self.audio_apps.lock_ok();
        a.displays = list;
        a.displays_at = Some(idn_common::epoch::secs());
    }

    /// The session runner's encoders (`<encoder processor codec by/>`).
    pub fn set_encoders(&self, list: Vec<Element>) {
        let mut a = self.audio_apps.lock_ok();
        a.encoders = list;
        a.encoders_at = Some(idn_common::epoch::secs());
    }

    /// `<encoders at?>…</encoders>`.
    pub fn encoders_element(&self) -> Element {
        let a = self.audio_apps.lock_ok();
        let mut e = Element::new("encoders");
        if let Some(t) = a.encoders_at {
            e = e.with_attr("at", &t.to_string());
        }
        for d in &a.encoders {
            e = e.with_child(d.clone());
        }
        e
    }

    /// `<displays at?>…</displays>`.
    pub fn displays_element(&self) -> Element {
        let a = self.audio_apps.lock_ok();
        let mut e = Element::new("displays");
        if let Some(t) = a.displays_at {
            e = e.with_attr("at", &t.to_string());
        }
        for d in &a.displays {
            e = e.with_child(d.clone());
        }
        e
    }

    /// `<audio_apps at?><app exe name playing/>…</audio_apps>`.
    pub fn audio_apps_element(&self) -> Element {
        self.audio_apps_now().element()
    }

    /// The session runner's programs with sound as they are now, and whether the panel
    /// wants them listed.
    pub(crate) fn audio_apps_now(&self) -> AudioAppsNow {
        let a = self.audio_apps.lock_ok();
        AudioAppsNow {
            at: a.at,
            wanted: a.wanted_until.is_some_and(|t| Instant::now() < t),
            list: a.list.clone(),
        }
    }

    /// The programs with sound open in the session runner's session (for the
    /// panel's "Programs' sound"): at most 200, names cut to 100 characters.
    pub(super) fn req_audio_apps(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        let cut = |v: Option<&str>| v.unwrap_or("").chars().take(100).collect::<String>();
        let list = m
            .children_named("app")
            .take(200)
            .map(|x| {
                (
                    cut(x.attr("exe")),
                    cut(x.attr("name")),
                    x.attr("playing") == Some("true"),
                )
            })
            .filter(|(exe, ..)| !exe.is_empty())
            .collect();
        self.set_audio_apps(list);
        rq.ok()
    }

    /// The session runner's displays (for "Local Video Sources"): at most 32, each
    /// attribute cut to 300 characters.
    pub(super) fn req_displays(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        let keep = [
            "id",
            "name",
            "width",
            "height",
            "hz",
            "primary",
            "position",
            "connector",
            "adapter",
        ];
        let list = m
            .children_named("display")
            .take(32)
            .filter(|d| d.attr("id").is_some_and(|i| !i.is_empty()))
            .map(|d| {
                let mut e = Element::new("display");
                for k in keep {
                    if let Some(v) = d.attr(k) {
                        e = e.with_attr(k, &v.chars().take(300).collect::<String>());
                    }
                }
                e
            })
            .collect();
        self.set_displays(list);
        rq.ok()
    }

    /// The encoders that work in the session (the Video page's formats): at most 32.
    pub(super) fn req_encoders(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        let list = m
            .children_named("encoder")
            .take(32)
            .filter_map(|d| {
                let p = d
                    .attr("processor")
                    .filter(|p| matches!(*p, "gpu" | "cpu"))?;
                let c = d
                    .attr("codec")
                    .filter(|c| matches!(*c, "h264" | "hevc" | "av1"))?;
                let by: String = d.attr("by").unwrap_or("").chars().take(40).collect();
                Some(
                    Element::new("encoder")
                        .with_attr("processor", p)
                        .with_attr("codec", c)
                        .with_attr("by", &by),
                )
            })
            .collect();
        self.set_encoders(list);
        rq.ok()
    }

    /// How the services this program runs for the session are doing (§N.14.4).
    pub(super) fn req_services_state(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        let states = m
            .children_named("service")
            .take(256)
            .filter_map(|x| {
                let st = BridgeState {
                    up: x.attr("up") == Some("true"),
                    restarts: x.attr("restarts").and_then(|v| v.parse().ok()).unwrap_or(0),
                    for_s: x.attr("for_s").and_then(|v| v.parse().ok()).unwrap_or(0),
                    line: x.attr("line").unwrap_or("").chars().take(300).collect(),
                    gave_up: x.attr("gave_up") == Some("true"),
                    again_in_s: x.attr("again_in_s").and_then(|v| v.parse().ok()),
                    crashes: x.attr("crashes").and_then(|v| v.parse().ok()).unwrap_or(0),
                    restarts_in_window: x
                        .attr("restarts_in_window")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0),
                    crashes_in_window: x
                        .attr("crashes_in_window")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0),
                    window_s: x.attr("window_s").and_then(|v| v.parse().ok()).unwrap_or(0),
                    last_exit: x
                        .attr("last_exit")
                        .map(|v| v.chars().take(60).collect::<String>()),
                    last_ran_s: x.attr("last_ran_s").and_then(|v| v.parse().ok()),
                };
                Some((x.attr("id")?.to_owned(), st))
            })
            .collect();
        // `here="false"`: the runner stopped them (its session not the one in front): its
        // last states go, or they hid those of the runner that has them now.
        let here = m.attr("here") != Some("false");
        if let Some(c) = self.clients.lock_ok().get_mut(&cid) {
            c.services = here.then_some(states);
        }
        rq.ok()
    }
}
