//! The site's users (one list, §SM.3.1, kept by [`crate::users::Users`]) and the site's
//! one audit (§SM.3.3): the `audit` table of the store, kept append-only and published on
//! `idn/site/events`. The users' audit (`web::audit`, written by the API, Voice and the
//! link) goes into it through [`StoreAudit`] while the link component runs.

use super::*;

impl SiteManager {
    /// Checks a login against the site's users (§SM.3.1); `None` if the name or password
    /// is wrong. No name, or `admin`: the built-in administrator, whose password is the
    /// site password (`IDN_SITE_PASSWORD`, the
    /// `admin-password` command).
    pub fn verify_user(&self, name: &str, password: &str) -> Option<Role> {
        let site = crate::site_password_hash(self.data_dir());
        self.0
            .users
            .verify(name, password, site.as_deref())
            .map(|(_, r)| r)
    }

    /// A user's stored password hash (`admin`: the site password's), for IDN Voice's
    /// password stamp: its logins and sessions end when it changes.
    pub fn password_hash(&self, name: &str) -> Option<String> {
        if name.is_empty() || name == crate::users::ADMIN {
            return crate::site_password_hash(self.data_dir());
        }
        self.0.users.password_hash(name)
    }

    /// Adds or changes a user (the site's one list, §SM.3.1); the user's tokens issued
    /// until now are withdrawn and their sessions on the LAN API end. An empty password
    /// keeps theirs; no role keeps theirs (a new user: a viewer).
    pub fn set_user(&self, name: &str, password: &str, role: Option<Role>) -> io::Result<()> {
        let existed = self.0.users.role(name.trim()).is_some();
        self.0.users.set(name, Some(password), role)?;
        if existed {
            self.withdraw_user_tokens(name.trim());
            self.user_changed(name.trim());
        }
        self.files_changed();
        Ok(())
    }

    /// Sets the site password (the built-in administrator's, §SM.3.1) and sends it to the
    /// store's copy of the folder at once.
    pub fn set_admin_password(&self, password: &str) -> io::Result<()> {
        crate::set_password(self.data_dir(), password)?;
        self.files_changed();
        Ok(())
    }

    /// The users (name, role); the built-in administrator isn't listed.
    pub fn users(&self) -> io::Result<Vec<(String, Role)>> {
        Ok(self.0.users.list())
    }

    /// Removes a user; `false` if there was none. Their tokens are withdrawn.
    pub fn remove_user(&self, name: &str) -> io::Result<bool> {
        let gone = self.0.users.remove(name)?;
        if gone {
            self.withdraw_user_tokens(name.trim());
            self.user_changed(name.trim());
            self.files_changed();
        }
        Ok(gone)
    }

    /// The caller a token on the API is (§SM.3.5, §SM.11): a named API key or an access
    /// token for [`crate::tokens::SITE_API`], checked against the site CA, its life and
    /// the user's "not before" (a revoked key's included): its role and the name its
    /// changes are audited under (`key:<id>` for a key). `None`: not one, or the users
    /// can't be read (refused rather than taken at the token's own scope).
    ///
    /// A named key has its scope's role. An access token has its site user's role now,
    /// at most its scope's; one whose subject is no user of the site (a host program's own
    /// user) has its scope's role.
    pub(crate) fn token_caller(&self, tok: &str) -> Option<(Role, String)> {
        use idn_open_protocol::trust::token::{self, Scope};
        let a = &self.0.authority;
        let (public, site) = (a.ca_public(), a.site_id());
        let opts = a.options();
        let c = token::verify(
            tok,
            &token::Expect {
                ca_public: &public,
                site: &site,
                engine: crate::tokens::SITE_API,
                machine: "*",
                now: idn_common::epoch::secs(),
            },
            |user| token::not_before(&opts, "", user),
        )
        .ok()?;
        let most = if c.scope == Scope::Control {
            Role::Admin
        } else {
            Role::Viewer
        };
        let role = if c.key {
            most
        } else {
            match self.0.users.try_role(&c.sub) {
                // A user of the site's: their role now, at most the token's.
                Ok(Some(r)) => r.min(most),
                // Not a site user: a host program's own user (its tokens look the same),
                // given the token's scope as before.
                Ok(None) => most,
                Err(e) => {
                    idn_open_protocol::log::log(&format!(
                        "site manager: a token for {:?} refused: {e}",
                        c.sub
                    ));
                    return None;
                }
            }
        };
        if let Some(id) = c.sub.strip_prefix("key:").filter(|_| c.key) {
            self.key_used(id);
        }
        Some((role, c.sub))
    }

    /// A named key used here: told on (its `last_used`), at most once a minute a key.
    fn key_used(&self, id: &str) {
        {
            let mut noted = self.0.keys_noted.lock_ok();
            let now = std::time::Instant::now();
            if noted
                .get(id)
                .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(60))
            {
                return;
            }
            noted.insert(id.to_owned(), now);
        }
        let hook = self.0.key_used.lock_ok().clone();
        if let Some(f) = hook {
            f(id);
        }
    }

    /// The user's sessions elsewhere (the LAN API's) told to end.
    fn user_changed(&self, user: &str) {
        let hook = self.0.user_changed.lock_ok().clone();
        if let Some(f) = hook {
            f(user);
        }
    }

    /// `user`'s tokens issued until now withdrawn: their "not before" (§SM.3.5), a site
    /// option every machine gets.
    fn withdraw_user_tokens(&self, user: &str) {
        use idn_open_protocol::trust::{OptionScope, token};
        let now = idn_common::epoch::secs();
        if let Err(e) = self.0.authority.set_option(
            &OptionScope::Site,
            &token::not_before_key(user),
            &(now + 1).to_string(),
        ) {
            idn_open_protocol::log::log(&format!(
                "site manager: {user}'s tokens not withdrawn: {e}"
            ));
        }
    }

    /// Records one audit entry in the site's one audit (§SM.3.3): the `audit` table,
    /// kept append-only (two years), each entry also published on `idn/site/events`.
    pub fn audit(&self, user: &str, machine: &str, kind: &str, detail: serde_json::Value) {
        self.0.users.audit_store().write_line(serde_json::json!({
            "user": user,
            "peer": "",
            "client": "",
            "machine": machine,
            "action": kind,
            "ok": true,
            "error": null,
            "detail": detail,
        }));
    }

    /// A request refused for the caller's role (§SM.3.2): `refused`, not done.
    pub(crate) fn audit_refused(&self, user: &str, detail: serde_json::Value) {
        self.0.users.audit_store().write_line(serde_json::json!({
            "user": user,
            "peer": "",
            "client": "",
            "machine": "",
            "action": "refused",
            "ok": false,
            "error": "the caller's role can't do that",
            "detail": detail,
        }));
    }

    /// The site's users' audit ([`crate::users::Users`], the API's and Voice's, the
    /// link's own above) into the store from now on.
    pub(super) fn audit_into_store(&self) {
        self.0
            .users
            .audit_store()
            .set_sink(Arc::new(StoreAudit(Arc::downgrade(&self.0))));
    }

    /// One line of the audit into the table (`time_ms` and `machine` added when the
    /// line has none), and out on `idn/site/events`; `false` when the table didn't take it
    /// (the caller keeps it elsewhere).
    fn audit_put(&self, line: &serde_json::Value) -> bool {
        let mut rec = line.clone();
        if let Some(o) = rec.as_object_mut() {
            o.entry("time_ms").or_insert_with(|| wire::now_ms().into());
            o.entry("machine").or_insert_with(|| "".into());
        }
        let bytes = serde_json::to_vec(&rec).unwrap_or_default();
        if let Err(e) = self.audit_write(&bytes) {
            idn_open_protocol::log::log(&format!(
                "site manager: audit: {e} (the line kept in the folder's file)"
            ));
            return false;
        }
        // (On the broker only, in the events' shape; the journal keeps the site's events,
        // the audit table the records.)
        let _ = self.0.broker.publish(&Msg::new(
            "idn/site/events",
            serde_json::to_vec(&serde_json::json!({
                "event": "audit",
                "id": idn_open_protocol::random::token_hex(16),
                "time_ms": rec["time_ms"],
                "machine": rec["machine"],
                "audit": rec,
            }))
            .unwrap_or_default(),
            1,
            false,
        ));
        true
    }

    fn audit_write(&self, bytes: &[u8]) -> io::Result<()> {
        const TWO_YEARS_MS: i64 = 2 * 365 * 24 * 3600 * 1000;
        self.0.store.write(|w| {
            let seq = w.get(COUNTS, "audit")?.unwrap_or(0) + 1;
            w.insert(COUNTS, "audit", &seq)?;
            w.insert(AUDIT, &seq, bytes)?;
            // Drop entries older than two years: from the oldest, up to the first that
            // isn't (or can't be read).
            let cutoff = wire::now_ms() - TWO_YEARS_MS;
            let mut old: Vec<u64> = Vec::new();
            w.scan(AUDIT, .., false, |k, v| {
                let expired = serde_json::from_slice::<serde_json::Value>(&v)
                    .ok()
                    .and_then(|j| j.get("time_ms").and_then(|t| t.as_i64()))
                    .is_some_and(|t| t < cutoff);
                if expired {
                    old.push(k);
                }
                Ok(expired)
            })?;
            for k in old {
                w.remove(AUDIT, &k)?;
            }
            Ok(())
        })
    }

    /// Audit entries after sequence `after`, newest first, at most `n`.
    pub fn audit_log(&self, after: u64, n: usize) -> io::Result<Vec<(u64, serde_json::Value)>> {
        // From the newest back, stopping at `n`: the table holds two years.
        let mut out = Vec::new();
        if n == 0 {
            return Ok(out);
        }
        self.0.store.read(|r| {
            r.scan(AUDIT, after.saturating_add(1).., true, |k, v| {
                if let Ok(j) = serde_json::from_slice(&v) {
                    out.push((k, j));
                }
                Ok(out.len() < n)
            })
        })?;
        Ok(out)
    }
}

/// The users' audit's sink (`web::audit::Sink`): its lines into the store's `audit` table
/// and read back from there, each with its `seq`. Holds the Site Manager weakly: once it
/// is gone, the lines go to `audit.jsonl` again.
struct StoreAudit(std::sync::Weak<Shared>);

impl idn_open_protocol::web::audit::Sink for StoreAudit {
    fn write(&self, line: &serde_json::Value) -> bool {
        let Some(s) = self.0.upgrade() else {
            return false;
        };
        SiteManager(s).audit_put(line)
    }

    fn newest(&self, n: usize) -> Option<Vec<serde_json::Value>> {
        let sm = SiteManager(self.0.upgrade()?);
        let lines = sm.audit_log(0, n).ok()?;
        Some(
            lines
                .into_iter()
                .map(|(seq, mut rec)| {
                    if let Some(o) = rec.as_object_mut() {
                        o.insert("seq".into(), seq.into());
                    }
                    rec
                })
                .collect(),
        )
    }
}
