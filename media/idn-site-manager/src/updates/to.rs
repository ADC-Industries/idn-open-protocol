//! Which machines an update goes to, as both APIs and a host name them.

use crate::SiteError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The machines an update is sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(into = "Value", try_from = "Value")]
#[schemars(with = "Value")]
pub enum To {
    /// Every machine of the site an update reaches (`all`), pinned ones left out.
    All,
    /// One machine, by its fingerprint (`machine:<fingerprint>`), pinned or not.
    Machine(String),
    /// Every machine with a tag (`tag:<key>=<value>`), pinned ones left out.
    Tag(String, String),
    /// These machines, by their fingerprints, in this order; pinned or not.
    These(Vec<String>),
}

impl To {
    /// `to` as sent: a list of fingerprints, or one of the texts `all`,
    /// `machine:<fingerprint>` and `tag:<key>=<value>`. Nothing: no machine
    /// ([`Updates::send`](super::Updates::send) refuses it).
    pub fn from_json(v: &Value) -> Result<To, SiteError> {
        const WHICH: &str =
            "to is a list of fingerprints, or all, machine:<fingerprint> or tag:<key>=<value>";
        match v {
            Value::Null => Ok(To::These(Vec::new())),
            Value::String(s) => To::from_text(s).ok_or_else(|| WHICH.into()),
            Value::Array(list) => list
                .iter()
                .map(|x| x.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .map(To::These)
                .ok_or_else(|| WHICH.into()),
            _ => Err(WHICH.into()),
        }
    }

    fn from_text(s: &str) -> Option<To> {
        if s == "all" {
            return Some(To::All);
        }
        if let Some(fp) = s.strip_prefix("machine:") {
            return Some(To::Machine(fp.to_owned()));
        }
        let (k, v) = s.strip_prefix("tag:")?.split_once('=')?;
        Some(To::Tag(k.to_owned(), v.to_owned()))
    }

    /// As it is sent and audited ([`from_json`](Self::from_json) reads it back).
    pub fn to_json(&self) -> Value {
        match self {
            To::All => json!("all"),
            To::Machine(fp) => json!(format!("machine:{fp}")),
            To::Tag(k, v) => json!(format!("tag:{k}={v}")),
            To::These(list) => json!(list),
        }
    }
}

impl From<To> for Value {
    fn from(to: To) -> Value {
        to.to_json()
    }
}

impl TryFrom<Value> for To {
    type Error = SiteError;
    fn try_from(v: Value) -> Result<To, SiteError> {
        To::from_json(&v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every form reads back as it is written; anything else is refused.
    #[test]
    fn the_forms_of_to() {
        for (v, to) in [
            (json!("all"), To::All),
            (json!("machine:aa"), To::Machine("aa".into())),
            (json!("tag:plant=PD"), To::Tag("plant".into(), "PD".into())),
            (
                json!(["aa", "bb"]),
                To::These(vec!["aa".into(), "bb".into()]),
            ),
        ] {
            assert_eq!(To::from_json(&v).unwrap(), to);
            assert_eq!(to.to_json(), v);
        }
        assert_eq!(To::from_json(&Value::Null).unwrap(), To::These(Vec::new()));
        for bad in [json!("some"), json!("tag:plant"), json!([1]), json!(7)] {
            assert!(To::from_json(&bad).is_err(), "{bad}");
        }
    }
}
