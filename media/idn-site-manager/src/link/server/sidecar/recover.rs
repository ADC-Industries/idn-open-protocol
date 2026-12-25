//! Machines recovered after a restore (sidecar §SC.6): a machine that enrolled after the
//! snapshot the Site Manager was restored from links with a certificate the site CA
//! signed, but its record is gone. Unless it is revoked, it is taken back: its record made
//! again from what the link says, audited `machine.recovered`. No one visits the plant.

use super::*;

impl SiteManager {
    /// The record for machine `fp`, made again, when the Site Manager doesn't know it but
    /// its certificate (already checked against the site CA and its revocation list) says
    /// it belongs here; `None` when it may not be taken back (revoked or denied).
    /// `hello`: the machine's hello (`name`, `version`, and `tags` when it sends them).
    pub(crate) fn recover_machine(&self, fp: &str, hello: &serde_json::Value) -> Option<Machine> {
        // (The revoked list unread: not taken back now; it tries again.)
        if !fingerprint_ok(fp)
            || self.listed_revoked(fp).unwrap_or(true)
            || self.0.authority.is_denied(fp)
        {
            return None;
        }
        // One new record at a time.
        let _one = self.0.new_records.lock_ok();
        if let Some(m) = self.machine(fp) {
            return Some(m); // another link made it a moment ago
        }
        let name = hello
            .get("name")
            .and_then(|n| n.as_str())
            .map(|n| {
                n.trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect::<String>()
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("machine-{}", &fp[..8]));
        let tags = recovered_tags(hello);
        let topic = match self.unique_topic(&name, fp) {
            Ok(t) => t,
            Err(e) => {
                self.log(&format!("site manager: recovering {fp}: {e}"));
                return None;
            }
        };
        let now = wire::now_ms();
        let m = Machine {
            fingerprint: fp.to_owned(),
            topic,
            name,
            tags,
            enrolled_ms: now,
            last_seen_ms: now,
            version: hello
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned(),
            carrier: crate::link::server::updates::carrier_of(hello),
            revoked: false,
            left: false,
            online: None,
        };
        // Written in one transaction that checks the revoked list and the record again: an
        // apply listing it (or another link recovering it) meanwhile is seen here, never
        // undone by a record written back unrevoked.
        let written = self.0.store.write(|w| {
            if w.get(REVOKED, fp)?.is_some() {
                return Ok(Recovered::Revoked);
            }
            let there: Option<Machine> = w
                .get(MACHINES, fp)?
                .and_then(|v| serde_json::from_slice(&v).ok());
            if there.is_none() {
                w.insert(
                    MACHINES,
                    fp,
                    serde_json::to_vec(&m).map_err(err)?.as_slice(),
                )?;
            }
            Ok(match there {
                Some(other) => Recovered::There(Box::new(other)),
                None => Recovered::Made,
            })
        });
        match written {
            Ok(Recovered::Made) => {}
            Ok(Recovered::There(other)) => return Some(*other),
            Ok(Recovered::Revoked) => return None,
            Err(e) => {
                self.log(&format!("site manager: recovering {fp}: {e}"));
                return None;
            }
        }
        self.records_changed();
        let detail = serde_json::json!({ "fingerprint": m.fingerprint, "name": m.name,
            "tags": m.tags, "version": m.version });
        self.audit("machine", &m.topic, "machine.recovered", detail.clone());
        let mut ev = detail;
        ev["event"] = "recovered".into();
        ev["machine"] = m.topic.clone().into();
        self.journal(ev);
        self.publish_status(fp);
        self.log(&format!(
            "site manager: {} recovered (its certificate is the site's; its record was gone, \
             as after a restore)",
            m.name
        ));
        Some(m)
    }
}

/// How a recovery's write went.
enum Recovered {
    /// Its record made.
    Made,
    /// Another link made it a moment ago.
    There(Box<Machine>),
    /// Listed revoked meanwhile: not taken back.
    Revoked,
}

/// The tags a recovering machine says it was given (only valid ones), else none: the
/// application sets them again (`PUT /api/machines/{fp}/tags`).
fn recovered_tags(hello: &serde_json::Value) -> BTreeMap<String, String> {
    let ok = super::super::enrol::tag_ok;
    hello
        .get("tags")
        .and_then(|t| t.as_object())
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .filter(|(k, v)| ok(k) && ok(v))
                .take(32)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_valid_tags_are_taken_back() {
        let h = serde_json::json!({ "tags": { "plant": "PD", "bad key": "x", "n": 3 } });
        let t = recovered_tags(&h);
        assert_eq!(t.len(), 1);
        assert_eq!(t.get("plant").map(String::as_str), Some("PD"));
        assert!(recovered_tags(&serde_json::json!({})).is_empty());
    }
}
