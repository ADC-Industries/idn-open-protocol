//! The broker's users: set, removed, listed, and logins checked.

use super::*;

impl Broker {
    /// Adds or changes a login.
    pub fn set_user(&self, name: &str, password: &str) -> io::Result<()> {
        if name.is_empty() || password.len() < 8 {
            return Err(idn_common::err::invalid_input(
                "a user name, and a password of 8 characters or more",
            ));
        }
        let h = idn_web::hash_password(password)?;
        self.db_write(|w| w.insert(USERS, name, h.as_str()))?;
        self.log_out(name);
        Ok(())
    }

    /// Login `name`'s live connections closed: removed, or its password changed (one
    /// already connected went on publishing commands with the login gone).
    fn log_out(&self, name: &str) {
        let st = self.0.state.lock_ok();
        for (id, l) in &st.live {
            if st
                .sessions
                .get(id)
                .is_some_and(|s| s.user.as_deref() == Some(name))
            {
                let _ = l.tx.send(Out::LoginGone);
            }
        }
    }

    /// Adds or changes login `name`, and removes every other: the one a program's settings
    /// name is the only one that gets in.
    pub fn only_login(&self, name: &str, password: &str) -> io::Result<()> {
        self.set_user(name, password)?;
        for old in self.users()? {
            if old != name {
                self.remove_user(&old)?;
            }
        }
        Ok(())
    }

    /// Removes a login: its live connections closed, its kept sessions and what waited in
    /// them forgotten. (Kept, they refused their client ids to the login that took its
    /// place until they expired.) Whether there was one.
    pub fn remove_user(&self, name: &str) -> io::Result<bool> {
        let gone = self.db_write(|w| w.remove(USERS, name))?.is_some();
        self.log_out(name);
        let theirs: Vec<String> = {
            let mut st = self.0.state.lock_ok();
            let State { live, sessions, .. } = &mut *st;
            let theirs: Vec<String> = sessions
                .iter()
                .filter(|(_, s)| s.user.as_deref() == Some(name))
                .map(|(c, _)| c.clone())
                .collect();
            for c in &theirs {
                sessions.remove(c);
                // (Told above; no longer the session's, it changes nothing as it ends.)
                live.remove(c);
            }
            theirs
        };
        for c in &theirs {
            self.save_session(c, false)?;
        }
        Ok(gone)
    }

    pub fn users(&self) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        self.db_read(|r| {
            r.scan(USERS, .., false, |k, _| {
                out.push(k);
                Ok(true)
            })
        })?;
        Ok(out)
    }

    /// Whether `password` is `name`'s: [`LoginRefused::Busy`] when the users can't be
    /// read now.
    pub(super) fn check_login(&self, name: &str, password: &str) -> Result<(), LoginRefused> {
        judge(self.db_read(|r| r.get(USERS, name)), password)
    }

    /// A login's check: the try counted against the address ([`Logins`]: 5 wrong in a
    /// minute), then a turn among the password checks (at most four at once, each on a
    /// blocking thread). A machine whose programs all log in at once isn't refused the
    /// right password for tries of its own still being checked: they wait. Refused with
    /// what the CONNACK says: a login that got no turn in time, or whose check failed to
    /// run, as "server busy", its password not called wrong (nothing stays counted).
    pub(super) async fn login(
        &self,
        name: &str,
        password: &str,
        remote: &str,
    ) -> Result<(), ConnectReturnCode> {
        // An address that isn't one (not over TCP) is counted with every other such.
        let from = idn_common::net::ip_of_addr(remote);
        let (me, name, password) = (self.clone(), name.to_owned(), password.to_owned());
        let who = name.clone();
        let checked = self
            .0
            .logins
            .check_in_turn_async(from, Some(&who), &self.0.checks, move || {
                me.check_login(&name, &password)
            })
            .await;
        checked.map_err(|e| match e {
            LoginRefused::Busy => ConnectReturnCode::ServerBusy,
            LoginRefused::Wrong | LoginRefused::TooMany => ConnectReturnCode::BadUserNamePassword,
        })
    }
}

/// What a login's password is against the users' answer for its name. A store that gave
/// none couldn't check it: the password isn't called wrong (every device was refused, and
/// soon locked out, while the database was away).
fn judge(hash: io::Result<Option<String>>, password: &str) -> Result<(), LoginRefused> {
    let Ok(hash) = hash else {
        return Err(LoginRefused::Busy);
    };
    // An unknown name is checked against a stand-in, so it takes as long as a known
    // one: the time doesn't tell which names exist.
    static STAND_IN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let right = match hash {
        Some(h) => idn_web::verify_password(&h, password),
        None => {
            let h = STAND_IN.get_or_init(|| idn_web::hash_password("stand-in").unwrap_or_default());
            let _ = idn_web::verify_password(h, password);
            false
        }
    };
    right.then_some(()).ok_or(LoginRefused::Wrong)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A user store that gives no answer is "busy", not a wrong password.
    #[test]
    fn a_store_that_does_not_answer_is_not_a_wrong_password() {
        let away = Err(io::Error::other("the database is away"));
        assert_eq!(judge(away, "a long password"), Err(LoginRefused::Busy));
        assert_eq!(judge(Ok(None), "a long password"), Err(LoginRefused::Wrong));
        let hash = idn_web::hash_password("a long password").unwrap();
        assert_eq!(judge(Ok(Some(hash.clone())), "a long password"), Ok(()));
        assert_eq!(
            judge(Ok(Some(hash)), "another password"),
            Err(LoginRefused::Wrong)
        );
    }
}
