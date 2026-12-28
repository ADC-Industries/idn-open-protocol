//! What a start takes up from before: what the store hadn't written, the recordings whose
//! entry never reached it, the sound files no entry names, the SOS alerts nobody
//! acknowledged; and the site's settings while they can't be read.

use super::*;
use crate::store::Ages;

/// The files in `rec/` that no entry names and that can't be listed, as the status has them
/// (`set_aside`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct SetAside {
    /// Kept in `rec/unlisted/` now.
    pub files: u64,
    pub bytes: u64,
    /// Moved there at this start.
    pub moved: u64,
}

/// The newest recordings held against their files at a start, at most.
const LAST_CHECKED: usize = 500;

impl Hub {
    /// At the start, once the hub and its hooks are made: what waited for the store at the
    /// last stop is written, files without an entry are listed or set aside, and SOS alerts
    /// still open are dispatch's again.
    pub(super) fn take_up(&self) -> std::io::Result<()> {
        // (No file's number given again. With the folder not readable now, the recordings'
        // writer passes over the numbers it finds taken.)
        let found = record::try_files(&self.dir);
        if let Ok(f) = &found {
            let unread = f.unread.iter().map(|(id, _)| *id);
            for id in f.files.iter().map(|(id, _)| *id).chain(unread) {
                self.store.numbers_after(id);
            }
        }
        self.store.take_up_waiting();
        // (A file's entry may be among what waits: none is judged then. Nor is it said that
        // no sound is here with the folder not read: a waiting recording's only copy
        // elsewhere may be kept by that.)
        match self.store.flush().and(found) {
            Ok(found) => self.sort_files(found),
            Err(e) => self.log(&format!("recordings' files not looked through: {e}")),
        }
        self.reopen_sos()
    }

    fn log(&self, msg: &str) {
        crate::log_as(self.log_name.as_deref(), &format!("voice: {msg}"));
    }

    /// The files in `rec/` held against the entries: one whose entry the store doesn't have
    /// (it never reached it: the store gone at the stop, a crash; or an older database was
    /// put back) gets it from its note and is listed, protected as it was; one without
    /// either (made before notes were kept, or put there by hand) is moved to
    /// `rec/unlisted/`, kept there for `keep_days`; one whose sound is in the site's bucket already (a stop came
    /// between the upload and the file's removal) is removed. With the entries not
    /// readable, nothing is touched; nor is a file that can't be read.
    fn sort_files(&self, record::Found { files, unread }: record::Found) {
        let (mut moved, mut listed, mut cut_short) = (0, 0, 0);
        let mut kept = Vec::new();
        if !unread.is_empty() {
            let first = unread.iter().take(5);
            let first: Vec<String> = first.map(|(id, e)| format!("{id}: {e}")).collect();
            self.log(&format!(
                "{} recordings' files can't be looked at: left where they are ({})",
                unread.len(),
                first.join("; ")
            ));
        }
        if files.is_empty() && unread.is_empty() {
            self.store.no_sounds_here();
        } else {
            let entries = match self.store.transmission_ids() {
                Ok(e) => e,
                Err(e) => {
                    self.log(&format!("recordings' files not looked through: {e}"));
                    return;
                }
            };
            for (id, bytes) in files {
                match entries.get(&id) {
                    Some(true) if self.settings_error().is_none() => {
                        record::remove(&self.dir, id);
                    }
                    // (Its note stays beside it: its entry again, should the store lose it.)
                    Some(sent) => {
                        if !sent {
                            kept.push(id);
                        }
                    }
                    None if bytes == 0 => record::remove(&self.dir, id),
                    None => {
                        match record::rebuilt(&self.dir, id) {
                            Ok(Some(t)) => {
                                cut_short += u64::from(t.cut_short);
                                self.store.put_transmission_when_recorded(move || Some(t));
                                listed += 1;
                                continue;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                self.log(&format!(
                                    "recording {id} without an entry can't be read: left where it \
                                     is ({e})"
                                ));
                                continue;
                            }
                        }
                        match record::set_aside(&self.dir, id, now_ms()) {
                            Ok(Some(_)) => moved += 1,
                            Ok(None) => {}
                            Err(e) => self.log(&format!("recording {id} without an entry: {e}")),
                        }
                    }
                }
            }
        }
        cut_short += self.find_cut_short(kept);
        record::remove_lone_notes(&self.dir);
        self.recorder.found_cut_short(cut_short);
        if listed > 0 {
            // (Not written now: they wait as any entry does.)
            let _ = self.store.flush();
            self.log(&format!(
                "{listed} recordings whose entries hadn't reached the store are listed now"
            ));
        }
        let (files, bytes) = record::unlisted(&self.dir);
        *self.set_aside.lock_ok() = SetAside {
            files,
            bytes,
            moved,
        };
        if moved > 0 {
            self.log(&format!(
                "{moved} recordings without an entry moved to rec/{} ({files} there now)",
                record::UNLISTED
            ));
            self.host.audit(
                "voice",
                "voice.recordings.set_aside",
                json!({"moved": moved, "files": files, "bytes": bytes}),
            );
        }
    }

    /// Of the recordings `ids` with a file here, those that ended in the last hour before
    /// the stop held against their files: one that has fewer frames than its entry says (a
    /// power cut took what the system hadn't put on the disk) is marked cut short, with
    /// what there is. How many.
    fn find_cut_short(&self, mut ids: Vec<u64>) -> u64 {
        ids.sort_unstable();
        let mut last = None;
        let mut found = 0;
        for id in ids.into_iter().rev().take(LAST_CHECKED) {
            let Ok(Some(mut t)) = self.store.transmission(id) else {
                continue;
            };
            if t.end_ms < *last.get_or_insert(t.end_ms) - 3_600_000 {
                break;
            }
            let Ok((frames, end)) = record::measured(&self.dir, id) else {
                continue;
            };
            if frames >= t.frames {
                continue;
            }
            self.log(&format!(
                "recording {id}: {frames} of its {} packets are in its file: marked cut short",
                t.frames
            ));
            found += u64::from(!t.cut_short);
            t.cut_short = true;
            t.frames = frames;
            t.end_ms = t.start_ms + i64::from(end);
            let _ = self.store.put_transmission(&t);
        }
        found
    }

    /// `t`, a recording's entry as just changed in the store, kept in its note too.
    pub(crate) fn note_changed(&self, t: &Transmission) {
        record::keep_note(&self.dir, t);
    }

    /// The files without an entry set aside: how many there are.
    pub fn set_aside(&self) -> SetAside {
        *self.set_aside.lock_ok()
    }

    /// Removes the files set aside before `before_ms`, and `keep_days` ago or longer by `ages`
    /// (the retention).
    pub(super) fn prune_set_aside(&self, before_ms: i64, ages: &Ages, keep_days: u32) {
        if self.set_aside().files == 0 {
            return;
        }
        record::remove_unlisted(&self.dir, before_ms, |day| {
            ages.aside_older_than(day, keep_days)
        });
        let (files, bytes) = record::unlisted(&self.dir);
        let mut s = self.set_aside.lock_ok();
        (s.files, s.bytes) = (files, bytes);
    }

    /// Why the site's settings can't be read, while they can't: Voice runs on the
    /// defaults then, and removes nothing by itself.
    pub fn settings_error(&self) -> Option<String> {
        self.settings_error.lock_ok().clone()
    }

    /// The site's settings read again while they couldn't be; read, they are taken up.
    pub fn read_settings_again(&self) {
        let _admin = self.admin.lock_ok();
        if self.settings_error().is_none() {
            return;
        }
        match self.store.settings() {
            Ok(s) => self.settings_found(s),
            Err(e) => *self.settings_error.lock_ok() = Some(e.to_string()),
        }
    }

    /// The settings read after all. (Under `admin`.)
    fn settings_found(&self, mut s: Settings) {
        // (What Voice was started with while they couldn't be read counts now.)
        if let Some(given) = self.settings().start_options
            && s.start_with(given)
            && let Err(e) = self.store.put_settings(&s)
        {
            self.log(&format!("what Voice was started with isn't kept: {e}"));
        }
        self.apply_settings(s);
        *self.settings_error.lock_ok() = None;
        self.log("the site's settings are read now");
    }

    /// Whether a save of the settings may be written now: not over ones that couldn't be
    /// read until now and can (the save was made without them), nor while the store
    /// can't be read. A damaged record is kept beside the new one. (Under `admin`.)
    pub(super) fn may_save_settings(&self) -> std::io::Result<()> {
        if self.settings_error().is_none() {
            return Ok(());
        }
        match self.store.settings() {
            Ok(s) => {
                self.settings_found(s);
                Err(Code::Conflict
                    .io("the site's settings could be read only now: look at them and save again"))
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                self.store.keep_damaged_settings()
            }
            Err(e) => Err(e),
        }
    }

    /// The SOS alerts nobody acknowledged before the stop, those last pressed within the
    /// site's `sos_restore_h`, open again: with every dispatcher who connects, sent again
    /// every `sos_realert_s` as any open one, and told on MQTT now (`sos_realert`,
    /// `restored` true). Alerts' numbers go on after the log's, so an acknowledgement on
    /// its way over the restart never meets another alert.
    fn reopen_sos(&self) -> std::io::Result<()> {
        let now = now_ms();
        let hours = i64::from(self.settings().sos_restore_h);
        let (records, highest) = self.store.open_sos(now - hours * 3_600_000)?;
        let mut told = Vec::new();
        {
            let mut st = self.st.lock_ok();
            st.next_alert = st.next_alert.max(highest + 1);
            if hours == 0 {
                return Ok(());
            }
            for r in records {
                let mut a = sos::Alert::from_record(&r, now);
                if st.alerts.contains_key(&a.id()) {
                    a.renumber(st.next_alert);
                    st.next_alert += 1;
                    self.store.put_sos(&a.record(None));
                }
                told.push(a.json());
                st.alerts.insert(a.id(), a);
            }
        }
        if !told.is_empty() {
            self.log(&format!(
                "{} SOS alerts not acknowledged before the restart are open again",
                told.len()
            ));
        }
        for mut ev in told {
            ev["event"] = json!("sos_realert");
            ev["restored"] = json!(true);
            self.host.publish("events", &ev, false);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Hub, Out, Who, now_ms};
    use crate::model::Settings;
    use crate::store::{SosFrom, SosRecord, Store, Transmission, WAITING_FILE, WriteSettings};
    use crate::{Host, LoginRefused, User, record};
    use idn_common::sync::LockOk as _;
    use idn_common::testing::{TempDir, wait_for};
    use serde_json::Value;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A host that keeps what it is told.
    #[derive(Default)]
    struct Told(Mutex<Vec<(String, Value)>>);

    impl Host for Told {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            Vec::new()
        }
        fn audit(&self, _: &str, action: &str, detail: Value) {
            self.0.lock_ok().push((action.to_owned(), detail));
        }
        fn publish(&self, topic: &str, body: &Value, _: bool) {
            self.0.lock_ok().push((topic.to_owned(), body.clone()));
        }
    }

    fn quick() -> WriteSettings {
        WriteSettings {
            retry_first: Duration::from_millis(10),
            retry_max: Duration::from_millis(50),
            stop_wait: Duration::from_millis(50),
            ..WriteSettings::default()
        }
    }

    fn store(d: &Path) -> Store {
        Store::open_with(d, None, quick()).unwrap()
    }

    fn hub_with(d: &Path, host: Arc<Told>) -> Arc<Hub> {
        Hub::new(store(d), d.to_path_buf(), host, None).unwrap()
    }

    fn hub(d: &Path) -> Arc<Hub> {
        hub_with(d, Arc::default())
    }

    fn entry(id: u64, end_ms: i64) -> Transmission {
        Transmission {
            id,
            channel: Some(1),
            from: "ann".into(),
            start_ms: end_ms - 1000,
            end_ms,
            frames: 1,
            ..Default::default()
        }
    }

    fn file(d: &Path, id: u64) {
        std::fs::create_dir_all(d.join("rec")).unwrap();
        std::fs::write(record::path(d, id), [0, 0, 0, 0, 3, 0, 0xF8, 1, 1]).unwrap();
    }

    /// A sound file without an entry is moved aside at the start, not deleted: counted in
    /// the status, told to the audit, its number not given again, and removed only once
    /// it was set aside for the site's `keep_days`.
    #[test]
    fn a_file_without_an_entry_is_set_aside_not_deleted() {
        let d = TempDir::new("voice-aside");
        {
            let s = store(&d);
            s.put_transmission(&entry(1, now_ms())).unwrap();
            s.flush().unwrap();
        }
        for id in [1, 7] {
            file(&d, id);
        }
        let host = Arc::new(Told::default());
        let h = hub_with(&d, host.clone());
        assert!(record::path(&d, 1).exists(), "listed: where it was");
        assert!(!record::path(&d, 7).exists());
        let s = h.set_aside();
        assert_eq!((s.files, s.bytes, s.moved), (1, 9, 1));
        assert_eq!(h.status()["set_aside"]["files"], 1);
        assert_eq!(h.store.next_transmission().unwrap(), 8);
        wait_for("the audit", Duration::from_secs(10), || {
            host.0
                .lock_ok()
                .iter()
                .any(|(a, v)| a == "voice.recordings.set_aside" && v["moved"] == 1)
        });
        // The next start finds it there still; the retention takes it in its time.
        drop(h);
        let h = hub(&d);
        let s = h.set_aside();
        assert_eq!((s.files, s.moved), (1, 0));
        h.store.set_protected(1, Some(("ann", 1))).unwrap().unwrap();
        let now = now_ms();
        h.prune_at(now, &|| true);
        assert_eq!(h.set_aside().files, 1);
        // A clock put years ahead doesn't make it old.
        h.prune_at(now + 3_650 * 86_400_000, &|| true);
        assert_eq!(h.set_aside().files, 1);
        let days = i64::from(h.settings().keep_days);
        for n in 0..=days * 24 / 20 + 2 {
            h.prune_at(now + n * 20 * 3_600_000, &|| true);
        }
        assert_eq!(h.set_aside().files, 0);
        assert_eq!(record::unlisted(&d), (0, 0));
        assert!(record::path(&d, 1).exists());
    }

    /// Which recordings' sound is on this machine follows the entries: those of before, a
    /// new one, one sent to a bucket, one removed, those the retention takes.
    #[test]
    fn the_sounds_on_this_machine_follow_the_entries() {
        let d = TempDir::new("voice-sounds-here");
        {
            let s = store(&d);
            assert_eq!(s.sounds_here().has(1), None, "not read yet");
            for id in [1, 2, 3] {
                s.put_transmission(&entry(id, now_ms())).unwrap();
            }
            let sent = Transmission {
                object: Some("site/4.opus".into()),
                ..entry(4, now_ms())
            };
            s.put_transmission(&sent).unwrap();
            s.flush().unwrap();
        }
        for id in [1, 2, 3, 9] {
            file(&d, id);
        }
        let h = hub(&d);
        let here = h.store.sounds_here();
        let all = |ids: [u64; 6]| ids.map(|id| here.has(id).unwrap());
        assert_eq!(
            all([1, 2, 3, 4, 9, 10]),
            [true, true, true, false, false, false]
        );
        h.store.put_transmission(&entry(10, now_ms())).unwrap();
        h.store.flush().unwrap();
        let at = crate::store::ClipAt {
            key: "site/1.opus".into(),
            place: None,
        };
        assert!(h.store.set_object(1, &at, 3).unwrap());
        h.store.remove_unprotected(2).unwrap();
        assert_eq!(
            all([1, 2, 3, 4, 9, 10]),
            [false, false, true, false, false, true]
        );
        h.store.prune(i64::MAX).unwrap();
        assert_eq!(all([1, 2, 3, 4, 9, 10]), [false; 6]);
        // It says the same once Voice is gone.
        drop(h);
        assert_eq!(here.has(3), Some(false));
        // No files at all: known, and none.
        let e = TempDir::new("voice-sounds-none");
        assert_eq!(hub(&e).store.sounds_here().has(1), Some(false));
    }

    /// The program ended before a running talk's entry reached the store: the next start
    /// lists it from its note, as whose it was, and only once; its note stays with it.
    #[test]
    fn a_talk_whose_entry_never_reached_the_store_is_listed_at_the_next_start() {
        let d = TempDir::new("voice-note");
        drop(store(&d));
        {
            let w = record::Writer::start(&d).unwrap();
            let talk = Transmission {
                frames: 0,
                handset: Some("Truck 1".into()),
                ..entry(5, now_ms())
            };
            let mut r = w.begin(&[talk]).unwrap();
            r.frame(&Arc::from(&[0xF8u8, 1][..]));
            w.settle();
        }
        let note = d.join("rec").join("5.talk");
        assert!(note.exists());
        for _ in 0..2 {
            // (The one before lets go of the store, its analysis done.)
            wait_for("the store closed", Duration::from_secs(10), || {
                Store::open_with(&d, None, quick()).is_ok()
            });
            let h = hub(&d);
            let t = h.store.transmission(5).unwrap().unwrap();
            assert_eq!((t.channel, t.from.as_str()), (Some(1), "ann"));
            assert_eq!(t.handset.as_deref(), Some("Truck 1"));
            assert_eq!((t.frames, t.cut_short), (1, false));
            assert_eq!(h.set_aside(), super::SetAside::default());
            assert!(record::path(&d, 5).exists() && note.exists());
            assert_eq!(h.store.next_transmission().unwrap(), 6);
        }
    }

    /// An older database is put back in the place of the one that listed a recording: the
    /// next start lists it again from its note, protected by whom and when it was, where
    /// its file is; unprotected again, it comes back so; removed, it doesn't come back.
    #[test]
    fn a_recording_an_older_database_doesnt_have_is_listed_as_it_was() {
        let d = TempDir::new("voice-note-kept");
        drop(store(&d));
        let empty = std::fs::read(d.join("voice.redb")).unwrap();
        let older = || {
            wait_for("the store closed", Duration::from_secs(10), || {
                Store::open_with(&d, None, quick()).is_ok()
            });
            std::fs::write(d.join("voice.redb"), &empty).unwrap();
        };
        {
            let w = record::Writer::start(&d).unwrap();
            let talk = Transmission {
                frames: 0,
                ..entry(5, now_ms())
            };
            let mut r = w.begin(&[talk]).unwrap();
            r.frame(&Arc::from(&[0xF8u8, 1][..]));
            w.settle();
        }
        let protect = |h: &Hub, by| {
            let t = h.store.set_protected(5, by).unwrap().unwrap();
            h.note_changed(&t);
        };
        let h = hub(&d);
        protect(&h, Some(("bea", 77)));
        drop(h);
        older();
        let h = hub(&d);
        let t = h.store.transmission(5).unwrap().unwrap();
        assert_eq!((t.from.as_str(), t.frames, t.cut_short), ("ann", 1, false));
        assert!(t.protected);
        assert_eq!(
            (t.protected_by.as_deref(), t.protected_ms),
            (Some("bea"), Some(77))
        );
        assert_eq!(h.set_aside(), super::SetAside::default());
        assert_eq!(h.store.next_transmission().unwrap(), 6);
        protect(&h, None);
        drop(h);
        older();
        let h = hub(&d);
        let t = h.store.transmission(5).unwrap().unwrap();
        assert!(!t.protected && t.protected_by.is_none());
        record::remove(&d, 5);
        drop(h);
        older();
        let h = hub(&d);
        assert!(h.store.transmission(5).unwrap().is_none());
        assert!(!d.join("rec").join("5.talk").exists());
    }

    /// A power cut took the end of a recording whose entry was written: the next start marks
    /// it cut short with what its file has; one that is whole stays as it is, and so does
    /// one from long before.
    #[test]
    fn a_recording_a_power_cut_shortened_is_marked() {
        let d = TempDir::new("voice-power-cut");
        let now = now_ms();
        {
            let s = store(&d);
            let of = |id, end_ms, frames| Transmission {
                frames,
                ..entry(id, end_ms)
            };
            s.put_transmission(&of(1, now - 7_200_000, 50)).unwrap();
            s.put_transmission(&of(2, now - 5_000, 1)).unwrap();
            s.put_transmission(&of(3, now, 50)).unwrap();
            s.flush().unwrap();
        }
        for id in [1, 2, 3] {
            file(&d, id);
        }
        let h = hub(&d);
        let t = |id| h.store.transmission(id).unwrap().unwrap();
        assert_eq!((t(1).frames, t(1).cut_short), (50, false));
        assert_eq!((t(2).frames, t(2).cut_short), (1, false));
        assert_eq!((t(3).frames, t(3).cut_short), (1, true));
        assert_eq!(h.recordings_cut_short(), 1);
    }

    /// The program was killed during a talk: its recording is listed cut short at the next
    /// start, and counted there.
    #[test]
    fn a_recording_a_kill_cut_short_is_counted() {
        let d = TempDir::new("voice-killed");
        drop(store(&d));
        file(&d, 5);
        // (The note as the talk's start wrote it.)
        let talk = Transmission {
            frames: 0,
            ..entry(5, now_ms())
        };
        std::fs::write(
            d.join("rec").join("5.talk"),
            serde_json::to_vec(&talk).unwrap(),
        )
        .unwrap();
        let h = hub(&d);
        assert!(h.store.transmission(5).unwrap().unwrap().cut_short);
        assert_eq!(h.recordings_cut_short(), 1);
        assert_eq!(h.status()["recordings_cut_short"], 1);
    }

    /// With the store taking no writes, a recording's entry left from the last stop still
    /// waits: its file stays where it is, and is listed once the store works.
    #[test]
    fn a_file_whose_entry_still_waits_stays() {
        let d = TempDir::new("voice-aside-waits");
        {
            let s = store(&d);
            s.refuse_writes(true);
            s.put_transmission(&entry(3, now_ms())).unwrap();
        }
        assert!(d.join(WAITING_FILE).exists());
        file(&d, 3);
        let s = store(&d);
        s.refuse_writes(true);
        let h = Hub::new(s, d.to_path_buf(), Arc::<Told>::default(), None).unwrap();
        assert!(record::path(&d, 3).exists());
        assert_eq!(h.set_aside().moved, 0);
        h.store.refuse_writes(false);
        wait_for("its entry", Duration::from_secs(10), || {
            matches!(h.store.transmission(3), Ok(Some(_)))
        });
        assert!(record::path(&d, 3).exists());
    }

    /// The settings can't be read: Voice runs, removes nothing whatever its defaults
    /// say, and keeps to the site's own once they are read.
    #[test]
    fn nothing_is_removed_until_the_settings_are_read() {
        let d = TempDir::new("voice-unread");
        let old = now_ms() - 100 * 86_400_000;
        let good = Settings {
            keep_days: 365,
            ..Settings::default()
        };
        {
            let s = store(&d);
            s.put_transmission(&entry(1, old)).unwrap();
            s.add_listened(1, "Sam", now_ms() - 400 * 86_400_000, None)
                .unwrap();
            s.flush().unwrap();
            s.damage_settings(b"{\"keep_days\": 36");
        }
        file(&d, 1);
        let h = hub(&d);
        assert!(h.settings_error().is_some());
        assert!(h.status()["settings_error"].is_string());
        assert_eq!(h.settings(), Settings::default());
        h.prune(&|| true);
        assert!(h.store.transmission(1).unwrap().is_some());
        assert!(record::path(&d, 1).exists());
        let all = crate::store::ListenedPick {
            limit: 10,
            ..Default::default()
        };
        assert_eq!(h.store.listened(&all).unwrap().len(), 1);
        // Still damaged: read again without a change.
        h.read_settings_again();
        assert!(h.settings_error().is_some());
        // Readable again: a save made from the defaults doesn't take their place, the
        // site's own are taken up, and the retention goes on by them.
        h.store.put_settings(&good).unwrap();
        assert!(h.put_settings(Settings::default()).is_err());
        assert_eq!(h.settings_error(), None);
        assert_eq!(h.settings().keep_days, 365);
        assert_eq!(h.store.settings().unwrap().keep_days, 365);
        h.store.aged(365);
        h.prune(&|| true);
        assert!(h.store.transmission(1).unwrap().is_some());
        assert!(h.store.listened(&all).unwrap().is_empty());
    }

    /// Settings saved over a damaged record are the site's from then on; the damaged one
    /// is kept beside them.
    #[test]
    fn a_save_takes_the_place_of_damaged_settings() {
        let d = TempDir::new("voice-damaged");
        store(&d).damage_settings(b"not json");
        let h = hub(&d);
        assert!(h.settings_error().is_some());
        let s = Settings {
            keep_days: 90,
            ..Settings::default()
        };
        h.put_settings(s.clone()).unwrap();
        assert_eq!(h.settings_error(), None);
        assert_eq!(h.store.settings().unwrap(), s);
        assert_eq!(h.store.damaged_settings().unwrap(), b"not json");
    }

    fn alert(key: u64, alert: u64, handset: &str, time_ms: i64) -> SosRecord {
        SosRecord {
            key,
            alert,
            raised: SosFrom::Handset {
                handset_id: handset.into(),
                handset: format!("Truck {handset}"),
                driver: None,
            },
            from: "Dan".into(),
            from_id: Some(format!("handset:{handset}")),
            first_ms: time_ms - 5000,
            time_ms,
            count: 2,
            position: None,
            text: "help".into(),
            ack_ms: None,
            by: None,
        }
    }

    /// SOS alerts nobody acknowledged are open again after a restart (those of the last
    /// 24 hours), sent to a dispatcher who connects and told on MQTT; one acknowledged or
    /// older isn't. Acknowledged now, it stays so over the next restart.
    #[test]
    fn open_sos_alerts_come_back_after_a_restart() {
        const HOUR: i64 = 3_600_000;
        let d = TempDir::new("voice-sos-back");
        let now = now_ms();
        {
            let s = store(&d);
            s.put_sos(&alert(1, 1, "h1", now - 23 * HOUR));
            s.put_sos(&alert(2, 2, "h2", now - 25 * HOUR));
            s.put_sos(&SosRecord {
                ack_ms: Some(now),
                by: Some("ann".into()),
                ..alert(3, 3, "h3", now - HOUR)
            });
            // (Of another start, with the first one's number.)
            s.put_sos(&alert(4, 1, "h4", now - HOUR));
        }
        let host = Arc::new(Told::default());
        let h = hub_with(&d, host.clone());
        let open: Vec<(u64, String)> = h
            .sos_list()
            .iter()
            .map(|a| {
                let id = a["handset"]["id"].as_str().unwrap().to_owned();
                (a["id"].as_u64().unwrap(), id)
            })
            .collect();
        assert_eq!(open, [(1, "h1".to_owned()), (4, "h4".to_owned())]);
        let a = &h.sos_list()[0];
        assert_eq!(a["text"], "help");
        assert_eq!(a["count"], 2);
        wait_for("both told", Duration::from_secs(10), || {
            let told = host.0.lock_ok();
            told.iter()
                .filter(|(t, v)| {
                    t == "events" && v["event"] == "sos_realert" && v["restored"] == true
                })
                .count()
                == 2
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let who = Who {
            name: "ann".into(),
            user: true,
            admin: true,
            ..Who::default()
        };
        h.connect(who, tx).unwrap();
        let mut got = 0;
        while let Ok(o) = rx.try_recv() {
            if matches!(&o, Out::Json(v) if v["t"] == "sos") {
                got += 1;
            }
        }
        assert_eq!(got, 2);
        h.sos_ack(1, "ann", None).unwrap();
        drop(h);
        let h = hub(&d);
        let left = h.sos_list();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["id"], 4);
    }

    /// `sos_restore_h` 0: none come back.
    #[test]
    fn no_sos_alert_comes_back_when_set_so() {
        let d = TempDir::new("voice-sos-none");
        {
            let s = store(&d);
            s.put_settings(&Settings {
                sos_restore_h: 0,
                ..Settings::default()
            })
            .unwrap();
            s.put_sos(&alert(1, 1, "h1", now_ms()));
        }
        assert!(hub(&d).sos_list().is_empty());
    }
}
