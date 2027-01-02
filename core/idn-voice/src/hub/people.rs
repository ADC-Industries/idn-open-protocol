//! People the site's program signs in (§V.13.9): a session identity for a client that is
//! neither a handset nor a site user (a dispatcher in a browser, a driver on a shared
//! tablet), with a credential of its own for a while; the channels it is put in, to talk
//! or to listen only; its default talk channel; and the direct-talk rules an assignment
//! (a person's, a driver's) sets.

use super::handsets::same;
use super::*;
use crate::model::{ChannelGrant, Driver, Person, Reach};
use idn_open_protocol::hash::sha256_hex;
use idn_open_protocol::random;

/// What a person's credential starts with: `idnp1.<record's credential id>.<secret>`.
pub const PERSON_PREFIX: &str = "idnp1.";
/// People a site keeps at most.
const MAX_PEOPLE: usize = 10_000;

/// Why a person's sessions end.
const REPLACED: &str = "your sign-in was replaced";
const WITHDRAWN: &str = "your sign-in was withdrawn";
pub(super) const EXPIRED: &str = "your sign-in expired";

/// What finds a person's record from its credential: never the program's own id.
fn new_cred_id() -> String {
    format!("p{}", random::token_b32(5))
}

/// A credential: what finds the record, and 256 secret bits.
fn new_credential(cred_id: &str) -> String {
    format!("{PERSON_PREFIX}{cred_id}.{}", random::token_b32(32))
}

/// Whether `rule` (whom someone may reach directly, as their assignment says) lets them
/// reach `target` (a key): anyone; only people with the dispatch permission (every
/// session of the target has it; none on: left to the caller's "isn't on"); nobody.
/// Someone with the dispatch permission reaches anyone.
pub(super) fn reaches(st: &State, me: &Who, rule: Option<Reach>, target: &str) -> bool {
    if is_dispatch(me, &st.settings) {
        return true;
    }
    match rule {
        None | Some(Reach::Anyone) => true,
        Some(Reach::Nobody) => false,
        Some(Reach::Dispatch) => st
            .sessions
            .values()
            .filter(|x| x.who.answers_to(target))
            .all(|x| is_dispatch(&x.who, &st.settings)),
    }
}

/// The id of `who`'s default talk channel (its assignment's, by name, any case) among the
/// channels it may be in now; `None` where it has none or that channel isn't one of them.
pub(super) fn talk_default_id(st: &State, who: &Who) -> Option<u32> {
    let name = who.talk_default.as_deref()?.trim();
    st.channels
        .values()
        .find(|c| c.name.eq_ignore_ascii_case(name))
        .filter(|c| may(who, c, false).is_some())
        .map(|c| c.id)
}

/// The `channels` message for `who`: the channels it may enter, and its default talk
/// channel found again among them.
pub(super) fn channels_message(st: &State, who: &Who) -> Value {
    json!({
        "t": "channels",
        "channels": Hub::channel_list(st, who),
        "talk_default": talk_default_id(st, who),
    })
}

/// The `settings` a session is told it has: its own, and `instant_fixed` where its
/// assignment fixes who may talk to it straight away.
pub(super) fn settings_json(who: &Who, own: &UserSettings) -> Value {
    match who.direct.instant_from {
        Some(fixed) => json!({"instant_from": fixed, "instant_fixed": true}),
        None => json!({"instant_from": own.instant_from}),
    }
}

impl Hub {
    /// The channels an assignment names, as they are now (by name, any case): those it is
    /// put in, and of those the ones it listens in only.
    pub(super) fn assigned(&self, chans: &[ChannelGrant]) -> (Vec<u32>, Vec<u32>) {
        let (mut granted, mut listen) = (Vec::new(), Vec::new());
        if chans.is_empty() {
            return (granted, listen);
        }
        // (Found by name in one pass: each name looked for among all the channels, on a
        // site with many of both, held the hub's lock for long.)
        let mut ids: HashMap<String, u32> = HashMap::new();
        for c in self.st.lock_ok().channels.values() {
            ids.entry(c.name.to_ascii_lowercase()).or_insert(c.id);
        }
        for g in chans {
            if let Some(&id) = ids.get(&g.name.trim().to_ascii_lowercase()) {
                granted.push(id);
                if !g.talk {
                    listen.push(id);
                }
            }
        }
        for l in [&mut granted, &mut listen] {
            l.sort_unstable();
            l.dedup();
        }
        (granted, listen)
    }

    /// Who a person's session is: the name the program gave, `person:<id>` its key, its
    /// roles and channels, the dispatch permission if given. Never an administrator,
    /// never a site user's identity.
    pub fn person_who(&self, p: &Person) -> Who {
        let a = &p.assigned;
        let (granted, listen_only) = self.assigned(&a.channels);
        Who {
            name: a.name.clone(),
            ident: Some(format!("person:{}", a.id)),
            user: true,
            roles: a.roles.clone(),
            granted,
            listen_only,
            person: Some(PersonTag {
                id: a.id.clone(),
                secret: p.secret_sha256.clone(),
            }),
            host_dispatch: p.dispatch,
            talk_default: a.talk_default.clone(),
            direct: a.direct,
            ..Default::default()
        }
    }

    /// The person a credential (`idnp1.…`) is, while it works (not withdrawn, replaced or
    /// past its time).
    pub fn person_by_credential(&self, token: &str) -> Option<Person> {
        let rest = token.strip_prefix(PERSON_PREFIX)?;
        let (cred_id, _) = rest.split_once('.')?;
        let given = sha256_hex(token.as_bytes());
        let people = self.people.lock_ok();
        let p = people.values().find(|p| p.cred_id == cred_id)?;
        let ok = p.expires_ms > now_ms() && same(&p.secret_sha256, &given);
        ok.then(|| p.clone())
    }

    /// Whether person `tag`'s record still has the credential it signed in with, and it
    /// works (under `people`, held by the caller).
    pub(super) fn person_live(people: &BTreeMap<String, Person>, tag: &PersonTag) -> bool {
        people
            .get(&tag.id)
            .is_some_and(|p| p.expires_ms > now_ms() && same(&p.secret_sha256, &tag.secret))
    }

    fn person_sessions(st: &State, id: &str) -> Vec<Sid> {
        st.sessions
            .iter()
            .filter(|(_, s)| s.who.person.as_ref().is_some_and(|p| p.id == id))
            .map(|(k, _)| *k)
            .collect()
    }

    /// Ends the sessions of person `id` (every one, or those signed in with another
    /// credential than `but`).
    fn person_end(&self, id: &str, but: Option<&str>, why: &str) {
        let mut st = self.st.lock_ok();
        for sid in Self::person_sessions(&st, id) {
            let kept = but.is_some_and(|b| {
                st.sessions[&sid]
                    .who
                    .person
                    .as_ref()
                    .is_some_and(|p| p.secret == b)
            });
            if !kept {
                self.end_session_locked(&mut st, sid, why);
            }
        }
    }

    /// The site's program signs a person in, or changes them (`given`: who they are,
    /// their channels, default talk channel and direct-talk rules; `dispatch`; their
    /// credential working `ttl_s`, the site's `person_ttl_s` when not given). Given again
    /// for the same id, it replaces what was given: a new credential (the old one stops
    /// working and its sessions end), or with `keep` the one it had (its sessions stay
    /// and become who it is now). Audited. The answer, as the driver route's, with the
    /// credential (none where kept). Switches given with the person are theirs once the
    /// record is stored; `Err` too when those alone can't be kept (the person is, and is to
    /// be given again: a new credential isn't told).
    pub fn person_put(
        &self,
        given: Driver,
        dispatch: bool,
        ttl_s: Option<u64>,
        keep: bool,
        by: &str,
    ) -> Result<Value, Refusal> {
        let mut a = given;
        let set = self.settings();
        a.check_as("person", set.max_channels)?;
        let now = now_ms();
        a.tidy(now);
        let ttl = ttl_s.unwrap_or(set.person_ttl_s as u64);
        if !(60..=set.person_ttl_max_s as u64).contains(&ttl) {
            return Err(format!("ttl_s: 60 to {}", set.person_ttl_max_s).into());
        }
        let switches = a.take_switches();
        let expires_ms = now + ttl as i64 * 1000;
        let (p, credential, before) = {
            let _records = self.records.lock_ok();
            let (before, kept_now) = {
                let people = self.people.lock_ok();
                (people.get(&a.id).cloned(), people.len())
            };
            if before.is_none() && kept_now >= MAX_PEOPLE {
                return Err(format!("{MAX_PEOPLE} people at most").into());
            }
            let kept = before.as_ref().filter(|_| keep);
            let (cred_id, secret, credential) = match kept {
                Some(b) => (b.cred_id.clone(), b.secret_sha256.clone(), None),
                None => {
                    let cred_id = before
                        .as_ref()
                        .map_or_else(new_cred_id, |b| b.cred_id.clone());
                    let c = new_credential(&cred_id);
                    (cred_id, sha256_hex(c.as_bytes()), Some(c))
                }
            };
            let p = Person {
                assigned: a,
                dispatch,
                cred_id,
                secret_sha256: secret,
                expires_ms,
            };
            self.store.put_person(&p).map_err(unkept)?;
            let id = p.assigned.id.clone();
            self.people.lock_ok().insert(id, p.clone());
            (p, credential, before)
        };
        let id = p.assigned.id.clone();
        // (Stored, and before any session follows it: a refused assignment changes no switch.
        // Not kept, the assignment is followed first, then said.)
        let switched = if switches.is_empty() {
            Ok(Switches::default())
        } else {
            self.set_switches(&format!("person:{id}"), switches, by)
        };
        if credential.is_some() && before.is_some() {
            self.person_end(&id, Some(&p.secret_sha256), REPLACED);
        }
        self.person_follow(&id);
        let (found, gated, unknown) = self.channels_named(&p.assigned.channels);
        self.host.audit(
            by,
            "voice.person.assign",
            json!({
                "person": id, "name": p.assigned.name, "roles": p.assigned.roles,
                "dispatch": p.dispatch, "channels": found, "past_gates": gated,
                "unknown_channels": unknown, "talk_default": p.assigned.talk_default,
                "direct": p.assigned.direct, "expires_ms": p.expires_ms,
                "credential": if credential.is_some() { "new" } else { "kept" },
            }),
        );
        switched
            .map_err(|e| e.said(|e| format!("the person is kept, their switches aren't: {e}")))?;
        Ok(json!({
            "person": {"id": id, "name": p.assigned.name, "key": format!("person:{id}")},
            "credential": credential,
            "expires_ms": p.expires_ms,
            "channels": found,
            "past_gates": gated,
            "unknown_channels": unknown,
        }))
    }

    /// Of an assignment's channels: those found (their names now), those of them entered
    /// past a Password or Auth gate, and the names found nowhere.
    pub(super) fn channels_named(
        &self,
        chans: &[ChannelGrant],
    ) -> (Vec<String>, Vec<String>, Vec<String>) {
        let all = self.channels();
        let (mut found, mut gated, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
        for g in chans {
            match all.iter().find(|c| c.name.eq_ignore_ascii_case(&g.name)) {
                Some(c) => {
                    found.push(c.name.clone());
                    if matches!(c.access, Access::Password { .. } | Access::Auth { .. }) {
                        gated.push(c.name.clone());
                    }
                }
                None => unknown.push(g.name.clone()),
            }
        }
        (found, gated, unknown)
    }

    /// Person `id` forgotten: its credential stops working, its sessions end. Audited. `Err`
    /// of [`Code::Internal`]: the store didn't take it, and the person is signed in as before
    /// (audited too: `voice.person.remove_failed`).
    pub fn person_remove(&self, id: &str, by: &str) -> Result<(), Refusal> {
        {
            let _records = self.records.lock_ok();
            if !self.people.lock_ok().contains_key(id) {
                return Err(Code::NotFound.why(format!("no person {id}")));
            }
            if let Err(e) = self.store.remove_person(id) {
                self.host.audit(
                    by,
                    "voice.person.remove_failed",
                    json!({"person": id, "error": e.to_string()}),
                );
                return Err(unkept(e));
            }
            self.people.lock_ok().remove(id);
        }
        self.person_end(id, None, WITHDRAWN);
        self.host
            .audit(by, "voice.person.remove", json!({"person": id}));
        Ok(())
    }

    /// Every person as the program sees them, with their sessions on now.
    pub fn people_list(&self) -> Vec<Value> {
        let list: Vec<Person> = self.people.lock_ok().values().cloned().collect();
        let mut on: HashMap<String, usize> = HashMap::new();
        for s in self.st.lock_ok().sessions.values() {
            if let Some(p) = &s.who.person {
                *on.entry(p.id.clone()).or_default() += 1;
            }
        }
        list.iter()
            .map(|p| {
                let mut v = p.public();
                v["connected"] = json!(on.get(&p.assigned.id).copied().unwrap_or(0));
                v
            })
            .collect()
    }

    /// People whose credential's time has passed: forgotten, their sessions ended,
    /// audited `voice.person.expired`. From the clean-up. The store is written with `people`
    /// let go: signing in never waits for it. The sessions end whether the store takes it or
    /// not; not `write`: they alone. `Some`: why the store didn't take it.
    pub(super) fn people_expire(&self, mut write: bool) -> Option<std::io::Error> {
        let mut failed = None;
        let now = now_ms();
        let due: Vec<String> = {
            let people = self.people.lock_ok();
            let past = people.iter().filter(|(_, p)| p.expires_ms <= now);
            past.map(|(id, _)| id.clone()).collect()
        };
        for id in due {
            let p = {
                let _records = self.records.lock_ok();
                // (Looked at again: they may have been signed in anew meanwhile.)
                let still = self.people.lock_ok().get(&id).cloned();
                let Some(p) = still.filter(|p| p.expires_ms <= now) else {
                    continue;
                };
                self.person_end(&id, None, EXPIRED);
                if !write {
                    continue;
                }
                if let Err(e) = self.store.remove_person(&id) {
                    failed = Some(e);
                    write = false;
                    continue;
                }
                self.people.lock_ok().remove(&id);
                p
            };
            self.host.audit(
                "voice",
                "voice.person.expired",
                json!({"person": id, "name": p.assigned.name, "expires_ms": p.expires_ms}),
            );
        }
        failed
    }

    /// A person's session just connected: its assignment's channels joined.
    pub(super) fn person_connected(&self, st: &mut State, sid: Sid) {
        let Some(granted) = st
            .sessions
            .get(&sid)
            .filter(|s| s.who.person.is_some())
            .map(|s| s.who.granted.clone())
        else {
            return;
        };
        self.join_granted(st, sid, &granted);
    }

    /// Person `id`'s record changed (given again with its credential kept, or its
    /// channels found again): its live sessions become who it is now, as a handset's do
    /// when its driver changes.
    pub(super) fn person_follow(&self, id: &str) {
        let Some(p) = self.people.lock_ok().get(id).cloned() else {
            return self.person_end(id, None, WITHDRAWN);
        };
        let who = self.person_who(&p);
        if self.follows(&who, |st| Self::person_sessions(st, id)) {
            return;
        }
        let settings = self.settings_followed(who.key());
        let dispatch = self.dispatch(&who);
        let mut st = self.st.lock_ok();
        for sid in Self::person_sessions(&st, id) {
            // (Signed in with another credential: ended, not followed.)
            if st.sessions[&sid].who.person.as_ref() != who.person.as_ref() {
                continue;
            }
            self.follow_locked(&mut st, sid, &who, settings.as_ref(), dispatch);
        }
        Self::presence_changed(&mut st);
    }

    /// Every connected person's assigned channels found again (a channel renamed, made,
    /// removed).
    pub(super) fn regrant_people(&self) {
        let ids: BTreeSet<String> = self
            .st
            .lock_ok()
            .sessions
            .values()
            .filter_map(|s| s.who.person.as_ref().map(|p| p.id.clone()))
            .collect();
        for id in ids {
            self.person_follow(&id);
        }
    }

    /// The people on now, each once: `{id, name, key, dispatch}` (`dispatch`: whether they
    /// have the dispatch permission).
    pub(super) fn people_on(st: &State) -> Vec<Value> {
        let mut seen = BTreeSet::new();
        st.sessions
            .values()
            .filter_map(|s| {
                let p = s.who.person.as_ref()?;
                seen.insert(p.id.as_str()).then(|| {
                    json!({
                        "id": p.id, "name": s.who.name, "key": s.who.key(),
                        "dispatch": is_dispatch(&s.who, &st.settings),
                    })
                })
            })
            .collect()
    }

    /// Whether `key` is a person the program signed in (`person:<id>`), known now.
    pub(super) fn person_known_now(&self, key: &str) -> bool {
        key.strip_prefix("person:")
            .is_some_and(|id| self.people.lock_ok().contains_key(id))
    }
}

#[cfg(test)]
mod tests {
    use crate::hub::{Hub, Out};
    use crate::store::Store;
    use crate::{Host, LoginRefused, User};
    use idn_common::sync::LockOk as _;
    use std::sync::Arc;

    struct NoHost;

    impl Host for NoHost {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            Vec::new()
        }
        fn audit(&self, _: &str, _: &str, _: serde_json::Value) {}
    }

    fn hub(d: &idn_common::testing::TempDir) -> Arc<Hub> {
        let store = Store::open(d.path(), None).unwrap();
        Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap()
    }

    fn given(id: &str) -> crate::model::Driver {
        serde_json::from_value(serde_json::json!({"id": id, "name": "Kim"})).unwrap()
    }

    /// People are kept over a restart (only the credential's hash); one past its time is
    /// refused, forgotten at the next clean-up, and its live session ends saying so.
    #[test]
    fn a_person_is_kept_until_its_time_then_its_session_ends() {
        let d = idn_common::testing::TempDir::new("voice-people");
        let cred = {
            let h = hub(&d);
            let r = h
                .person_put(given("K1"), false, None, false, "test")
                .unwrap();
            let cred = r["credential"].as_str().unwrap().to_owned();
            let kept = h.store.people().unwrap();
            assert_eq!(kept.len(), 1);
            assert!(!serde_json::to_string(&kept[0]).unwrap().contains(&cred));
            // The site's default time: 12 hours.
            let left = r["expires_ms"].as_i64().unwrap() - super::now_ms();
            assert!((43_100_000..=43_200_000).contains(&left), "{left}");
            cred
        };
        let h = hub(&d);
        let p = h.person_by_credential(&cred).expect("kept over a restart");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (sid, _) = h.connect(h.person_who(&p), tx).unwrap();
        h.people.lock_ok().get_mut("K1").unwrap().expires_ms = super::now_ms() - 1;
        assert!(h.person_by_credential(&cred).is_none());
        h.expire();
        let mut why = None;
        while let Ok(o) = rx.try_recv() {
            if let Out::Close(w) = o {
                why = Some(w);
            }
        }
        assert_eq!(why.as_deref(), Some("your sign-in expired"));
        assert!(h.who(sid).is_none());
        assert!(h.store.people().unwrap().is_empty());
        assert!(h.people_list().is_empty());
    }

    /// A driver moved to another handset is on the one or the other, here and in the store,
    /// when the store fails halfway. (They were on neither after a restart.)
    #[test]
    fn a_driver_moves_whole_or_not_at_all() {
        let d = idn_common::testing::TempDir::new("voice-driver-moves");
        let h = hub(&d);
        let a = h.handset_add("Truck 1").unwrap();
        let b = h.handset_add("Truck 2").unwrap();
        let on = |list: Vec<crate::model::Handset>| -> Vec<String> {
            list.into_iter()
                .filter(|h| h.driver.is_some())
                .map(|h| h.id)
                .collect()
        };
        let known = || on(h.hs.lock_ok().values().cloned().collect());
        let kept = || on(h.store.handsets().unwrap());
        h.assign_driver(&a.id, Some(given("D1")), "test").unwrap();
        // The second of the two records fails, then the first.
        for nth in [2, 1] {
            h.store.fail_record(nth);
            let e = h.assign_driver(&b.id, Some(given("D1")), "test");
            assert_eq!(e.unwrap_err().code, idn_common::code::Code::Internal);
            assert_eq!((known(), kept()), (vec![a.id.clone()], vec![a.id.clone()]));
        }
        h.assign_driver(&b.id, Some(given("D1")), "test").unwrap();
        assert_eq!((known(), kept()), (vec![b.id.clone()], vec![b.id.clone()]));
    }

    /// An assignment refused changes no switch, whichever of the two it was for.
    #[test]
    fn a_refused_assignment_changes_no_switch() {
        let d = idn_common::testing::TempDir::new("voice-people-refused");
        let h = hub(&d);
        let who = |id: &str| -> crate::model::Driver {
            let v = serde_json::json!({"id": id, "name": "Kim", "voice": false});
            serde_json::from_value(v).unwrap()
        };
        h.person_put(given("K1"), false, None, false, "test")
            .unwrap();
        let one = h.people.lock_ok()["K1"].clone();
        for i in 1..super::MAX_PEOPLE {
            h.people.lock_ok().insert(format!("n{i}"), one.clone());
        }
        let e = h.person_put(who("K2"), false, None, false, "test");
        assert!(e.unwrap_err().text.contains("people at most"));
        assert!(h.assign_driver("nowhere", Some(who("D1")), "test").is_err());
        let own = |key: &str| h.store.try_user_settings(key).unwrap().switches;
        assert_eq!(own("person:K2").voice, None);
        assert_eq!(own("driver:D1").voice, None);
        // Taken, they are kept with it.
        h.person_put(who("K1"), false, None, true, "test").unwrap();
        assert_eq!(own("person:K1").voice, Some(false));
        // The switches alone not kept: said, and the assignment stands.
        h.store.damage_user_settings("person:K1");
        let mut p = who("K1");
        p.name = "Kim B".into();
        let e = h.person_put(p, false, None, true, "test").unwrap_err();
        assert!(e.text.starts_with("the person is kept"), "{e}");
        assert_eq!(h.people.lock_ok()["K1"].assigned.name, "Kim B");
    }

    /// A person's session isn't made once its credential is replaced, and the `user`
    /// entry of an allow list doesn't take a person of that name.
    #[test]
    fn a_replaced_credential_signs_in_no_more() {
        let d = idn_common::testing::TempDir::new("voice-people-replaced");
        let h = hub(&d);
        let r = h
            .person_put(given("K2"), false, Some(600), false, "test")
            .unwrap();
        let old = h
            .person_by_credential(r["credential"].as_str().unwrap())
            .unwrap();
        let who = h.person_who(&old);
        h.person_put(given("K2"), false, Some(600), false, "test")
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(h.connect(who.clone(), tx).is_err());
        let allow = [crate::model::Allowed {
            user: Some("Kim".into()),
            role: None,
            talk: true,
        }];
        assert_eq!(super::listed(&who, &allow), None);
        assert!(!super::is_dispatch(&who, &h.settings()));
    }

    /// An assignment made between a sign-in and its session counts: the session is the new
    /// driver's, or has the person's new channels, from its start.
    #[test]
    fn an_assignment_made_during_sign_in_counts() {
        let d = idn_common::testing::TempDir::new("voice-people-meanwhile");
        let h = hub(&d);
        let crew = serde_json::from_value(serde_json::json!({
            "id": 0, "name": "Crew", "kind": "walkie", "access": "auth", "allow": [],
        }))
        .unwrap();
        let crew = h.put_channel(crew).unwrap().id;
        let in_crew = |id: &str| {
            let mut a = given(id);
            a.channels = vec![crate::model::ChannelGrant {
                name: "Crew".into(),
                talk: true,
            }];
            a
        };
        let begin = |who| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let tx = crate::hub::out::OutTx::plain(tx);
            let (sid, _) = h.begin(who, tx, &Default::default()).unwrap();
            let joined = h.st.lock_ok().sessions[&sid].channels.contains_key(&crew);
            (h.who(sid).unwrap(), joined, rx)
        };
        h.handset_add("Truck 1").unwrap();
        let (truck, _) = h.handset_issue("Truck 1").unwrap();
        let signed_in = h.handset_who(&truck);
        h.assign_driver("Truck 1", Some(in_crew("D1")), "test")
            .unwrap();
        let (who, joined, _rx) = begin(signed_in);
        assert_eq!(who.key(), "driver:D1");
        assert!(joined, "its driver's channel");

        let r = h
            .person_put(given("K1"), false, None, false, "test")
            .unwrap();
        let p = h
            .person_by_credential(r["credential"].as_str().unwrap())
            .unwrap();
        let signed_in = h.person_who(&p);
        h.person_put(in_crew("K1"), true, None, true, "test")
            .unwrap();
        let (who, joined, _rx) = begin(signed_in);
        assert!(who.host_dispatch);
        assert!(joined, "the assignment's channel");
    }
}
