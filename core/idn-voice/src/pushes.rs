//! The site's program's pushes until their apps say they have them. A client that
//! acknowledges app data has a stream here: its pushes carry numbers that count up, each is
//! kept until the client acknowledges its number or its time is over, and after a lost link
//! those left are sent again in order. The client drops a number it has had.
//!
//! A stream is the app's, not the session's: a handset's session resumes and keeps it; a
//! person's doesn't resume, so their app names the stream (its token, from `hello`) as it
//! signs in again, and its new session has it.
//!
//! Here too, what became of each of the last pushes. Nothing here locks, waits or reads a
//! clock: the hub holds it with its state and says the time.

use crate::data::{DataDelivery, Item, PushState};
use crate::model::Settings;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

/// Streams of one person whose apps are away, at most: past it the one away longest ends.
const AWAY_EACH: usize = 8;
/// Pushes whose state is remembered at most, and the states of all of them together; past
/// either the oldest push is forgotten.
const REMEMBERED: (usize, usize) = (4096, 65_536);

/// How much is kept, and how long: the site's settings.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Keep {
    /// Zero: nothing is kept, no push has a number.
    pub time: Duration,
    pub count: usize,
    pub bytes: usize,
    /// How long a push's state can be asked for.
    pub states: Duration,
}

impl Keep {
    pub fn of(s: &Settings) -> Keep {
        Keep {
            time: Duration::from_secs(s.data_keep_s.into()),
            count: s.data_keep_count as usize,
            bytes: s.data_keep_bytes as usize,
            states: Duration::from_secs(s.data_state_s.into()),
        }
    }
}

/// What a client says of app data as it signs in.
#[derive(Clone, Default)]
pub(crate) struct DataAcks {
    /// It acknowledges pushes.
    pub acks: bool,
    /// The stream it had (`data_from` of its last `hello`).
    pub from: Option<String>,
}

impl DataAcks {
    /// `data_ack`: the form of acknowledgement the client speaks (1, the only one).
    pub fn of(data_ack: Option<u64>, from: Option<String>) -> DataAcks {
        let acks = data_ack == Some(1);
        DataAcks {
            acks,
            from: from.filter(|_| acks),
        }
    }
}

/// One push kept.
struct Kept {
    seq: u64,
    push: u64,
    /// The session it was for.
    session: u64,
    item: Item,
    until: Instant,
}

struct Stream {
    key: String,
    token: String,
    /// The session it is on, or was on last.
    session: u64,
    /// Since when no session has it.
    away: Option<Instant>,
    /// The last number given.
    last: u64,
    kept: VecDeque<Kept>,
    bytes: usize,
}

impl Stream {
    /// Whether session `sid` has it.
    fn is_on(&self, sid: u64) -> bool {
        self.away.is_none() && self.session == sid
    }

    fn remove(&mut self, i: usize) -> Option<Kept> {
        let k = self.kept.remove(i)?;
        self.bytes -= k.item.text.len();
        Some(k)
    }
}

struct Remembered {
    at: Instant,
    to: Vec<(String, u64, PushState)>,
}

/// Every stream, and the last pushes' states.
#[derive(Default)]
pub(crate) struct Pushes {
    streams: BTreeMap<u64, Stream>,
    last_stream: u64,
    last_push: u64,
    remembered: BTreeMap<u64, Remembered>,
    /// The states in `remembered`.
    states: usize,
    /// What the program hasn't been told of yet.
    told: VecDeque<DataDelivery>,
    /// Kept ones dropped unacknowledged, since last asked ([`Pushes::take_lost`]).
    lost: u64,
}

impl Pushes {
    /// A new push's id: above every one before, those of an earlier run too (it is no less
    /// than the time, Unix ms), and a whole number in any JSON reader.
    pub fn next_push(&mut self, now_ms: u64) -> u64 {
        self.last_push = (self.last_push + 1).max(now_ms);
        self.last_push
    }

    /// Session `sid` of `key` begins: it goes on with the stream named `from`, if that is
    /// this key's and still there, else has a new one. Its number here.
    pub fn open(&mut self, key: &str, sid: u64, from: Option<&str>) -> u64 {
        use idn_open_protocol::trust::proto::same_secret;
        let found = from.and_then(|t| {
            self.streams
                .iter_mut()
                .find(|(_, s)| s.key == key && same_secret(t.as_bytes(), s.token.as_bytes()))
        });
        if let Some((id, s)) = found {
            s.session = sid;
            s.away = None;
            return *id;
        }
        self.last_stream += 1;
        self.streams.insert(
            self.last_stream,
            Stream {
                key: key.to_owned(),
                token: idn_open_protocol::random::token_b32(24),
                session: sid,
                away: None,
                last: 0,
                kept: VecDeque::new(),
                bytes: 0,
            },
        );
        self.last_stream
    }

    /// Whether stream `id` is session `sid`'s (not taken on by a newer one of its app).
    pub fn is_on(&self, id: u64, sid: u64) -> bool {
        self.streams.get(&id).is_some_and(|s| s.is_on(sid))
    }

    /// The name its client is given for it.
    pub fn token(&self, id: u64) -> Option<&str> {
        self.streams.get(&id).map(|s| s.token.as_str())
    }

    /// Session `sid` ended with its link: its stream waits for its app.
    pub fn leave(&mut self, id: u64, sid: u64, now: Instant) {
        let Some(s) = self.streams.get_mut(&id).filter(|s| s.is_on(sid)) else {
            return;
        };
        s.away = Some(now);
        let key = s.key.clone();
        let away: Vec<(Instant, u64)> = self
            .streams
            .iter()
            .filter(|(_, s)| s.key == key)
            .filter_map(|(id, s)| Some((s.away?, *id)))
            .collect();
        if away.len() > AWAY_EACH
            && let Some((_, oldest)) = away.into_iter().min()
        {
            self.drop_stream(oldest);
        }
    }

    /// Session `sid` ended for good (signed off, signed out): its stream with it.
    pub fn end(&mut self, id: u64, sid: u64) {
        if self.is_on(id, sid) {
            self.drop_stream(id);
        }
    }

    fn drop_stream(&mut self, id: u64) {
        self.drop_kept(id);
        self.streams.remove(&id);
    }

    /// What stream `id` keeps, dropped unacknowledged.
    fn drop_kept(&mut self, id: u64) {
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        s.bytes = 0;
        let (key, kept) = (s.key.clone(), std::mem::take(&mut s.kept));
        for k in kept {
            self.dropped(&key, &k);
        }
    }

    /// Nothing is kept for anyone any more (app data switched off).
    pub fn drop_all(&mut self) {
        let ids: Vec<u64> = self.streams.keys().copied().collect();
        for id in ids {
            self.drop_kept(id);
        }
    }

    /// Stream `id`'s session is `key`'s from now on: what was kept was for the one before.
    pub fn now_of(&mut self, id: u64, key: &str) {
        self.drop_kept(id);
        if let Some(s) = self.streams.get_mut(&id) {
            s.key = key.to_owned();
        }
    }

    /// The streams of the people `keys` chooses whose apps are away, and may still be back.
    pub fn away_of(&self, keys: impl Fn(&str) -> bool, now: Instant, keep: &Keep) -> Vec<u64> {
        self.streams
            .iter()
            .filter(|(_, s)| {
                s.away.is_some_and(|a| now.duration_since(a) < keep.time) && keys(&s.key)
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// Push `push` kept in stream `id`: its number there, and those of the older ones that
    /// went for it, past the limits. (One alone is kept, however long.)
    pub fn keep(
        &mut self,
        id: u64,
        push: u64,
        item: Item,
        now: Instant,
        keep: &Keep,
    ) -> Option<(u64, Vec<u64>)> {
        let s = self.streams.get_mut(&id)?;
        s.last += 1;
        s.bytes += item.text.len();
        s.kept.push_back(Kept {
            seq: s.last,
            push,
            session: s.session,
            item,
            until: now + keep.time,
        });
        let mut gone = Vec::new();
        while s.kept.len() > 1 && (s.kept.len() > keep.count || s.bytes > keep.bytes) {
            gone.extend(s.remove(0));
        }
        let (seq, session, key) = (s.last, s.session, s.key.clone());
        for k in &gone {
            self.dropped(&key, k);
        }
        self.note(push, &key, session, PushState::Waiting, now);
        Some((seq, gone.iter().map(|k| k.seq).collect()))
    }

    /// The client on stream `id`, session `sid`, has the pushes numbered `seqs`; one not
    /// kept any more is passed over.
    pub fn acked(&mut self, id: u64, sid: u64, seqs: &[u64]) {
        let Some(s) = self.streams.get_mut(&id).filter(|s| s.is_on(sid)) else {
            return;
        };
        let key = s.key.clone();
        let mut got = Vec::new();
        for seq in seqs {
            if let Some(i) = s.kept.iter().position(|k| k.seq == *seq) {
                got.extend(s.remove(i));
            }
        }
        for k in got {
            self.became(k.push, &key, k.session, PushState::Delivered);
        }
    }

    /// What stream `id` keeps, by number, in order: to be sent again.
    pub fn left(&self, id: u64) -> Vec<(u64, Item)> {
        let kept = self.streams.get(&id).into_iter().flat_map(|s| &s.kept);
        kept.map(|k| (k.seq, k.item.clone())).collect()
    }

    /// Time has passed: what is past its time dropped, and the streams whose apps didn't
    /// come back, and the states remembered long enough. The numbers dropped of each stream
    /// that is on a session, by that session.
    pub fn tick(&mut self, now: Instant, keep: &Keep) -> Vec<(u64, Vec<u64>)> {
        let (mut gone, mut forget) = (Vec::new(), Vec::new());
        for s in self.streams.values_mut() {
            let mut seqs = Vec::new();
            // (Not only the first ones: the setting may have been longer for those.)
            let mut i = 0;
            while i < s.kept.len() {
                if s.kept[i].until > now {
                    i += 1;
                } else if let Some(k) = s.remove(i) {
                    seqs.push(k.seq);
                    gone.push((s.key.clone(), k));
                }
            }
            if s.away.is_none() && !seqs.is_empty() {
                forget.push((s.session, seqs));
            }
        }
        for (key, k) in &gone {
            self.dropped(key, k);
        }
        self.streams.retain(|_, s| {
            !s.kept.is_empty() || s.away.is_none_or(|a| now.duration_since(a) < keep.time)
        });
        let waits = |r: &Remembered| r.to.iter().any(|(_, _, s)| *s == PushState::Waiting);
        let old: Vec<u64> = self
            .remembered
            .iter()
            .filter(|(_, r)| now.duration_since(r.at) >= keep.states && !waits(r))
            .map(|(id, _)| *id)
            .collect();
        for id in old {
            self.forget(id);
        }
        forget
    }

    /// Push `push` begins, for nobody yet: its state can be asked for.
    pub fn begin(&mut self, push: u64, now: Instant) {
        let to = Vec::new();
        self.remembered.insert(push, Remembered { at: now, to });
        while self.remembered.len() > REMEMBERED.0 {
            self.forget_first();
        }
    }

    /// Push `push` was for session `session` of `key`, and is in `state` there.
    pub fn note(&mut self, push: u64, key: &str, session: u64, state: PushState, now: Instant) {
        let r = self.remembered.entry(push).or_insert_with(|| Remembered {
            at: now,
            to: Vec::new(),
        });
        r.to.push((key.to_owned(), session, state));
        self.states += 1;
        while self.states > REMEMBERED.1 && self.remembered.len() > 1 {
            self.forget_first();
        }
        if state != PushState::Waiting {
            self.tell(push, key, session, state);
        }
    }

    fn forget_first(&mut self) {
        if let Some(id) = self.remembered.keys().next().copied() {
            self.forget(id);
        }
    }

    fn forget(&mut self, push: u64) {
        if let Some(r) = self.remembered.remove(&push) {
            self.states -= r.to.len();
        }
    }

    fn dropped(&mut self, key: &str, k: &Kept) {
        self.lost += 1;
        self.became(k.push, key, k.session, PushState::NotInTime);
    }

    /// A push's last word for one session.
    fn became(&mut self, push: u64, key: &str, session: u64, state: PushState) {
        let to = self.remembered.get_mut(&push).and_then(|r| {
            r.to.iter_mut()
                .find(|(k, s, now)| *now == PushState::Waiting && *s == session && k == key)
        });
        if let Some((_, _, now)) = to {
            *now = state;
        }
        self.tell(push, key, session, state);
    }

    fn tell(&mut self, push: u64, key: &str, session: u64, state: PushState) {
        self.told.push_back(DataDelivery {
            push,
            key: key.to_owned(),
            session,
            state,
        });
    }

    /// What the program is to be told, in order.
    pub fn take_told(&mut self) -> VecDeque<DataDelivery> {
        std::mem::take(&mut self.told)
    }

    /// How many were dropped unacknowledged since last asked.
    pub fn take_lost(&mut self) -> u64 {
        std::mem::take(&mut self.lost)
    }

    /// What became of push `push`, for each session it was for; `None`: not known any more.
    pub fn state(&self, push: u64) -> Option<Vec<DataDelivery>> {
        let r = self.remembered.get(&push)?;
        let to = r.to.iter().map(|(key, session, state)| DataDelivery {
            push,
            key: key.clone(),
            session: *session,
            state: *state,
        });
        Some(to.collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PushState::{Delivered, NoAck, NotInTime, Waiting};

    const KEEP: Keep = Keep {
        time: Duration::from_secs(60),
        count: 32,
        bytes: 1000,
        states: Duration::from_secs(300),
    };

    fn item(text: &str) -> Item {
        Item {
            text: text.into(),
            piece: 1024,
        }
    }

    /// Time as the test says it.
    struct Site {
        p: Pushes,
        start: Instant,
    }

    impl Site {
        fn new() -> Site {
            Site {
                p: Pushes::default(),
                start: Instant::now(),
            }
        }

        fn at(&self, s: u64) -> Instant {
            self.start + Duration::from_secs(s)
        }

        /// A push to stream `id` at second `s`: its id, its number and those that went.
        fn push(&mut self, id: u64, s: u64, text: &str) -> (u64, u64, Vec<u64>) {
            let now = self.at(s);
            let push = self.p.next_push(0);
            self.p.begin(push, now);
            let (seq, gone) = self.p.keep(id, push, item(text), now, &KEEP).unwrap();
            (push, seq, gone)
        }

        fn left(&self, id: u64) -> Vec<u64> {
            self.p.left(id).into_iter().map(|(n, _)| n).collect()
        }

        fn told(&mut self) -> Vec<(u64, u64, PushState)> {
            let told = self.p.take_told();
            told.iter().map(|d| (d.push, d.session, d.state)).collect()
        }

        fn state(&self, push: u64) -> Option<Vec<PushState>> {
            Some(self.p.state(push)?.iter().map(|d| d.state).collect())
        }
    }

    /// A session asleep for 20 s has the push on waking, and the program learns it.
    #[test]
    fn a_push_to_a_sleeping_app_is_there_as_it_wakes() {
        let mut t = Site::new();
        let id = t.p.open("ann", 3, None);
        let (push, seq, _) = t.push(id, 0, "{}");
        assert!(t.p.tick(t.at(20), &KEEP).is_empty());
        assert_eq!(t.left(id), [seq]);
        assert_eq!(t.state(push), Some(vec![Waiting]));
        assert!(t.told().is_empty(), "nothing final yet");
        t.p.acked(id, 3, &[seq]);
        assert_eq!(t.told(), [(push, 3, Delivered)]);
        assert_eq!(t.state(push), Some(vec![Delivered]));
        // Acknowledged again (its first word was lost): nothing more is told.
        t.p.acked(id, 3, &[seq]);
        assert!(t.told().is_empty() && t.p.take_lost() == 0);
    }

    /// Past its time it is dropped, counted, and the program learns that; its late
    /// acknowledgement changes nothing. The state is forgotten in its own time.
    #[test]
    fn past_its_time_it_is_not_in_time() {
        let mut t = Site::new();
        let id = t.p.open("ann", 3, None);
        let (push, seq, _) = t.push(id, 0, "{}");
        assert!(t.p.tick(t.at(59), &KEEP).is_empty());
        assert_eq!(t.p.tick(t.at(60), &KEEP), [(3, vec![seq])]);
        assert_eq!(t.told(), [(push, 3, NotInTime)]);
        assert_eq!(t.p.take_lost(), 1);
        t.p.acked(id, 3, &[seq]);
        assert!(t.told().is_empty());
        t.p.tick(t.at(299), &KEEP);
        assert_eq!(t.state(push), Some(vec![NotInTime]));
        t.p.tick(t.at(300), &KEEP);
        assert_eq!(t.state(push), None);
        assert_eq!(t.p.states, 0);
    }

    /// An app back on a new session with its stream's name has all three, in order; the
    /// delivery is told of the session the push was for. The session it left has no say.
    #[test]
    fn an_app_back_on_another_session_has_what_is_left_in_order() {
        let mut t = Site::new();
        let id = t.p.open("ann", 3, None);
        let token = t.p.token(id).unwrap().to_owned();
        let sent: Vec<_> = (0..4).map(|s| t.push(id, s, "{}")).collect();
        t.p.acked(id, 3, &[1]);
        // The new one is there before the old one is known to be gone.
        assert_eq!(t.p.open("ann", 9, Some(&token)), id);
        t.p.acked(id, 3, &[2]);
        t.p.leave(id, 3, t.at(5));
        assert!(t.p.is_on(id, 9) && !t.p.is_on(id, 3));
        assert_eq!(t.left(id), [2, 3, 4]);
        t.p.acked(id, 9, &[2, 3, 4]);
        assert!(t.left(id).is_empty());
        let want: Vec<_> = sent.iter().map(|(p, _, _)| (*p, 3, Delivered)).collect();
        assert_eq!(t.told(), want);
        // The numbers go on.
        assert_eq!(t.push(id, 6, "{}").1, 5);
    }

    /// A person's app whose session ended keeps its stream for the time set, and what is
    /// pushed meanwhile; another's token, or one past that, opens a new one.
    #[test]
    fn a_stream_waits_for_its_app() {
        let mut t = Site::new();
        let id = t.p.open("ann", 3, None);
        let token = t.p.token(id).unwrap().to_owned();
        t.p.leave(id, 3, t.at(0));
        let ann = |k: &str| k == "ann";
        assert_eq!(t.p.away_of(ann, t.at(59), &KEEP), [id]);
        assert!(t.p.away_of(ann, t.at(60), &KEEP).is_empty());
        assert!(t.p.away_of(|k| k == "bob", t.at(1), &KEEP).is_empty());
        let (push, _, _) = t.push(id, 50, "{}");
        // (Not past the app's time alone: what was pushed late has its whole time.)
        assert!(t.p.tick(t.at(70), &KEEP).is_empty());
        assert_ne!(t.p.open("bob", 4, Some(&token)), id);
        assert_eq!(t.p.open("ann", 5, Some(&token)), id);
        assert_eq!(t.left(id), [1]);
        t.p.leave(id, 5, t.at(80));
        t.p.tick(t.at(140), &KEEP);
        assert_eq!(t.told(), [(push, 3, NotInTime)]);
        assert_ne!(t.p.open("ann", 6, Some(&token)), id);
    }

    /// Past the count or the bytes the oldest goes, told and counted; one alone stays.
    #[test]
    fn the_oldest_goes_past_the_limits() {
        let mut t = Site::new();
        let id = t.p.open("ann", 3, None);
        let first = t.push(id, 0, "{}").0;
        for _ in 1..32 {
            assert!(t.push(id, 0, "{}").2.is_empty());
        }
        assert_eq!(t.push(id, 0, "{}").2, [1]);
        assert_eq!(t.told(), [(first, 3, NotInTime)]);
        assert_eq!(t.push(id, 0, &"x".repeat(5000)).2.len(), 32);
        assert_eq!(t.left(id), [34]);
        assert_eq!(t.push(id, 0, "{}").2, [34]);
        assert_eq!(t.p.take_lost(), 34);
    }

    /// Signed off, switched off, or somebody else's: what was kept is told as not in time,
    /// and the next person has none of it.
    #[test]
    fn what_was_kept_for_one_is_never_anothers() {
        let mut t = Site::new();
        let id = t.p.open("driver:1", 3, None);
        let a = t.push(id, 0, "{}").0;
        t.p.now_of(id, "driver:2");
        assert!(t.left(id).is_empty());
        let b = t.push(id, 0, "{}").0;
        t.p.drop_all();
        let c = t.push(id, 0, "{}").0;
        t.p.end(id, 4);
        assert!(t.p.is_on(id, 3), "another session's word");
        t.p.end(id, 3);
        assert!(!t.p.is_on(id, 3));
        assert_eq!(t.told(), [a, b, c].map(|p| (p, 3, NotInTime)));
        assert_eq!(t.p.state(a).unwrap()[0].key, "driver:1");
        assert_eq!(t.p.state(b).unwrap()[0].key, "driver:2");
    }

    /// A client that doesn't acknowledge: its state is final at once. Ids only go up, an
    /// earlier run's and a clock set back included.
    #[test]
    fn without_acknowledgement_the_state_is_final_at_once() {
        let mut t = Site::new();
        let a = t.p.next_push(1_000);
        t.p.begin(a, t.start);
        t.p.note(a, "ann", 3, NoAck, t.start);
        assert_eq!(t.told(), [(a, 3, NoAck)]);
        assert_eq!(t.state(a), Some(vec![NoAck]));
        assert_eq!((a, t.p.next_push(900)), (1_000, 1_001));
        assert!(!DataAcks::of(None, Some("x".into())).acks);
        assert!(DataAcks::of(None, Some("x".into())).from.is_none());
        assert!(DataAcks::of(Some(1), None).acks && !DataAcks::of(Some(2), None).acks);
    }

    /// Neither the apps away nor the pushes remembered grow without end.
    #[test]
    fn what_is_remembered_is_bounded() {
        let mut t = Site::new();
        let first = t.p.open("ann", 0, None);
        t.p.leave(first, 0, t.at(0));
        for sid in 1..20 {
            let id = t.p.open("ann", sid, None);
            t.p.leave(id, sid, t.at(sid));
        }
        assert_eq!(t.p.streams.len(), AWAY_EACH);
        assert!(!t.p.streams.contains_key(&first));
        for _ in 0..5000 {
            let p = t.p.next_push(0);
            t.p.begin(p, t.start);
            t.p.note(p, "ann", 1, NoAck, t.start);
        }
        assert_eq!(t.p.remembered.len(), REMEMBERED.0);
        assert_eq!(t.p.states, REMEMBERED.0);
    }
}
