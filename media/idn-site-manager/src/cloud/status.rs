//! The cloud backup in the Site Manager's status.

use super::*;

/// A machine's `answer` as it is shown: a job's next try said a while ago is not once its time
/// has come (0, as while it is tried).
fn shown(answer: &Value) -> Value {
    let mut v = answer.clone();
    let jobs = v.pointer_mut("/backup/jobs").and_then(Value::as_array_mut);
    for j in jobs.into_iter().flatten() {
        if let Some(at) = j["retry_at"].as_u64() {
            j["retry_at"] = json!(idn_common::epoch::still_to_come(at).unwrap_or(0));
        }
    }
    v
}

impl State {
    /// For the status: the settings, the copy here, each machine's.
    pub(crate) fn cloud_state(&self) -> Value {
        let s = self.cloud_settings();
        // Why the backup, on, can't be made from here, or that its settings were lost ("": it
        // can, or it was turned off).
        let location_error = if s.damaged {
            settings::DAMAGED.to_owned()
        } else {
            self.plan_of(&s).broken().unwrap_or_default().to_owned()
        };
        // The site's machines (revoked or removed ones left out of the status) and which
        // are online now: an offline one's last answer is said as that.
        let members: BTreeMap<String, bool> = {
            let link = self.link_side.lock_ok().clone();
            self.authority
                .devices()
                .into_iter()
                .filter(|d| !d.revoked)
                .map(|d| {
                    let on = link.as_ref().is_some_and(|l| l.online(&d.fingerprint));
                    (d.fingerprint, on)
                })
                .collect()
        };
        let runner = &self.cloud.runner;
        let (here, verify, site_restore) = (
            runner.status(),
            runner.check_state(),
            runner.restore_state(),
        );
        self.cloud_record();
        let c = self.cloud.running.lock_ok();
        let folder = |fp: &str| s.machines.get(fp).cloned().unwrap_or_default();
        let machines: serde_json::Map<String, Value> = c
            .machines
            .iter()
            .filter_map(|(fp, m)| {
                let online = *members.get(fp)?;
                Some((
                    fp.clone(),
                    json!({"at": m.at.max(m.told_at), "answer": shown(&m.answer), "online": online,
                        "folder": folder(fp)}),
                ))
            })
            .collect();
        let restores = c
            .machines
            .iter()
            .filter(|(fp, _)| members.contains_key(*fp))
            .map(|(fp, m)| {
                let folder = Some(folder(fp)).filter(|f| !f.is_empty());
                (folder.unwrap_or_else(|| fp.clone()), &m.answer)
            });
        let mut v = json!({
            "on": s.on, "location": s.location,
            "overdue_days": s.overdue_days,
            "location_error": location_error,
            "machine": self.own_folder(&s),
            "here": here,
            "machines": machines,
            "now_at": c.now_at,
            "copies": c.record.as_ref().map(watch::Record::copies_json).unwrap_or_else(|| json!([])),
            "verify": verify,
            "restore": restore::status_of(site_restore, restores),
            "rclone": idn_rclone::RCLONE_VERSION,
        });
        s.rules.put(&mut v);
        s.parts.put(&mut v);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_next_try_that_has_passed_is_not_shown() {
        let later = idn_common::epoch::secs() + 60;
        let answer = |retry_at: [u64; 3]| {
            let [waits, runs, worked] = retry_at;
            json!({"has": {"library": true}, "backup": {"location": "loc-a", "jobs": [
                {"name": "library", "running": false, "failed_at": 7, "retry_at": waits},
                {"name": "recordings", "running": true, "failed_at": 7, "retry_at": runs},
                {"name": "settings", "running": false, "failed_at": 0, "retry_at": worked}]}})
        };
        assert_eq!(shown(&answer([later, 0, 0])), answer([later, 0, 0]));
        assert_eq!(shown(&answer([9, 0, 0])), answer([0, 0, 0]));
        // Answers with no copy stay as they are.
        for a in [
            Value::Null,
            json!({"backup": null}),
            json!({"error": "no answer", "code": "offline"}),
        ] {
            assert_eq!(shown(&a), a);
        }
    }
}
