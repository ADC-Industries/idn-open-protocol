//! Machines that come to the site and go from it by another way than a token: joined on the
//! LAN, their record made at their first link, revoked, left or withdrawn.

use super::*;

impl SiteManager {
    /// A machine that joined by code or approval (the site's trust connection, §SM.4.1):
    /// `joined` told with `method` and audited `machine.join`. No record is made for it
    /// here: a record is the link's, made when the machine first connects over the link
    /// ([`record_at_link`](Self::record_at_link)), so a machine only on the LAN has none (and no
    /// `link` in the machine list). Nothing when it is enrolling by token now (that makes
    /// its own) or has a record already; one marked revoked or left (the machine cleared
    /// and joined again) is taken back, and off the revoked list: the site CA let it in
    /// again (§SM.4.5). One approved again while its record is active is told as joined too,
    /// but not the approval a token's join (told by itself) made a moment ago.
    pub(crate) fn machine_joined(&self, fp: &str, name: &str, method: &'static str) {
        if !sidecar::fingerprint_ok(fp) || self.0.enrolling.lock_ok().contains(fp) {
            return;
        }
        // One record change at a time (a first link making it meanwhile).
        let _one = self.0.new_records.lock_ok();
        let keep_revoked = self.sidecar().is_some();
        let now = wire::now_ms();
        let made = self.0.store.write(|w| {
            let there: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            if !keep_revoked {
                w.remove(sidecar::REVOKED, fp)?;
            }
            let m = match there {
                Some(m) if !m.revoked && !m.left => {
                    return Ok(if now - m.enrolled_ms < TOKEN_JOIN_TOLD_MS {
                        Rejoined::Told
                    } else {
                        Rejoined::Already
                    });
                }
                // Back after a revoke cleared, or after leaving: its topic and tags kept.
                Some(mut m) => {
                    m.revoked = false;
                    m.left = false;
                    m.name = name.to_owned();
                    m.enrolled_ms = now;
                    m
                }
                None => return Ok(Rejoined::NoRecord),
            };
            w.insert(
                MACHINES,
                fp,
                serde_json::to_vec(&m).map_err(err)?.as_slice(),
            )?;
            Ok(Rejoined::TakenBack(Box::new(m)))
        });
        let m = match made {
            Ok(Rejoined::TakenBack(m)) => *m,
            Ok(Rejoined::Told) => return,
            Ok(Rejoined::Already) => {
                // (By the name it has here: approved again doesn't rename it.)
                let name = self.name_of(fp).unwrap_or_else(|| name.to_owned());
                self.journal_joined(fp, &name, self.topic_of(fp), method);
                return;
            }
            Ok(Rejoined::NoRecord) => {
                // Told as a join with a record would be, its topic the one it has, else the
                // one the site's broker gives a machine by its name.
                let topic = self
                    .topic_of(fp)
                    .or_else(|| idn_mqtt::topic::machine_level(name));
                self.journal_joined(fp, name, topic.clone(), method);
                self.audit(
                    "machine",
                    topic.as_deref().unwrap_or(""),
                    "machine.join",
                    serde_json::json!({ "fingerprint": fp, "name": name, "method": method }),
                );
                return;
            }
            Err(e) => {
                self.log(&format!("site manager: {name}'s record: {e}"));
                return;
            }
        };
        self.records_changed();
        self.files_changed();
        self.emit(Event::Enrolled(Box::new(m.clone()), method));
        self.audit(
            "machine",
            &m.topic,
            "machine.join",
            serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name,
                "method": method }),
        );
    }

    /// `joined` of the machine `fp`, whose record says nothing new, into the journal.
    fn journal_joined(&self, fp: &str, name: &str, topic: Option<String>, method: &str) {
        let mut ev = crate::journal::machine_event("joined", fp, name, topic.as_deref());
        ev["method"] = method.into();
        ev["kind"] = self.device_kind(fp).into();
        self.journal(ev);
    }

    /// The machine `fp`'s kind (`output`, `input` or `app`), as the site CA enrolled it.
    pub(in crate::link::server) fn device_kind(&self, fp: &str) -> Option<String> {
        self.0
            .authority
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == fp)
            .map(|d| d.kind)
    }

    /// The record of machine `fp` when it has none: made at its first link if the site
    /// CA enrolled it (on the LAN, by code or approval:
    /// `first_link_record`), else recovered as after a restore (sidecar §SC.6,
    /// [`recover_machine`](Self::recover_machine)).
    pub(crate) fn record_at_link(&self, fp: &str, hello: &serde_json::Value) -> Option<Machine> {
        let m = match self
            .0
            .authority
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == fp)
        {
            Some(dev) => self.first_link_record(dev, hello),
            None => self.recover_machine(fp, hello),
        };
        if m.is_some() {
            self.name_told(fp);
        }
        m
    }

    /// The record of a machine the site CA enrolled on the LAN (code or approval), made
    /// when it first connects over the link: the name it joined under (the site's, maybe
    /// the administrator's at approval; its hello's only if that is empty: a name set on
    /// the machine since it started is in its join, not yet in its hello), the tags it was
    /// given on the LAN (moved out of [`LAN_TAGS`]; else none), a topic of its own;
    /// `linked` journalled and audited `machine.linked`. `None` when it is revoked.
    fn first_link_record(
        &self,
        dev: idn_authority::EnrolledDevice,
        hello: &serde_json::Value,
    ) -> Option<Machine> {
        let fp = dev.fingerprint.as_str();
        // (The revoked list is checked in the record's write below.)
        if dev.revoked || self.0.authority.is_denied(fp) {
            return None;
        }
        let _one = self.0.new_records.lock_ok();
        if let Some(m) = self.machine(fp) {
            return Some(m); // another link made it a moment ago
        }
        let name = Some(dev.name.trim().to_owned())
            .filter(|n| !n.is_empty())
            .or_else(|| hello_name(hello))
            .unwrap_or_default();
        let topic = match self.unique_topic(&name, fp) {
            Ok(t) => t,
            Err(e) => {
                self.log(&format!("site manager: {name}'s record: {e}"));
                return None;
            }
        };
        let now = wire::now_ms();
        let m = Machine {
            fingerprint: fp.to_owned(),
            topic,
            name,
            tags: BTreeMap::new(),
            enrolled_ms: now,
            last_seen_ms: now,
            version: String::new(),
            carrier: String::new(),
            revoked: false,
            left: false,
            online: None,
        };
        let written = self.0.store.write(|w| {
            if w.get(sidecar::REVOKED, fp)?.is_some() {
                return Ok(None);
            }
            if let Some(there) = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice::<Machine>(&v).ok())
            {
                return Ok(Some((there, false)));
            }
            // The tags it was given on the LAN go into its record, in this write (§SM.4.5).
            let mut made = m.clone();
            if let Some(t) = w
                .remove(LAN_TAGS, fp)?
                .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok())
            {
                made.tags = t;
            }
            w.insert(
                MACHINES,
                fp,
                serde_json::to_vec(&made).map_err(err)?.as_slice(),
            )?;
            Ok(Some((made, true)))
        });
        let m = match written {
            Ok(Some((got, false))) => return Some(got),
            Ok(Some((made, true))) => made,
            Ok(None) => return None,
            Err(e) => {
                self.log(&format!("site manager: {}'s record: {e}", m.name));
                return None;
            }
        };
        self.records_changed();
        self.files_changed();
        let detail = serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name });
        self.audit("machine", &m.topic, "machine.linked", detail.clone());
        let mut ev = detail;
        ev["event"] = "linked".into();
        ev["machine"] = m.topic.clone().into();
        self.journal(ev);
        self.log(&format!(
            "site manager: {} (joined on the LAN) connected over the link for the first time",
            m.name
        ));
        Some(m)
    }

    /// A machine revoked elsewhere in the Site Manager (the LAN API, the console): as a
    /// revoke on this API, on the revoked list and its record marked in one write, its
    /// link closed; `revoked` told when it has a record not marked before, or (a machine
    /// only on the LAN) none and wasn't listed yet. (The audit is the revoking API's.)
    pub(crate) fn machine_revoked(&self, fp: &str) {
        if !sidecar::fingerprint_ok(fp) {
            return;
        }
        let rec = serde_json::to_vec(&serde_json::json!({ "at_ms": wire::now_ms(),
            "by": "site", "source": "lan" }))
        .unwrap_or_default();
        let marked = self.0.store.write(|w| {
            // What waits to go down to it goes with it.
            Self::drop_down_in(w, fp)?;
            let newly_listed = w.get(sidecar::REVOKED, fp)?.is_none();
            if newly_listed {
                w.insert(sidecar::REVOKED, fp, rec.as_slice())?;
            }
            let m: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            match m {
                Some(mut m) if !m.revoked => {
                    m.revoked = true;
                    w.insert(
                        MACHINES,
                        fp,
                        serde_json::to_vec(&m).map_err(err)?.as_slice(),
                    )?;
                    Ok(true)
                }
                Some(_) => Ok(false),
                // A machine only on the LAN (no record): told once, as it is listed.
                None => Ok(newly_listed),
            }
        });
        if matches!(marked, Ok(true)) {
            self.records_changed();
        }
        if let Some((l, _, _)) = self.0.online.lock_ok().remove(fp) {
            l.close("revoked");
        }
        self.0.journal.gone(fp);
        self.drop_left_by(&[fp.to_owned()]);
        match marked {
            Ok(true) => self.emit(Event::Revoked(fp.to_owned())),
            Ok(false) => {}
            Err(e) => self.log(&format!("site manager: revoking {fp}: {e}")),
        }
    }

    /// A machine that left the site (its Node's `leave`, told by the site CA): its record
    /// marked left, its link closed and refused until it joins again (then
    /// [`machine_joined`](Self::machine_joined) takes the record back, with a `joined`
    /// event). Nothing when it has no record.
    pub(crate) fn machine_left(&self, fp: &str) {
        let marked = match self.update_machine(fp, |m| m.left = true) {
            Ok(m) => m,
            Err(e) => {
                self.log(&format!("site manager: {fp} left: {e}"));
                None
            }
        };
        if let Some((l, _, _)) = self.0.online.lock_ok().remove(fp) {
            // (Closed a moment later: when it was the machine's own leave, asked on this
            // link, its answer goes out first, and the machine knows it was told.)
            let later = l.clone();
            let spawned = std::thread::Builder::new()
                .name("idn-sm-left".into())
                .spawn(move || {
                    std::thread::sleep(LEFT_CLOSE_AFTER);
                    later.close("left the site");
                });
            if spawned.is_err() {
                l.close("left the site");
            }
        }
        self.0.journal.gone(fp);
        if let Some(m) = marked {
            self.publish_status(fp);
            self.audit(
                "machine",
                &m.topic,
                "machine.left",
                serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name }),
            );
        }
    }

    /// A machine whose join was withdrawn after its approval (§E.10.4: it declined the
    /// certificate). Its approval may have taken a record back that was left or revoked
    /// ([`machine_joined`](Self::machine_joined)); with no other certificate of the site
    /// still active it is not on the site, so an active record is marked left again
    /// ([`machine_left`](Self::machine_left)). One with another active certificate (it
    /// joined again beside one it still holds) is left as it is.
    pub(crate) fn machine_withdrawn(&self, fp: &str) {
        if self.0.authority.has_active_certificate(fp) {
            return;
        }
        if self.machine(fp).is_some_and(|m| !m.left && !m.revoked) {
            self.machine_left(fp);
        }
    }

    /// Revokes a machine the site CA knows: as `POST /api/machines/{fp}/revoke` (its
    /// certificate refused from now on, on the revoked list, its record marked, its link
    /// closed at once).
    pub fn revoke(&self, fp: &str) -> io::Result<()> {
        match self.0.authority.revoke(fp) {
            Ok(()) => {}
            // (Nothing active there: it is on the LAN's lists no more, or was revoked by a try
            // that couldn't be saved. The rest is done all the same: a second try ended here.)
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.revoke_fingerprints(&[fp.to_owned()], "site", "api")?;
        // The site CA's list of revoked devices, sent to the store's copy of the folder.
        self.files_changed();
        Ok(())
    }
}

/// How long after a machine's record was made an approval of it counts as the join by token
/// that made it.
const TOKEN_JOIN_TOLD_MS: i64 = 60_000;

/// What a LAN join found at the link.
enum Rejoined {
    /// A record there, in use: approved again.
    Already,
    /// A record there that a join by token made a moment ago: that join is told.
    Told,
    /// A record revoked or left before, taken back.
    TakenBack(Box<Machine>),
    /// None: the machine is on the LAN only (until it connects over the link).
    NoRecord,
}
/// How long after a machine left the site its link is closed (its answer sent first).
const LEFT_CLOSE_AFTER: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(test)]
mod tests {
    use super::super::tests::{join, started};
    use super::*;

    /// A machine the site CA has nothing active of any more (a revoke that got no further) is
    /// revoked here all the same: its record stayed as it was, and the call failed each time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_revoke_goes_on_where_an_earlier_one_stopped() {
        let d = idn_common::testing::TempDir::new("idn-sm-revoke-again");
        let sm = started(d.path()).await;
        let hour = Duration::from_secs(3600);
        let (text, _) = sm.mint_token(None, BTreeMap::new(), hour).unwrap();
        let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        sm.redeem(&join(&sm, &Token::decode(&text).unwrap(), &mk))
            .unwrap();
        let fp = idn_open_protocol::trust::pki::key_fingerprint(&mk.spki());
        sm.authority().revoke(&fp).unwrap();
        let again = sm.authority().revoke(&fp).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::NotFound);
        sm.revoke(&fp).unwrap();
        assert!(sm.machine(&fp).is_none_or(|m| m.revoked));
        sm.shutdown().await;
    }
}
