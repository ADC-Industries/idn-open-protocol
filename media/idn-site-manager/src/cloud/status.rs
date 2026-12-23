//! The cloud backup in the Site Manager's status.

use super::*;

impl State {
    /// For the status: the settings, the copy here, each machine's.
    pub(crate) fn cloud_state(&self) -> Value {
        let s = self.cloud_settings();
        // Why the backup, on, can't be made from here ("": it can, or it is off).
        let location_error = self.plan_of(&s).broken().unwrap_or_default().to_owned();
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
                    json!({"at": m.at, "answer": m.answer, "online": online,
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
