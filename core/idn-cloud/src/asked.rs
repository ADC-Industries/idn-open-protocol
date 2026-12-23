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

impl Asked {
    /// `{"do": "look" | "start" | "stop", "job", "machine"?, "mode"? (a start's: "merge" |
    /// "replace"), "as_of"? (a day; `null` or "": as it is now)}`.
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
        Ok(Asked {
            act,
            job,
            machine: text("machine"),
            as_of,
        })
    }

    /// As [`Asked::parse`] reads it, the machine left out (it is sent to that one).
    pub fn to_json(&self) -> Value {
        match self.act {
            Act::Look => json!({"do": "look", "job": self.job, "as_of": self.as_of}),
            Act::Start(m) => json!({"do": "start", "job": self.job, "mode": m.name(),
                "as_of": self.as_of}),
            Act::Stop => json!({"do": "stop"}),
        }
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
        let stop = Asked::parse(&json!({"do": "stop"})).unwrap();
        assert_eq!(stop.to_json(), json!({"do": "stop"}));
    }
}
