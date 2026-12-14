//! The events the app hears (`IdnDisplay.setListener`), each a JSON object with `t`: one
//! list ([`EVENTS`]) for the screen's ([`AppEvent`]), its `status` and the site's
//! ([`SiteEvent`]). The Kotlin API's KDoc, `docs/ANDROID.md`'s table and the demo app
//! name the same ones; the tests below hold them to this list.

use crate::screen::AppEvent;
use idn_display_proto::proto::Status;
use serde_json::{Value as Json, json};
use std::path::PathBuf;

/// Every event's `t`, in the order the docs give them.
pub const EVENTS: &[&str] = &[SHOW, IDENTIFY, PLACE, THUMBNAIL_WANTED, STATUS, SITE];

/// What is on the screen ([`AppEvent::Show`]).
pub const SHOW: &str = "show";
/// The screen's number and name to show large ([`AppEvent::Identify`]).
pub const IDENTIFY: &str = "identify";
/// Where the picture goes ([`AppEvent::Place`]).
pub const PLACE: &str = "place";
/// A thumbnail wanted ([`AppEvent::Thumbnail`]).
pub const THUMBNAIL_WANTED: &str = "thumbnail_wanted";
/// The screen's status and figures ([`status_event`]).
pub const STATUS: &str = "status";
/// Joining, trust and files ([`SiteEvent`]).
pub const SITE: &str = "site";

/// The `t` of a screen event (as it serializes).
pub fn app_event_name(e: &AppEvent) -> &'static str {
    match e {
        AppEvent::Show { .. } => SHOW,
        AppEvent::Identify { .. } => IDENTIFY,
        AppEvent::Place { .. } => PLACE,
        AppEvent::Thumbnail { .. } => THUMBNAIL_WANTED,
    }
}

/// The screen's status for the app: `{"t": "status", "status": …}`.
pub fn status_event(status: &Status) -> Json {
    json!({"t": STATUS, "status": status})
}

/// What happened with the device's site: each is `{"t": "site", …}` with one key saying
/// what.
#[derive(Debug, Clone, PartialEq)]
pub enum SiteEvent {
    /// Joined with a join token (`joined: "token"`), the link's status then (`link`).
    JoinedByToken { link: Json },
    /// The site was left (`left: true`).
    Left,
    /// The trust connection's state changed (`trust`: `{state, …}`, the Node's names).
    Trust(Json),
    /// A file the Site Manager sent is in the media cache (`file`: `{id, name, path}`).
    File {
        id: String,
        name: String,
        path: PathBuf,
    },
    /// A file couldn't be put in the media cache (`file_error`: why).
    FileError(String),
}

impl SiteEvent {
    /// The event as the app gets it.
    pub fn to_json(&self) -> Json {
        match self {
            SiteEvent::JoinedByToken { link } => {
                json!({"t": SITE, "joined": "token", "link": link})
            }
            SiteEvent::Left => json!({"t": SITE, "left": true}),
            SiteEvent::Trust(t) => json!({"t": SITE, "trust": t}),
            SiteEvent::File { id, name, path } => {
                json!({"t": SITE, "file": {"id": id, "name": name, "path": path}})
            }
            SiteEvent::FileError(e) => json!({"t": SITE, "file_error": e}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_display_proto::proto::Showing;

    /// One of each screen event (a new variant fails to compile in
    /// [`app_event_name`] first).
    fn every_app_event() -> Vec<AppEvent> {
        vec![
            AppEvent::Show {
                showing: Showing::Logo,
                logo: None,
                slideshow: None,
                slide_s: 8,
                rotation: 0,
                reason: String::new(),
            },
            AppEvent::Identify {
                lines: vec!["1".into()],
                seconds: 5.0,
            },
            AppEvent::Place {
                clip: [0.0; 4],
                picture: [0.0; 4],
                rotation: 0,
            },
            AppEvent::Thumbnail { id: 1, width: 320 },
        ]
    }

    #[test]
    fn every_event_says_its_listed_t() {
        for e in every_app_event() {
            let j = serde_json::to_value(&e).unwrap();
            assert_eq!(j["t"], app_event_name(&e), "{j}");
            assert!(EVENTS.contains(&app_event_name(&e)));
        }
        assert_eq!(status_event(&Status::default())["t"], STATUS);
        for e in [
            SiteEvent::JoinedByToken { link: json!({}) },
            SiteEvent::Left,
            SiteEvent::Trust(json!({"state": "pending"})),
            SiteEvent::File {
                id: "1".into(),
                name: "logo.png".into(),
                path: "/x/logo.png".into(),
            },
            SiteEvent::FileError("full".into()),
        ] {
            let j = e.to_json();
            assert_eq!(j["t"], SITE, "{j}");
        }
    }

    #[test]
    fn the_docs_the_kotlin_api_and_the_demo_name_every_event() {
        let docs = include_str!("../../../docs/ANDROID.md");
        let kdoc = include_str!("../android/src/org/idn/android/IdnDisplay.kt");
        let demo = include_str!("../android/demo/src/org/idn/android/demo/DemoActivity.kt");
        for t in EVENTS {
            assert!(
                docs.contains(&format!("| `{t}` |")),
                "docs/ANDROID.md's Events table lacks `{t}`"
            );
            assert!(
                kdoc.contains(&format!(" * - `{t}`:")),
                "IdnDisplay.kt's KDoc lacks `{t}`"
            );
            assert!(
                demo.contains(&format!("\"{t}\" ->")),
                "DemoActivity.kt doesn't handle `{t}`"
            );
        }
        // And names no other: the table's rows are the list.
        let table: Vec<&str> = docs
            .split("## Events")
            .nth(1)
            .and_then(|s| s.split("\n## ").next())
            .unwrap_or("")
            .lines()
            .filter_map(|l| l.strip_prefix("| `")?.split('`').next())
            // (Not the header's `t`.)
            .filter(|t| *t != "t")
            .collect();
        assert_eq!(table, EVENTS);
    }
}
