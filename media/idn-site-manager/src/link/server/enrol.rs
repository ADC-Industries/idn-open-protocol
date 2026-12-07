//! Enrolment by token (idn-site-manager.md §SM.4.4): tokens minted, listed and revoked, joins checked against
//! them, machines listed and revoked.

use super::*;

impl SiteManager {
    /// Mints a token valid for `ttl`, giving the machine `name` (if set) and `tags`
    /// (checked as [`set_tags`](Self::set_tags) checks them: the machine gets them as
    /// it enrols, with no other check on the way). `InvalidInput` for a bad tag.
    pub fn mint_token(
        &self,
        name: Option<String>,
        tags: BTreeMap<String, String>,
        ttl: Duration,
    ) -> io::Result<(String, TokenRecord)> {
        check_tags(&tags)?;
        let t = Token::new(&self.ca_fingerprint(), self.public_urls())?;
        let now = wire::now_ms();
        let rec = TokenRecord {
            id: t.id_hex(),
            secret: b64(t.secret),
            name: name.filter(|n| !n.trim().is_empty()),
            tags,
            created_ms: now,
            expires_ms: now + ttl.as_millis() as i64,
            used_by: None,
        };
        let bytes = serde_json::to_vec(&rec).map_err(err)?;
        self.0
            .store
            .write(|w| w.insert(TOKENS, rec.id.as_str(), bytes.as_slice()))?;
        Ok((t.encode(), rec))
    }

    /// Every token, newest first.
    pub fn tokens(&self) -> io::Result<Vec<TokenRecord>> {
        let mut v: Vec<TokenRecord> = Vec::new();
        self.0.store.read(|r| {
            r.scan(TOKENS, .., false, |_, b| {
                if let Ok(t) = serde_json::from_slice(&b) {
                    v.push(t);
                }
                Ok(true)
            })
        })?;
        v.sort_by_key(|t: &TokenRecord| -t.created_ms);
        Ok(v)
    }

    /// Withdraws an unused token.
    pub fn revoke_token(&self, id: &str) -> io::Result<bool> {
        let gone = self.0.store.write(|w| w.remove(TOKENS, id))?.is_some();
        Ok(gone)
    }

    /// Checks a join against its token and enrols the machine (idn-site-manager.md §SM.4.4).
    pub(super) async fn redeem(&self, it: &Item) -> io::Result<Vec<u8>> {
        if it.op != wire::OP_JOIN {
            return Err(err("not a join"));
        }
        let j: serde_json::Value =
            serde_json::from_slice(&it.payload).map_err(|_| err("bad join"))?;
        let field = |k: &str| j.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let spki = unb64(&field("key")).ok_or_else(|| err("bad key"))?;
        let mac = unb64(&field("mac")).ok_or_else(|| err("bad proof"))?;
        let id = field("token");
        let ca_spki =
            idn_open_protocol::trust::pki::Anchor::new(self.0.authority.ca_der())?.ca_der_spki()?;
        // Its record is this enrolment's to make (with the token's tags), not the
        // authority's join event's (`machine_joined`).
        let _enrolling = Enrolling::mark(self, idn_open_protocol::trust::pki::fingerprint(&spki));
        // One new record at a time: its topic picked against the records there now.
        let _one = self.0.new_records.lock_ok();
        let keep_revoked = self.sidecar().is_some();
        // The token checked and used up in one transaction, committed before the site CA
        // enrols the machine (whose files aren't in it): a commit that fails then has
        // enrolled nothing, and an enrolment refused after gives the token back. One
        // machine per token.
        let fp = idn_open_protocol::trust::pki::fingerprint(&spki);
        let (rec, unrevoked) = self.0.store.write(|w| {
            let mut rec: TokenRecord = w
                .get(TOKENS, id.as_str())?
                .and_then(|v| serde_json::from_slice(&v).ok())
                .ok_or_else(|| err("unknown token (withdrawn?)"))?;
            if rec.used_by.is_some() {
                return Err(err("token already used"));
            }
            if wire::now_ms() > rec.expires_ms {
                return Err(err("token expired"));
            }
            let secret: [u8; 32] = unb64(&rec.secret)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(|| err("token damaged"))?;
            if !token::same(&mac, &token::mac(&secret, "device", &spki, &ca_spki)) {
                return Err(err("the token's proof didn't match"));
            }
            // On the application's revoked list (kept for good): the machine would be
            // enrolled and then refused at every link. Refused here instead, the token
            // left unused (nothing of this write is kept).
            if keep_revoked && w.get(sidecar::REVOKED, fp.as_str())?.is_some() {
                return Err(err("this machine was revoked"));
            }
            rec.used_by = Some(fp.clone());
            w.insert(
                TOKENS,
                id.as_str(),
                serde_json::to_vec(&rec).map_err(err)?.as_slice(),
            )?;
            // Enrolled again after a revoke: no longer on the revoked list (a sidecar's
            // list is the application's, kept for good). Put back if the enrolment is
            // refused.
            let unrevoked = if keep_revoked {
                None
            } else {
                w.remove(sidecar::REVOKED, fp.as_str())?
            };
            Ok(((rec, secret), unrevoked))
        })?;
        let name = rec.0.name.clone().unwrap_or_else(|| field("name"));
        let (cert, dev) = match self.0.authority.enrol_approved(&spki, &name, "app") {
            Ok(v) => v,
            Err(e) => {
                // The token unused again (only if this join's mark is still on it), and
                // the machine back on the revoked list if it was. Should that fail too,
                // the token stays used: one machine per token holds either way.
                let undone = self.0.store.write(|w| {
                    let mine = w
                        .get(TOKENS, id.as_str())?
                        .and_then(|v| serde_json::from_slice::<TokenRecord>(&v).ok())
                        .filter(|t| t.used_by.as_deref() == Some(fp.as_str()));
                    if let Some(mut t) = mine {
                        t.used_by = None;
                        w.insert(
                            TOKENS,
                            id.as_str(),
                            serde_json::to_vec(&t).map_err(err)?.as_slice(),
                        )?;
                    }
                    if let Some(v) = &unrevoked {
                        w.insert(sidecar::REVOKED, fp.as_str(), v.as_slice())?;
                    }
                    Ok(())
                });
                if let Err(u) = undone {
                    idn_open_protocol::log::log(&format!(
                        "site manager: token {id} left used after a refused enrolment: {u}"
                    ));
                }
                return Err(e);
            }
        };
        let now = wire::now_ms();
        let topic = self.unique_topic(&dev.name, &dev.fingerprint);
        let m = Machine {
            fingerprint: dev.fingerprint.clone(),
            name: dev.name.clone(),
            topic,
            tags: rec.0.tags.clone(),
            enrolled_ms: now,
            last_seen_ms: now,
            version: String::new(),
            carrier: String::new(),
            revoked: false,
            left: false,
            online: None,
        };
        self.put_machine(&m)?;
        // The site CA's new device, sent to the store's copy of the folder.
        self.files_changed();
        self.emit(Event::Enrolled(Box::new(m.clone()), "token"));
        self.audit(
            "machine",
            &m.topic,
            "machine.enrol",
            serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name,
                "token": rec.0.id, "tags": m.tags }),
        );
        idn_open_protocol::log::log(&format!(
            "site manager: {} joined with token {}",
            m.name, rec.0.id
        ));
        let answer = serde_json::json!({
            "cert": b64(&cert),
            "crl": b64(self.0.authority.crl_der()),
            "mac": b64(token::mac(&rec.1, "authority", &spki, &ca_spki)),
            "name": m.name,
            "tags": m.tags,
            // What the machine calls the site it remembers.
            "site": self.site_name(),
        });
        serde_json::to_vec(&answer).map_err(err)
    }

    pub(super) async fn join(&self, link: &Link) -> io::Result<()> {
        let (mut s, mut r) = tokio::time::timeout(Duration::from_secs(10), link.accept())
            .await
            .map_err(|_| err("no join in time"))??;
        // Read through a cap: the link is not authenticated yet, and a join (a token, a
        // name, a key and its proof) is small.
        let mut capped = tokio::io::AsyncReadExt::take(&mut r, MAX_JOIN_ITEM);
        let it = tokio::time::timeout(Duration::from_secs(10), wire::read_item(&mut capped))
            .await
            .map_err(|_| err("no join in time"))??;
        match self.redeem(&it).await {
            Ok(answer) => wire::write_answer(&mut s, wire::ST_OK, &answer).await,
            Err(e) => {
                idn_open_protocol::log::log(&format!("site manager: join refused: {e}"));
                wire::write_answer(&mut s, wire::ST_REFUSED, e.to_string().as_bytes()).await
            }
        }
    }

    /// A machine that joined by code or approval (the site's trust connection, §SM.4.1):
    /// `joined` told with `method` and audited `machine.join`. No record is made for it
    /// here: a record is the link's, made when the machine first connects over the link
    /// ([`record_at_link`](Self::record_at_link)), so a machine only on the LAN has none (and no
    /// `link` in the machine list). Nothing when it is enrolling by token now (that makes
    /// its own) or has a record already; one marked revoked or left (the machine cleared
    /// and joined again) is taken back, and off the revoked list: the site CA let it in
    /// again (§SM.4.5).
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
                Some(m) if !m.revoked && !m.left => return Ok(Rejoined::Already),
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
            w.insert(MACHINES, fp, serde_json::to_vec(&m).map_err(err)?.as_slice())?;
            Ok(Rejoined::TakenBack(Box::new(m)))
        });
        let m = match made {
            Ok(Rejoined::TakenBack(m)) => *m,
            Ok(Rejoined::Already) => return,
            Ok(Rejoined::NoRecord) => {
                // Told as a join with a record would be, its topic the one the site's
                // broker gives a machine by its name.
                self.journal(serde_json::json!({
                    "event": "joined", "fingerprint": fp, "name": name, "method": method,
                    "machine": idn_mqtt::topic::machine_level(name),
                }));
                self.audit(
                    "machine",
                    idn_mqtt::topic::machine_level(name).as_deref().unwrap_or(""),
                    "machine.join",
                    serde_json::json!({ "fingerprint": fp, "name": name, "method": method }),
                );
                return;
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!("site manager: {name}'s record: {e}"));
                return;
            }
        };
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

    /// The record of machine `fp` when it has none: made at its first link if the site
    /// CA enrolled it (on the LAN, by code or approval:
    /// `first_link_record`), else recovered as after a restore (sidecar §SC.6,
    /// [`recover_machine`](Self::recover_machine)).
    pub(crate) fn record_at_link(&self, fp: &str, hello: &serde_json::Value) -> Option<Machine> {
        match self
            .0
            .authority
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == fp)
        {
            Some(dev) => self.first_link_record(dev, hello),
            None => self.recover_machine(fp, hello),
        }
    }

    /// The record of a machine the site CA enrolled on the LAN (code or approval), made
    /// when it first connects over the link: the name it joined under (the site's, maybe
    /// the administrator's at approval; its hello's only if that is empty: a name set on
    /// the machine since it started is in its join, not yet in its hello), no tags, a topic
    /// of its own; `linked` journalled and audited `machine.linked`. `None` when it is
    /// revoked.
    fn first_link_record(
        &self,
        dev: idn_open_protocol::trust::EnrolledDevice,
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
        let now = wire::now_ms();
        let m = Machine {
            fingerprint: fp.to_owned(),
            topic: self.unique_topic(&name, fp),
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
                return Ok(Some(there));
            }
            w.insert(MACHINES, fp, serde_json::to_vec(&m).map_err(err)?.as_slice())?;
            Ok(Some(m.clone()))
        });
        let got = match written {
            Ok(Some(got)) => got,
            Ok(None) => return None,
            Err(e) => {
                idn_open_protocol::log::log(&format!("site manager: {}'s record: {e}", m.name));
                return None;
            }
        };
        if got != m {
            return Some(got);
        }
        self.files_changed();
        let detail = serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name });
        self.audit("machine", &m.topic, "machine.linked", detail.clone());
        let mut ev = detail;
        ev["event"] = "linked".into();
        ev["machine"] = m.topic.clone().into();
        self.journal(ev);
        idn_open_protocol::log::log(&format!(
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
                    w.insert(MACHINES, fp, serde_json::to_vec(&m).map_err(err)?.as_slice())?;
                    Ok(true)
                }
                Some(_) => Ok(false),
                // A machine only on the LAN (no record): told once, as it is listed.
                None => Ok(newly_listed),
            }
        });
        if let Some((l, _, _)) = self.0.online.lock_ok().remove(fp) {
            l.close("revoked");
        }
        match marked {
            Ok(true) => self.emit(Event::Revoked(fp.to_owned())),
            Ok(false) => {}
            Err(e) => {
                idn_open_protocol::log::log(&format!("site manager: revoking {fp}: {e}"))
            }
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
                idn_open_protocol::log::log(&format!("site manager: {fp} left: {e}"));
                None
            }
        };
        if let Some((l, _, _)) = self.0.online.lock_ok().remove(fp) {
            l.close("left the site");
        }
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

    /// The site's name as machines show it: the name the site is announced by on the LAN
    /// (this machine's name), so a machine joined by token shows the name it would show
    /// on finding the site there. A sidecar, never on a LAN (its machine's name is a
    /// container's): the host of its first public address, else this machine's name.
    pub fn site_name(&self) -> String {
        if self.sidecar().is_none() {
            return idn_open_protocol::discovery::hostname();
        }
        self.public_urls()
            .iter()
            .find_map(|u| {
                let rest = u.split_once("://").map_or(u.as_str(), |(_, r)| r);
                let host = rest.split(['/', '?']).next().unwrap_or("");
                // (An IPv6 address keeps its brackets; a port goes.)
                let host = match host.rfind(':') {
                    Some(i) if !host[i..].contains(']') => &host[..i],
                    _ => host,
                };
                (!host.is_empty()).then(|| host.to_owned())
            })
            .unwrap_or_else(idn_open_protocol::discovery::hostname)
    }

    /// A machine's topic (`idn/<topic>/…`) from its record, if it has one.
    pub(crate) fn topic_of(&self, fp: &str) -> Option<String> {
        self.machine(fp).map(|m| m.topic).filter(|t| !t.is_empty())
    }

    /// What the link knows of each machine with a record (idn-site-manager.md §SM.7): its
    /// record, whether it is connected now, its version and `compat`, the `to/` items
    /// waiting for it, and its latest `health/` and `node/…` values (kept retained on the broker, `idn/<machine>/v/…`),
    /// by fingerprint. The Site Manager's machine list joins it with the trust
    /// connection's side.
    pub fn link_sides(&self) -> crate::machines::LinkSides {
        // Built at most once a second: what a panel waiting for changes asks for several
        // times a second, and every list request, share it.
        if let Some((at, sides)) = &*self.0.sides.lock_ok()
            && at.elapsed() < std::time::Duration::from_secs(1)
        {
            return sides.clone();
        }
        let sides = self.build_link_sides();
        *self.0.sides.lock_ok() = Some((std::time::Instant::now(), sides.clone()));
        sides
    }

    fn build_link_sides(&self) -> crate::machines::LinkSides {
        let machines = self.machines().unwrap_or_default();
        let by_topic: HashMap<&str, &str> = machines
            .iter()
            .filter(|m| !m.topic.is_empty())
            .map(|m| (m.topic.as_str(), m.fingerprint.as_str()))
            .collect();
        let mut values: HashMap<String, BTreeMap<String, serde_json::Value>> = HashMap::new();
        // Each machine's own range of the retained table, in one read: not every
        // device's values on the site.
        let prefixes: Vec<String> = by_topic
            .keys()
            .flat_map(|t| [format!("idn/{t}/v/health/"), format!("idn/{t}/v/node/")])
            .collect();
        {
            for msg in self.0.broker.retained_under(&prefixes) {
                let Some((topic, point)) = msg
                    .topic
                    .strip_prefix("idn/")
                    .and_then(|t| t.split_once("/v/"))
                else {
                    continue;
                };
                let Some(fp) = by_topic.get(topic) else {
                    continue;
                };
                let v = serde_json::from_slice(&msg.payload).unwrap_or(serde_json::Value::Null);
                values
                    .entry((*fp).to_owned())
                    .or_default()
                    .insert(point.to_owned(), v);
            }
        }
        let waiting = self.waiting_down_all(machines.iter().map(|m| m.fingerprint.as_str()));
        machines
            .iter()
            .map(|m| {
                let side = crate::machines::LinkSide {
                    record: serde_json::to_value(m).unwrap_or_default(),
                    online: m.online.is_some(),
                    version: m.version.clone(),
                    compat: compat::compat_json(&m.version),
                    values: values.remove(&m.fingerprint).unwrap_or_default(),
                    down_waiting: waiting.get(&m.fingerprint).copied().unwrap_or(0),
                };
                (m.fingerprint.clone(), side)
            })
            .collect()
    }

    /// Every machine, with whether it is connected now.
    pub fn machines(&self) -> io::Result<Vec<Machine>> {
        let mut v: Vec<Machine> = Vec::new();
        self.0.store.read(|r| {
            r.scan(MACHINES, .., false, |_, b| {
                if let Ok(m) = serde_json::from_slice::<Machine>(&b) {
                    v.push(m);
                }
                Ok(true)
            })
        })?;
        let online = self.0.online.lock_ok();
        let mut v: Vec<Machine> = v
            .into_iter()
            .map(|mut m| {
                m.online = online.get(&m.fingerprint).map(|(_, o, _)| o.clone());
                m
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }

    pub(super) fn machine(&self, fp: &str) -> Option<Machine> {
        let v = self.0.store.read(|r| r.get(MACHINES, fp)).ok()??;
        serde_json::from_slice(&v).ok()
    }

    /// Changes a machine's record in one write (read in it): a record read, then put back
    /// after a wait on the network, undid a revoke made meanwhile (deep bug run
    /// 2026-11-09). `None`: no such machine.
    pub(super) fn update_machine(
        &self,
        fp: &str,
        change: impl FnOnce(&mut Machine),
    ) -> io::Result<Option<Machine>> {
        self.0.store.write(|w| {
            let m: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            match m {
                Some(mut m) => {
                    change(&mut m);
                    w.insert(MACHINES, fp, serde_json::to_vec(&m).map_err(err)?.as_slice())?;
                    Ok(Some(m))
                }
                None => Ok(None),
            }
        })
    }

    pub(super) fn put_machine(&self, m: &Machine) -> io::Result<()> {
        let bytes = serde_json::to_vec(m).map_err(err)?;
        self.0
            .store
            .write(|w| w.insert(MACHINES, m.fingerprint.as_str(), bytes.as_slice()))
    }

    /// Gives a machine new tags (`plant=PD`, …): its status says them at once, settings
    /// pushed by tag follow them, and what it sends from now on carries them; items already
    /// waiting keep the tags they arrived with (idn-site-manager.md §SM.6.2).
    pub async fn set_tags(&self, fp: &str, tags: BTreeMap<String, String>) -> io::Result<()> {
        check_tags(&tags)?;
        self.update_machine(fp, |m| m.tags = tags)?
            .ok_or_else(|| idn_common::err::invalid_input("no such machine"))?;
        self.publish_status(fp);
        self.push_settings(&format!("machine:{fp}")).await;
        Ok(())
    }

    /// Revokes a machine the site CA knows: as `POST /api/machines/{fp}/revoke` (its
    /// certificate refused from now on, on the revoked list, its record marked, its link
    /// closed at once).
    pub fn revoke(&self, fp: &str) -> io::Result<()> {
        self.0.authority.revoke(fp)?;
        self.revoke_fingerprints(&[fp.to_owned()], "site", "api")?;
        // The site CA's list of revoked devices, sent to the store's copy of the folder.
        self.files_changed();
        Ok(())
    }
}

/// A machine enrolling by token, marked for as long as its enrolment runs.
struct Enrolling<'a>(&'a SiteManager, String);

impl<'a> Enrolling<'a> {
    fn mark(sm: &'a SiteManager, fp: String) -> Enrolling<'a> {
        sm.0.enrolling.lock_ok().insert(fp.clone());
        Enrolling(sm, fp)
    }
}

impl Drop for Enrolling<'_> {
    fn drop(&mut self) {
        self.0.0.enrolling.lock_ok().remove(&self.1);
    }
}

/// What a LAN join found at the link.
enum Rejoined {
    /// A record there, in use: nothing to do.
    Already,
    /// A record revoked or left before, taken back.
    TakenBack(Box<Machine>),
    /// None: the machine is on the LAN only (until it connects over the link).
    NoRecord,
}

/// The machine's own name as its hello gives it (its Node's set name, else the
/// computer's), made safe for a record: control characters dropped, at most 64
/// characters; `None` when it gives none.
pub(crate) fn hello_name(hello: &serde_json::Value) -> Option<String> {
    hello
        .get("name")
        .and_then(|n| n.as_str())
        .map(|n| n.trim().chars().filter(|c| !c.is_control()).take(64).collect::<String>())
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
}

/// A machine's tags as the site takes them (§SM.6.2): each key and value letters, digits,
/// `-`, `_` and `.`, 64 at most. `InvalidInput` otherwise.
fn check_tags(tags: &BTreeMap<String, String>) -> io::Result<()> {
    let ok = |x: &str| {
        !x.is_empty()
            && x.len() <= 64
            && x.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    if tags.iter().all(|(k, v)| ok(k) && ok(v)) {
        Ok(())
    } else {
        Err(idn_common::err::invalid_input(
            "a tag's key and value: letters, digits, -, _ and . (64 at most)",
        ))
    }
}

/// The most bytes a join item may take on the wire (header included), read before the
/// machine has proved anything.
const MAX_JOIN_ITEM: u64 = 64 << 10;
