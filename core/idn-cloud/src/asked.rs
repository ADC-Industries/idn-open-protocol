//! A restore as a person or a program asks for it ([`Asked`]), read and checked in one
//! place: the Site Manager's API, the item it sends a machine and that machine's Node all
//! take the same words and refuse the same way.

use crate::restore::Mode;
use serde_json::{Value, json};

/// What is asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// What a restore would do: nothing is changed.
    Look,
    /// The restore itself.
    Start(Mode),
    /// The look or restore running ended.
    Stop,
}

impl Act {
    pub fn name(self) -> &'static str {
        match self {
            Act::Look => "look",
            Act::Start(_) => "start",
            Act::Stop => "stop",
        }
    }

    /// What becomes of what is here, for a restore.
    pub fn mode(self) -> Option<Mode> {
        match self {
            Act::Start(m) => Some(m),
            _ => None,
        }
    }
}

/// A restore as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub act: Act,
    /// The copy: its job's name ("" only for a stop).
    pub job: String,
    /// Whose copy, as the asker names the machine ("" not said).
    pub machine: String,
    /// As of the end of this day (`YYYY-MM-DD`); `None`: the copy as it is now.
    pub as_of: Option<String>,
    /// The machine's folder in the destination the copy is read from, as
    /// [`crate::sources::list`] names it: another machine's, whose place this one takes
    /// (""; the default: its own).
    pub from: String,
    /// The folder here a program's copy is restored into, for a program that has not run
    /// on this machine yet and so not said where its folder is ("" the one it said).
    pub to: String,
    /// Bytes left free on the disk here (`None`: [`crate::Timing::keep_free`]).
    pub keep_free: Option<u64>,
    /// Every file here of the copy's size is read whole, whatever is known of its content
    /// ([`crate::restore::Known::check_files`]).
    pub check_files: bool,
}

/// Whether `s` is a day written `YYYY-MM-DD`.
fn day_ok(s: &str) -> bool {
    let b = s.as_bytes();
    let dashes = b.len() == 10 && b[4] == b'-' && b[7] == b'-';
    dashes
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
        && crate::backup::days_since_1970(s).is_some()
}

/// The library's items named in `v`'s `"items"` (their ids).
pub fn items(v: &Value) -> Result<Vec<String>, String> {
    v["items"]
        .as_array()
        .and_then(|l| {
            l.iter()
                .map(|i| i.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| "items: the items' ids, those to come first".into())
}

impl Asked {
    /// `{"do": "look" | "start" | "stop", "job", "machine"?, "mode"? (a start's: "merge" |
    /// "replace"), "as_of"? (a day; `null` or "": as it is now), "from"? (another machine's
    /// folder in the destination), "to"? (a full path), "keep_free"? (bytes),
    /// "check_files"? (true: every file here read whole)}`.
    pub fn parse(v: &Value) -> Result<Asked, String> {
        let text = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        let act = match text("do").as_str() {
            "look" => Act::Look,
            "start" => Act::Start(
                Mode::from_name(&text("mode"))
                    .ok_or("mode: merge or replace (what becomes of what is here)")?,
            ),
            "stop" => Act::Stop,
            _ => return Err("do: look, start or stop".into()),
        };
        let as_of = match &v["as_of"] {
            Value::Null => None,
            Value::String(s) if s.trim().is_empty() => None,
            Value::String(s) if day_ok(s.trim()) => Some(s.trim().to_owned()),
            _ => return Err("as_of: a day, written YYYY-MM-DD".into()),
        };
        let job = text("job");
        if job.is_empty() && act != Act::Stop {
            return Err("job: the copy to restore (site, library, recordings-…)".into());
        }
        let from = text("from");
        if !from.is_empty() && !crate::backup::folder_name_ok(&from) {
            return Err("from: a machine's folder's name in the remote".into());
        }
        let keep_free = match &v["keep_free"] {
            Value::Null => None,
            n => Some(
                n.as_u64()
                    .ok_or("keep_free: bytes left free on the disk here")?,
            ),
        };
        let check_files = match &v["check_files"] {
            Value::Null => false,
            b => b
                .as_bool()
                .ok_or("check_files: true or false (every file here read whole)")?,
        };
        Ok(Asked {
            act,
            job,
            machine: text("machine"),
            as_of,
            from,
            to: text("to"),
            keep_free,
            check_files,
        })
    }

    /// As [`Asked::parse`] reads it, the machine left out (it is sent to that one).
    pub fn to_json(&self) -> Value {
        let mut v = match self.act {
            Act::Look => json!({"do": "look", "job": self.job, "as_of": self.as_of}),
            Act::Start(m) => json!({"do": "start", "job": self.job, "mode": m.name(),
                "as_of": self.as_of}),
            Act::Stop => return json!({"do": "stop"}),
        };
        for (k, x) in [("from", &self.from), ("to", &self.to)] {
            if !x.is_empty() {
                v[k] = json!(x);
            }
        }
        if let Some(n) = self.keep_free {
            v["keep_free"] = json!(n);
        }
        if self.check_files {
            v["check_files"] = json!(true);
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restore_is_asked_plainly() {
        let v = json!({"do": "start", "job": "library", "machine": "Stage PC (3fa9c1)",
            "mode": "replace", "as_of": "2030-01-02"});
        let a = Asked::parse(&v).unwrap();
        assert_eq!(
            (a.act, a.as_of.as_deref()),
            (Act::Start(Mode::Replace), Some("2030-01-02"))
        );
        // As sent on: the same, but whose it is.
        let sent = Asked::parse(&a.to_json()).unwrap();
        assert_eq!(
            sent,
            Asked {
                machine: String::new(),
                ..a
            }
        );
        let refused = |v: Value| Asked::parse(&v).unwrap_err();
        // A start says what becomes of what is here: no mode, no start.
        assert!(refused(json!({"do": "start", "job": "site"})).starts_with("mode:"));
        assert!(
            refused(json!({"do": "start", "job": "site", "mode": "both"})).starts_with("mode:")
        );
        assert!(refused(json!({"do": "go", "job": "site"})).starts_with("do:"));
        assert!(refused(json!({"do": "look"})).starts_with("job:"));
        for bad in [
            json!("last week"),
            json!("2030-13-01"),
            json!("2030-1-2"),
            json!("20300102"),
            json!("2030-01-\u{e9}"),
            json!(20300102),
        ] {
            let e = refused(json!({"do": "look", "job": "site", "as_of": bad}));
            assert!(e.starts_with("as_of:"), "{bad}: {e}");
        }
        // A look needs no mode, a stop nothing.
        for now in [json!(""), Value::Null] {
            let a = Asked::parse(&json!({"do": "look", "job": "site", "as_of": now})).unwrap();
            assert_eq!((a.act, a.as_of), (Act::Look, None));
        }
        // Another machine's copy, into a folder said, sent on as asked.
        let a = Asked::parse(&json!({"do": "look", "job": "settings-desk",
            "from": "Old PC (aa11bb)", "to": "/srv/desk", "keep_free": 5, "check_files": true}))
        .unwrap();
        assert_eq!(Asked::parse(&a.to_json()), Ok(a));
        let e = refused(json!({"do": "look", "job": "library", "from": "../x"}));
        assert!(e.starts_with("from:"), "{e}");
        let stop = Asked::parse(&json!({"do": "stop"})).unwrap();
        assert_eq!(stop.to_json(), json!({"do": "stop"}));
    }
}
