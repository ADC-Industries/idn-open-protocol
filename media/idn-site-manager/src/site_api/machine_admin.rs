//! A machine's tags and pin, update offers, and the remote access setting, through the
//! link's API (idn-site-manager.md §SM.6.2, §SM.9, §SM.17.2). Each operation is written
//! once here (code review 2026-12): a handler checks its caller's role, reads its
//! request, calls one of these with the name the caller is audited under, and writes the
//! answer or [`ApiError`].

use super::ApiError;
use super::messages::off_workers;
use crate::link::server::{RemoteAccess, SiteManager};
use std::collections::BTreeMap;

/// `PUT /api/machines/{fp}/tags` (admins): the machine's tags, changed by `by`
/// ([`SiteManager::set_tags`]: checked, its status and settings follow); audited
/// `machine.tags` with what they were and are.
pub(crate) async fn machine_tags_set(
    sm: &SiteManager,
    fp: &str,
    tags: BTreeMap<String, String>,
    by: &str,
) -> Result<(), ApiError> {
    // (A machine on the LAN only: the tags it was given there, §SM.4.5.)
    let before = sm
        .machine_now(fp)
        .map(|m| m.tags)
        .or_else(|| sm.lan_tags().remove(fp));
    sm.set_tags(fp, tags.clone()).await?;
    sm.audit(
        by,
        fp,
        "machine.tags",
        serde_json::json!({ "from": before, "to": tags }),
    );
    Ok(())
}

/// `POST /api/machines/{fp}/pin {pinned}` (admins): the machine kept at its version, or
/// let go, by `by` (the update manager audits it; the pins file, and a withdraw on each
/// way). No such machine: 404.
pub(crate) async fn machine_pin(
    sm: &SiteManager,
    fp: String,
    pinned: bool,
    by: String,
) -> Result<(), ApiError> {
    off_workers(sm, move |sm| sm.updates().set_pin(&fp, pinned, &by)).await
}

/// What an update offer asks: a kept release, to which machines (`all`, a tag, a
/// machine), and when (`now`, `restart`).
pub(crate) struct OfferAsk {
    /// The product of the release.
    pub product: String,
    /// Its version.
    pub version: String,
    /// The machines it is offered to.
    pub scope: String,
    /// When they install it.
    pub when: String,
}

/// `POST /api/updates {product, version, scope?, when?}` (admins): the release offered by
/// `by` (a machine on the LAN is sent it there, waiting on its answer; on its link when
/// the LAN gives none): `{machines, via: {machine: lan | link}, unanswered, refused:
/// [{machine, why}]}`.
pub(crate) async fn updates_offer(
    sm: &SiteManager,
    ask: OfferAsk,
    by: String,
) -> Result<serde_json::Value, ApiError> {
    let o = off_workers(sm, move |sm| {
        sm.updates()
            .offer(&ask.product, &ask.version, &ask.scope, &ask.when, &by)
    })
    .await?;
    Ok(offer_answer(&o))
}

/// An offer's answer: the machines it went to (and which way; `held`: those of them
/// the link doesn't reach now, who get it when they connect), those sent it with no
/// answer in time (they may have taken it: their next report says), and those of its
/// scope it didn't go to, each with why.
fn offer_answer(o: &crate::updates::Offered) -> serde_json::Value {
    serde_json::json!({
        "machines": o.machines,
        "via": o.via,
        "held": o.held,
        "unanswered": o.unanswered,
        "refused": o
            .refused
            .iter()
            .map(|(m, why)| serde_json::json!({"machine": m, "why": why}))
            .collect::<Vec<_>>(),
    })
}

/// `PUT /api/remote-access` (admins; §SM.17.2): the whole setting changed by `by`
/// ([`SiteManager::set_remote_access`]: checked first, nothing changes when a part is
/// wrong; a DDNS or tunnel token left out stays). Audited `site.remote_access` with what
/// it was and is, tokens left out, a failure too. (The change is a store commit: off the
/// runtime's workers; the audit line where the handler runs, with its request's address.)
pub(crate) async fn remote_access_set(
    sm: &SiteManager,
    ra: RemoteAccess,
    by: &str,
) -> Result<(), ApiError> {
    let before = sm.remote_access();
    let r = off_workers(sm, move |sm| sm.set_remote_access(ra)).await;
    let after = sm.remote_access();
    sm.audit_result(
        by,
        "",
        "site.remote_access",
        serde_json::json!({ "from": before, "to": after }),
        r.as_ref().err().map(ToString::to_string).as_deref(),
    );
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An offer's answer names the machines it went to and why the others didn't get it.
    #[test]
    fn an_offers_answer() {
        let o = crate::updates::Offered {
            machines: vec!["Booth".into()],
            via: [("Booth".to_owned(), "link".to_owned())].into(),
            unanswered: vec!["Stage".into()],
            held: vec!["Booth".into()],
            refused: vec![("Lobby".into(), "pinned".into())],
        };
        assert_eq!(
            offer_answer(&o),
            serde_json::json!({
                "machines": ["Booth"],
                "via": {"Booth": "link"},
                "held": ["Booth"],
                "unanswered": ["Stage"],
                "refused": [{"machine": "Lobby", "why": "pinned"}],
            })
        );
    }
}
