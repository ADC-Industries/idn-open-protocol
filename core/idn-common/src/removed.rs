//! A machine removed from its site that is left on and keeps asking for its link, on
//! whichever door: said once in a while, in plain words, not at each try.

use crate::sync::LockOk as _;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often a removed machine that keeps asking for a link is said in the log.
const SAID_EVERY: Duration = Duration::from_secs(600);

/// A link refused with `why` from `remote` (`IP:PORT`), where that is a removed machine
/// asking again (its certificate is revoked): the line to say, `Some(None)` when it was
/// said within [`SAID_EVERY`], on this door or another of this process; `None` for any
/// other refusal. `site`: the name its machines pick the site by on a door several sites
/// share, the same for each of the site's doors; empty where the site has a door of its own
/// (two such sites in one process share the line for machines of one name behind one
/// address). (A removed machine left on tries every few seconds, and each try was
/// logged as an unexpected error.)
pub fn removed_asks(site: &str, remote: &str, why: &str) -> Option<Option<String>> {
    static SAID: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());
    let (_, of) = why.split_once("certificate of ")?;
    let (name, _) = of.rsplit_once(" is revoked")?;
    let address = remote.rsplit_once(':').map_or(remote, |(a, _)| a);
    let mut said = SAID.lock_ok();
    let now = Instant::now();
    said.retain(|_, at| now.duration_since(*at) < SAID_EVERY);
    let key = format!("{site} {address} {name}");
    if said.contains_key(&key) {
        return Some(None);
    }
    said.insert(key, now);
    Some(Some(format!(
        "{name}, removed from this site, still asks for a link from {address}: refused (said \
         again in {} min at the earliest)",
        SAID_EVERY.as_secs() / 60
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removed_machine_asking_again_is_said_once_in_a_while() {
        let why = "unexpected error: certificate of Annex PC is revoked";
        let first = removed_asks("a", "203.0.113.9:50001", why)
            .unwrap()
            .unwrap();
        assert!(
            first.contains("Annex PC") && first.contains("203.0.113.9"),
            "{first}"
        );
        assert!(
            !first.contains("unexpected") && !first.contains("50001"),
            "{first}"
        );
        // Its next tries, from other ports and on the other door (whose error says more
        // around it): nothing more for now.
        assert_eq!(removed_asks("a", "203.0.113.9:50002", why), Some(None));
        let quic = "the cryptographic handshake failed: error 48: unexpected error: \
                    certificate of Annex PC is revoked";
        assert_eq!(removed_asks("a", "203.0.113.9:50003", quic), Some(None));
        // One of the same name removed from another site, at the same address: said.
        assert!(matches!(
            removed_asks("b", "203.0.113.9:50003", why),
            Some(Some(_))
        ));
        // Any other refusal is said as it is.
        assert_eq!(
            removed_asks("a", "203.0.113.9:50004", "TLS took too long"),
            None
        );
    }
}
