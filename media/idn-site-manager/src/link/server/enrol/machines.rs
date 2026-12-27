//! The machines' records: read, listed with what the link knows of each, and changed (tags,
//! names).

use super::*;

impl SiteManager {
    /// What the link knows of each machine with a record (idn-site-manager.md §SM.7): its
    /// record, whether it is connected now, its version and `compat`, the `to/` items
    /// waiting for it, and its latest `health/`, `node/…` and `sql/…` values (kept retained on the broker, `idn/<machine>/v/…`),
    /// by fingerprint. The Site Manager's machine list joins it with the trust
    /// connection's side.
    pub fn link_sides(&self) -> crate::machines::LinkSides {
        // Built at most once a second: what a panel waiting for changes asks for several
        // times a second, and every list request, share it. A record changed since it was
        // built (new tags, a revoke) builds it again at once.
        let generation = self
            .0
            .records_gen
            .load(std::sync::atomic::Ordering::Acquire);
        if let Some((at, built_at, sides)) = &*self.0.sides.lock_ok()
            && *built_at == generation
            && at.elapsed() < std::time::Duration::from_secs(1)
        {
            return sides.clone();
        }
        let sides = match self.machines() {
            Ok(machines) => self.build_link_sides(&machines),
            Err(_) => return self.last_link_sides(),
        };
        *self.0.sides.lock_ok() = Some((std::time::Instant::now(), generation, sides.clone()));
        sides
    }

    /// The machines' records (or their LAN tags) were just changed: the next machine list
    /// is built from them, not from a copy made before.
    pub(in crate::link::server) fn records_changed(&self) {
        self.0
            .records_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// [`link_sides`](Self::link_sides) while the records can't be read: as last built, each
    /// machine connected or not as it is now. (Every machine was gone from the lists while
    /// the database was away.)
    fn last_link_sides(&self) -> crate::machines::LinkSides {
        let last = self.0.sides.lock_ok().as_ref().map(|(_, _, s)| s.clone());
        let mut sides = last.unwrap_or_default();
        let online = self.0.online.lock_ok();
        for (fp, side) in &mut sides {
            let now = online.get(fp).map(|(_, o, _)| o);
            side.online = now.is_some();
            side.record["online"] = serde_json::to_value(now).unwrap_or_default();
        }
        sides
    }

    fn build_link_sides(&self, machines: &[Machine]) -> crate::machines::LinkSides {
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
            .flat_map(|t| super::LISTED_VALUES.map(|p| idn_mqtt::topic::value(t, p)))
            .collect();
        {
            for msg in self.0.broker.retained_under(&prefixes) {
                let Some((topic, point)) = idn_mqtt::topic::value_of(&msg.topic) else {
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
                    over_limits: self.0.limits.over(&m.fingerprint),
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

    /// Machine `fp`'s record, to show or fill in: `None` also when it can't be read now.
    /// What would be lost or refused for a machine that is gone asks
    /// [`find_machine`](Self::find_machine).
    pub(in crate::link::server) fn machine(&self, fp: &str) -> Option<Machine> {
        self.find_machine(fp).ok().flatten()
    }

    /// Machine `fp`'s record; `Ok(None)`: there is none. `Err`: the store can't be read
    /// now, or (`InvalidData`) the record is damaged.
    pub(in crate::link::server) fn find_machine(&self, fp: &str) -> io::Result<Option<Machine>> {
        self.0
            .store
            .read(|r| r.get(MACHINES, fp))?
            .map(|v| {
                serde_json::from_slice(&v).map_err(|e| {
                    idn_common::err::invalid_data(format!("machine {fp}'s record is damaged: {e}"))
                })
            })
            .transpose()
    }

    /// Machine `fp`'s record with whether it is connected now, read by its key (not every
    /// record read to find one).
    pub(crate) fn machine_now(&self, fp: &str) -> Option<Machine> {
        let mut m = self.machine(fp)?;
        m.online = self.0.online.lock_ok().get(fp).map(|(_, o, _)| o.clone());
        Some(m)
    }

    /// Changes a machine's record in one write (read in it): a record read, then put back
    /// after a wait on the network, undid a revoke made meanwhile.
    /// `None`: no such machine.
    pub(in crate::link::server) fn update_machine(
        &self,
        fp: &str,
        change: impl FnOnce(&mut Machine),
    ) -> io::Result<Option<Machine>> {
        let r = self.0.store.write(|w| {
            let m: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            match m {
                Some(mut m) => {
                    change(&mut m);
                    w.insert(
                        MACHINES,
                        fp,
                        serde_json::to_vec(&m).map_err(err)?.as_slice(),
                    )?;
                    Ok(Some(m))
                }
                None => Ok(None),
            }
        });
        if matches!(r, Ok(Some(_))) {
            self.records_changed();
        }
        r
    }

    /// Gives a machine new tags (`plant=PD`, …): its status says them at once, settings
    /// pushed by tag follow them, and what it sends from now on carries them; items already
    /// waiting keep the tags they arrived with (idn-site-manager.md §SM.6.2).
    pub async fn set_tags(&self, fp: &str, tags: BTreeMap<String, String>) -> io::Result<()> {
        check_tags(&tags)?;
        // The record's commit and the status published off the runtime's workers.
        let f = fp.to_owned();
        sidecar::blocking(self, move |sm| {
            sm.put_tags(&f, &tags)?;
            sm.publish_status(&f);
            Ok(())
        })
        .await?;
        self.push_machine_settings(fp).await;
        Ok(())
    }

    /// Keeps machine `fp`'s tags where they live (§SM.4.5): on its link record when it has
    /// one, else, for a machine of the site on the LAN only (the site CA's, not revoked),
    /// in [`LAN_TAGS`] until its record is made. Any machine of the machine list can be
    /// tagged, not only one that has been on the link (400 "no such machine"
    /// for one on the LAN). One write, the record looked for in it: a record its first
    /// link made a moment ago takes them, not the table it was just moved out of.
    /// `NotFound` "no such machine" for any other fingerprint.
    fn put_tags(&self, fp: &str, tags: &BTreeMap<String, String>) -> io::Result<()> {
        let on_lan = self
            .0
            .authority
            .devices()
            .iter()
            .any(|d| d.fingerprint == fp && !d.revoked);
        let lan_bytes = serde_json::to_vec(tags).map_err(err)?;
        let kept = self.0.store.write(|w| {
            let m: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            match m {
                Some(mut m) => {
                    m.tags = tags.clone();
                    w.insert(
                        MACHINES,
                        fp,
                        serde_json::to_vec(&m).map_err(err)?.as_slice(),
                    )?;
                    w.remove(LAN_TAGS, fp)?;
                    Ok(true)
                }
                None if on_lan => {
                    if tags.is_empty() {
                        w.remove(LAN_TAGS, fp)?;
                    } else {
                        w.insert(LAN_TAGS, fp, lan_bytes.as_slice())?;
                    }
                    Ok(true)
                }
                None => Ok(false),
            }
        })?;
        if kept {
            // Every machine list from now on says them, not one built before.
            self.records_changed();
            Ok(())
        } else {
            // (A 404, as a pin of no such machine is: the request itself was well formed.)
            Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"))
        }
    }

    /// The tags of each machine on the LAN only that was given some (§SM.4.5), by
    /// fingerprint ([`crate::machines::lan_tags`]).
    pub(crate) fn lan_tags(&self) -> crate::machines::LanTags {
        crate::machines::lan_tags(&self.0.store, self.0.cfg.log_name.as_deref())
    }

    /// Machine `fp`'s record follows its name as its Node reports it on the LAN (a rename
    /// on its panel, `name` as `report` says it): once it no longer reports, its record's
    /// name is what names it (the machine list, its events, `crate::machines::name_now`),
    /// and that was the name from its last hello, from before the rename (one
    /// machine showed as "machine r" and "R"). Made safe as a hello's name; its topic stays
    /// as made (§SM.4.5). Nothing without a record or when the names agree.
    pub(crate) fn follow_name(&self, fp: &str, name: &str) {
        let Some(name) = hello_name(&serde_json::json!({ "name": name })) else {
            return;
        };
        if self.machine(fp).is_none_or(|m| m.name == name) {
            return;
        }
        match self.update_machine(fp, |m| m.name = name.clone()) {
            Ok(Some(_)) => {
                self.publish_status(fp);
                self.name_told(fp);
            }
            Ok(None) => {}
            Err(e) => self.log(&format!("site manager: {name} (renamed)'s record: {e}")),
        }
    }

    /// Machine `fp` has another name now: `name_taken` told when another machine of the site
    /// has that name already, and over when it next takes one of its own. (Names are the
    /// machines' own: whoever goes by one is told that it doesn't say which any more.)
    pub(in crate::link::server) fn name_told(&self, fp: &str) {
        let Ok(all) = self.machines() else {
            return;
        };
        let Some(m) = all.iter().find(|m| m.fingerprint == fp) else {
            return;
        };
        let other = all
            .iter()
            .find(|o| !o.revoked && o.fingerprint != fp && o.name == m.name);
        let mut ev = serde_json::json!({
            "event": "name_taken", "fingerprint": fp, "machine": m.topic, "name": m.name,
        });
        match other {
            Some(o) => {
                ev["level"] = "warning".into();
                ev["text"] = format!("{}: another machine has this name already", m.name).into();
                ev["other"] = o.fingerprint.clone().into();
            }
            None => {
                ev["level"] = "ok".into();
                ev["text"] = format!("{}: has a name of its own", m.name).into();
                ev["over"] = true.into();
            }
        }
        self.0.journal.outage(ev);
    }

    /// Machine `fp`'s values (one item's): its record follows the name it holds as
    /// `node/name` (its Node's name as it reports it, sent on the link), as
    /// [`Self::follow_name`]: a machine on the link alone renamed shows its new name at once.
    pub(crate) fn note_name(&self, fp: &str, vals: &[idn_link::Value]) {
        if let Some(name) = vals
            .iter()
            .rev()
            .find(|v| v.name == "node/name")
            .and_then(|v| v.value.as_str())
            .filter(|n| !n.trim().is_empty())
        {
            self.follow_name(fp, name);
        }
    }
}
