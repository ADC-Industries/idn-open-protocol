//! What a machine reported when it was offered a release, and so whether what it reports now
//! came after the offer: an earlier try of the same version reads the same.

use super::*;

/// How long after its answer to an offer a machine's report counts as made after it, the same
/// as before or not: the one that goes out as it answers may still say how the last try went.
const REPORTED_AFTER_MS: i64 = 2_000;

/// A machine's report of its update, as far as one tells from another.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Said {
    state: String,
    version: String,
    error: String,
}

impl Said {
    fn of(f: &UpdateFacts) -> Said {
        let (state, version) = f.update.clone().unwrap_or_default();
        Said {
            state,
            version,
            error: f.error.clone(),
        }
    }
}

/// Whether a machine reports that its update didn't go in, or was taken back.
fn has_failed(facts: &UpdateFacts) -> bool {
    facts
        .update
        .as_ref()
        .is_some_and(|(s, _)| matches!(s.as_str(), "failed" | "rolled_back"))
}

/// What each way said of a machine as it was offered a release (kept with the rollout).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct AtOffer {
    /// By the way's name; `None`: it said something else since, and all it says counts.
    ways: BTreeMap<String, Option<Said>>,
    /// When it was offered it on the LAN (ms since 1970). Not for an offer held for the link:
    /// the machine may get that one long after, and report meanwhile.
    lan_ms: Option<i64>,
}

impl AtOffer {
    /// What `ways` say of machine `fp` now.
    pub(super) fn now(ways: &[Arc<dyn UpdateWay>], fp: &str) -> AtOffer {
        let mut at = AtOffer::default();
        for w in ways {
            let facts = w.machines().into_iter().find(|(f, _)| f == fp);
            at.note(w.name(), &facts.map(|(_, f)| f).unwrap_or_default());
        }
        at
    }

    /// `way` said `facts` of it before the offer.
    pub(super) fn note(&mut self, way: &str, facts: &UpdateFacts) {
        self.ways.insert(way.to_owned(), Some(Said::of(facts)));
    }

    /// The offer went out on the LAN, and was answered or given up, now.
    pub(super) fn on_lan_now(&mut self) {
        self.lan_ms = Some(now_ms());
    }

    /// Whether `facts`, which `way` gives now, came after the offer: it says something else
    /// than then, or has since; or it came on the LAN long enough after. On a way not known of
    /// then, a failure may be an earlier try's (a machine that was away reports its last one as
    /// it starts): it is noted as said before, and counts once it changes. Anything else there
    /// came after.
    pub(super) fn since(&mut self, way: &str, facts: &UpdateFacts) -> bool {
        let Some(at) = self.ways.get_mut(way) else {
            let failed = has_failed(facts);
            self.ways
                .insert(way.to_owned(), failed.then(|| Said::of(facts)));
            return !failed;
        };
        let later = facts
            .heard_ms
            .zip(self.lan_ms)
            .is_some_and(|(heard, offered)| heard > offered + REPORTED_AFTER_MS);
        if later || at.as_ref().is_some_and(|was| *was != Said::of(facts)) {
            *at = None;
        }
        at.is_none()
    }
}
