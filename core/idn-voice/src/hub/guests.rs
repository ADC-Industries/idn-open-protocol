//! Guests' talk in the recordings: so many minutes a session, a channel and in all a day.
//! Past them they talk on, unrecorded. (Anyone let in without an account could fill the
//! recordings' disk, and the site's database with them.)

use super::{Hub, State, now_ms};
use crate::model::Settings;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

/// What a minute of a guest's talk may bring, in bytes a millisecond (64 kbit/s): more
/// counts as more time.
const BYTES_PER_MS: u64 = 8;
/// The counts start again this long after their first.
const DAY: Duration = Duration::from_secs(24 * 3600);

/// The guests' talk recorded today, in milliseconds.
#[derive(Default)]
pub(super) struct GuestsRecorded {
    since: Option<Instant>,
    all: u64,
    channels: HashMap<u32, u64>,
    /// The limits reached today, by their setting's name, and when (told once each).
    reached: BTreeMap<&'static str, i64>,
}

/// How long a guest's talk of `bytes` counts, on for `on` so far.
pub(super) fn talk_ms(on: Duration, bytes: u64) -> u64 {
    (on.as_millis() as u64).max(bytes / BYTES_PER_MS)
}

/// Whether guests' talk isn't to be recorded at all (a limit set to 0).
pub(super) fn off(s: &Settings) -> bool {
    [
        s.guest_record_session_min,
        s.guest_record_channel_min,
        s.guest_record_all_min,
    ]
    .contains(&0)
}

impl GuestsRecorded {
    /// Another day: counted afresh.
    fn day(&mut self) {
        if self.since.is_none_or(|t| t.elapsed() >= DAY) {
            *self = GuestsRecorded {
                since: Some(Instant::now()),
                ..Default::default()
            };
        }
    }

    /// `ms` more recorded in `channel`.
    pub(super) fn add(&mut self, channel: u32, ms: u64) {
        self.day();
        self.all += ms;
        *self.channels.entry(channel).or_default() += ms;
    }

    /// The limit reached for a guest whose session has had `session` ms recorded, in
    /// `channel`: its setting's name.
    pub(super) fn over(
        &mut self,
        channel: u32,
        session: u64,
        s: &Settings,
    ) -> Option<&'static str> {
        self.day();
        let here = self.channels.get(&channel).copied().unwrap_or(0);
        [
            ("guest_record_all_min", self.all, s.guest_record_all_min),
            ("guest_record_channel_min", here, s.guest_record_channel_min),
            (
                "guest_record_session_min",
                session,
                s.guest_record_session_min,
            ),
        ]
        .into_iter()
        .find(|(_, ms, min)| *ms >= u64::from(*min) * 60_000)
        .map(|(name, ..)| name)
    }
}

impl Hub {
    /// Limit `which` reached: guests' talk it holds isn't recorded for the rest of the day.
    /// Said once a day each, in the log and the audit; the status has it meanwhile.
    pub(super) fn guests_unrecorded(&self, r: &mut GuestsRecorded, which: &'static str) {
        if r.reached.contains_key(which) {
            return;
        }
        r.reached.insert(which, now_ms());
        crate::log_as(
            self.log_name.as_deref(),
            &format!(
                "voice: guests' talk isn't recorded any more today: {which} is reached (they \
                 can still talk)"
            ),
        );
        self.host
            .audit("voice", "voice.guests_unrecorded", json!({"limit": which}));
    }

    /// The limits on guests' recorded talk reached today: `[{"limit", "since_ms"}]`, `limit`
    /// the setting's name. For the host to tell its operator of; empty: none.
    pub fn guests_unrecorded_now(&self) -> Vec<Value> {
        Self::guest_limits_reached(&mut self.st.lock_ok())
    }

    pub(super) fn guest_limits_reached(st: &mut State) -> Vec<Value> {
        st.guests_recorded.day();
        st.guests_recorded
            .reached
            .iter()
            .map(|(limit, at)| json!({"limit": limit, "since_ms": at}))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::{LoginRefused, User};

    /// A host that keeps the audit.
    #[derive(Default)]
    struct Audit(Mutex<Vec<String>>);

    impl Host for Audit {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            Vec::new()
        }
        fn audit(&self, _: &str, what: &str, _: Value) {
            self.0.lock_ok().push(what.to_owned());
        }
    }

    /// Guests' talk is recorded up to the day's minutes; then it goes on unrecorded, said
    /// once, and a signed-in person's is recorded as ever.
    #[test]
    fn guests_fill_no_more_than_their_share_of_the_recordings() {
        let d = idn_common::testing::TempDir::new("voice-guest-rec");
        let store = Store::open(d.path(), None).unwrap();
        let host = Arc::new(Audit::default());
        let h = Hub::new(store, d.path().to_path_buf(), host.clone(), None).unwrap();
        let hall = serde_json::from_value(json!({
            "id": 0, "name": "Hall", "kind": "walkie", "access": "guest", "record": true,
        }))
        .unwrap();
        let hall = h.put_channel(hall).unwrap().id;
        let mut kept = Vec::new();
        let mut join = |who: Who| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            kept.push(rx);
            let id = h.connect(who, tx).unwrap().0;
            h.join(id, hall, None).unwrap();
            id
        };
        let guest = join(Who::default());
        let bob = join(Who {
            name: "bob".into(),
            user: true,
            ..Default::default()
        });
        let recorded = |id: Sid| {
            let st = h.st.lock_ok();
            let t = st.sessions[&id].talk.as_ref().expect("talking");
            t.recordings.len()
        };
        let talk = |id: Sid| h.talk_start(id, Target::Channel(hall), 0).unwrap();
        talk(guest);
        h.media_in(guest, &[0xF8; 4000]);
        assert_eq!(recorded(guest), 1);
        // Nearly a day's worth: the next packet is the last recorded.
        {
            let mut st = h.st.lock_ok();
            let all = u64::from(st.settings.guest_record_all_min) * 60_000;
            assert_eq!(st.guests_recorded.all, 500, "its bytes count as time");
            st.guests_recorded.add(9, all - 501);
        }
        h.media_in(guest, &[0xF8; 4000]);
        assert_eq!(recorded(guest), 0, "talks on, unrecorded");
        h.talk_stop(guest);
        talk(guest);
        assert_eq!(recorded(guest), 0);
        h.talk_stop(guest);
        talk(bob);
        h.media_in(bob, &[0xF8; 4000]);
        assert_eq!(recorded(bob), 1);
        h.talk_stop(bob);
        assert_eq!(
            h.guests_unrecorded_now()[0]["limit"],
            "guest_record_all_min"
        );
        idn_common::testing::wait_for("the audit", Duration::from_secs(10), || {
            let a = host.0.lock_ok();
            a.iter().any(|w| w == "voice.guests_unrecorded")
        });
        // The next day.
        h.st.lock_ok().guests_recorded = Default::default();
        talk(guest);
        assert_eq!(recorded(guest), 1);
        assert!(h.guests_unrecorded_now().is_empty());
        h.talk_stop(guest);
        h.finish_recordings();
        let told = host.0.lock_ok();
        let n = told.iter().filter(|w| *w == "voice.guests_unrecorded");
        assert_eq!(n.count(), 1);
    }

    /// Each limit by itself, and none recorded with one set to 0.
    #[test]
    fn each_guest_limit_counts_by_itself() {
        let s = Settings::default();
        let mut r = guests::GuestsRecorded::default();
        assert_eq!(r.over(1, 0, &s), None);
        let hour = 3_600_000;
        assert_eq!(r.over(1, hour, &s), Some("guest_record_session_min"));
        r.add(1, u64::from(s.guest_record_channel_min) * 60_000);
        assert_eq!(r.over(1, 0, &s), Some("guest_record_channel_min"));
        assert_eq!(r.over(2, 0, &s), None);
        assert!(!guests::off(&s));
        assert!(guests::off(&Settings {
            guest_record_all_min: 0,
            ..Settings::default()
        }));
    }
}
