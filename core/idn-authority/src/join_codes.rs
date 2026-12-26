//! The site's join mode and its join codes (§E.10.10): issued by the Site Manager,
//! single use, 10 minutes, 5 tries, kept across restarts.

use super::*;
use idn_open_protocol::trust::join_code::{
    Burned, IssuedCode, JOIN_MODE_KEY, JoinCodeInfo, JoinMode,
};

impl Authority {
    /// How machines join this site: the site option `join.mode` (§E.20.3); a site without
    /// it is in [`JoinMode::Approval`].
    pub fn join_mode(&self) -> JoinMode {
        self.0
            .options
            .lock_ok()
            .options
            .for_device("")
            .get(JOIN_MODE_KEY)
            .and_then(JoinMode::parse)
            .unwrap_or_default()
    }

    /// Sets how machines join (the site option `join.mode`, pushed like any other).
    /// Returns the options' new version.
    pub fn set_join_mode(&self, mode: JoinMode) -> io::Result<u64> {
        self.set_option(
            &idn_open_protocol::trust::options::OptionScope::Site,
            JOIN_MODE_KEY,
            mode.as_str(),
        )
    }

    /// A new join code from `issuer` (a Site Manager user): six digits, good for one
    /// machine within 10 minutes and 5 wrong tries. Kept on disk at once. Past four codes
    /// waiting, the oldest is burned.
    pub fn issue_join_code(&self, issuer: &str) -> io::Result<IssuedCode> {
        let now = idn_common::epoch::secs();
        let (issued, burned) = self.0.joins.lock_ok().codes.issue(issuer, now);
        self.save_codes()?;
        self.burned(burned.into_iter());
        Ok(issued)
    }

    /// The join codes waiting, oldest first: their expiry and tries, not the codes.
    pub fn join_codes(&self) -> Vec<JoinCodeInfo> {
        let now = idn_common::epoch::secs();
        self.0.joins.lock_ok().codes.info(now)
    }

    /// Takes the join code `id` back before it is used.
    pub fn cancel_join_code(&self, id: u64) -> io::Result<()> {
        if !self.0.joins.lock_ok().codes.cancel(id) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no join code {id}"),
            ));
        }
        self.save_codes()
    }

    /// Writes the join codes: the text made under the state lock, written after it is
    /// released (each typed-code try saves, and many addresses may try at once), one save
    /// at a time (`saving`), so the text made last is the one written last.
    fn save_codes(&self) -> io::Result<()> {
        let _saving = self.0.saving.lock_ok();
        let t = self.0.joins.lock_ok().codes.text();
        self.0
            .lists_store
            .write(&[(super::store::CODES_PART, t.as_bytes())])
    }

    pub(super) fn burned(&self, b: impl Iterator<Item = Burned>) {
        for b in b {
            self.event(match b {
                Burned::Tries(id) => AuthorityEvent::CodeBurned {
                    id,
                    replaced: false,
                },
                Burned::Replaced(id) => AuthorityEvent::CodeBurned { id, replaced: true },
            });
        }
    }

    /// One try of each waiting code taken for an exchange starting now (saved first, so
    /// that stopping half-way or a restart never gives a try back): (id, code).
    pub(super) fn take_code_tries(&self) -> io::Result<Vec<(u64, String)>> {
        let now = idn_common::epoch::secs();
        let t = {
            let mut st = self.0.joins.lock_ok();
            st.codes.prune(now);
            st.codes.take_tries(now)
        };
        if !t.is_empty() {
            self.save_codes()?;
        }
        Ok(t)
    }

    /// The exchange proved the code `used` (single use: gone); the others it ran against
    /// get their try back. `false`: the code was gone already (another exchange used it,
    /// or it was cancelled), so this one may not enrol. When that can't be written, the
    /// code is good again, its try taken: nobody joined with it.
    pub(super) fn code_matched(&self, used: u64, others: &[u64]) -> io::Result<bool> {
        let there = self.0.joins.lock_ok().codes.matched(used, others);
        let saved = self.save_codes();
        if there {
            let mut st = self.0.joins.lock_ok();
            st.codes.settle(used, saved.is_ok());
        }
        saved.map(|()| there)
    }

    /// The exchange over `ids` failed (a wrong code, or the device stopped): the tries
    /// stay taken, `addr` gets a failure. Returns the most tries left, and the codes
    /// burned now (for [`burned`](Self::burned), after the wrong try is told).
    pub(super) fn code_failed(&self, ids: &[u64], addr: Option<IpAddr>) -> (u32, Vec<Burned>) {
        let now = idn_common::epoch::secs();
        let (left, burned) = {
            let mut st = self.0.joins.lock_ok();
            st.codes.note_fail(addr, now);
            st.codes.failed(ids)
        };
        if let Err(e) = self.save_codes() {
            idn_open_protocol::log::log(&format!("trust: keeping the join codes: {e}"));
        }
        (left, burned)
    }

    /// Seconds until `addr` may try a code again, if it is refused now (10 failures in
    /// 10 minutes).
    pub(super) fn code_limited(&self, addr: Option<IpAddr>) -> Option<u64> {
        let now = idn_common::epoch::secs();
        self.0.joins.lock_ok().codes.limited(addr, now)
    }
}
