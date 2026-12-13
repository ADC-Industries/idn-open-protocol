//! A relayed key request's answer (idn-node.md §N.42.3), as the relay and the authority
//! both know it.

use crate::xml::Element;

/// Where a relayed pairing stands, as the relay sees it ([`super::Enrollment::
/// key_status`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyStatus {
    /// Waiting for the host. `code_wrong`: the site said the code typed with it was wrong
    /// (the client may try again; this request still waits for a person's approval).
    Waiting {
        /// The typed code was refused.
        code_wrong: bool,
    },
    /// Answered (taken once): the key, or why not.
    Answered(KeyGrant),
}

/// The answer to a relayed request, as the relay gets it ([`super::Enrollment::
/// key_answer`]): approved with the key, or refused with why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyGrant {
    /// Approved: the key follows.
    pub approved: bool,
    /// The key's id (to revoke it by); empty when refused.
    pub id: String,
    /// The key itself (`idn1.…`); empty when refused.
    pub key: String,
    /// Its scope (`control`, `read`, …).
    pub scope: String,
    /// Its audience engine (`app:myapp`).
    pub engine: String,
    /// Why not (refused, or the request ended unanswered).
    pub error: String,
}

impl KeyGrant {
    /// A refusal.
    pub fn refused(why: &str) -> KeyGrant {
        KeyGrant {
            approved: false,
            id: String::new(),
            key: String::new(),
            scope: String::new(),
            engine: String::new(),
            error: why.to_owned(),
        }
    }

    #[doc(hidden)]
    pub fn from_element(m: &Element) -> KeyGrant {
        let a = |k: &str| m.attr(k).unwrap_or("").to_owned();
        KeyGrant {
            approved: m.attr("ok") == Some("true"),
            id: a("id"),
            key: a("key"),
            scope: a("scope"),
            engine: a("engine"),
            error: a("error"),
        }
    }

    #[doc(hidden)]
    pub fn element(&self, req: &str) -> Element {
        let e = Element::new("idn_key_result")
            .with_attr("req", req)
            .with_attr("ok", if self.approved { "true" } else { "false" });
        if self.approved {
            e.with_attr("id", &self.id)
                .with_attr("key", &self.key)
                .with_attr("scope", &self.scope)
                .with_attr("engine", &self.engine)
        } else {
            e.with_attr("error", &self.error)
        }
    }
}
