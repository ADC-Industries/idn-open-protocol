//! What the machines' Nodes send for the Site Manager: alerts (passed on as they come),
//! crash reports and log snapshots (kept).

use super::*;

/// A log snapshot: (device, snapshot, its files with their sizes).
pub type LogSnapshot = (String, String, Vec<(String, u64)>);

/// A name a Node sent that becomes one path component: the shared rule
/// ([`idn_common::fsutil::safe_name`]: no trailing dot, no device name), and only
/// letters, digits, `.`, `_`, `-` (fingerprints and the names Nodes make: anything else
/// is not one of ours), under 160 bytes.
pub(super) fn safe_name(n: &str) -> bool {
    idn_common::fsutil::safe_name(n)
        && n.len() < 160
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Alerts held for an application that doesn't take them yet ([`Authority::set_alerts`]):
/// the newest this many; as many of one machine's while an earlier one is handed over.
const HELD: usize = 1000;

/// Alerts of one machine whose ids are remembered: over the 200 a Node may send again.
const IDS: usize = 400;

/// A machine's alert as its Node passed it on (idn-site-manager.md §SM.7.1), with the typed
/// event it carries (idn-node.md §N.41).
#[derive(Debug, Clone, PartialEq)]
pub struct MachineAlert {
    /// When (Unix seconds; 0: not said).
    pub at: u64,
    /// The machine's fingerprint.
    pub fingerprint: String,
    /// The program that raised it.
    pub app: String,
    /// `error`, `warning`, `info` or `ok`.
    pub level: String,
    /// What happened, for people.
    pub text: String,
    /// The typed event's name (§N.41), "" for a plain alert.
    pub event: String,
    /// The event's fields: a JSON object.
    pub detail: serde_json::Value,
}

impl MachineAlert {
    /// From the Node's `idn_node_alert` `m`, over the connection of the machine
    /// `fingerprint`: control characters as spaces, each part cut at its length, fields
    /// that aren't a JSON object of at most 2048 bytes left out.
    pub(super) fn read(fingerprint: &str, m: &Element) -> MachineAlert {
        let clean = |s: &str, n: usize| -> String {
            s.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(n)
                .collect()
        };
        let attr = |k: &str, n: usize| clean(m.attr(k).unwrap_or(""), n);
        MachineAlert {
            at: m.attr("at").and_then(|a| a.parse().ok()).unwrap_or(0),
            fingerprint: fingerprint.to_owned(),
            app: attr("app", 64),
            level: attr("level", 16),
            text: clean(&m.text, 1000),
            event: attr("event", 64),
            detail: m
                .attr("detail")
                .filter(|d| d.len() <= 2048)
                .and_then(|d| serde_json::from_str(d).ok())
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| serde_json::json!({})),
        }
    }
}

/// Who takes the machines' alerts.
pub(super) type Taker = Arc<dyn Fn(MachineAlert) + Send + Sync>;

/// Where the machines' alerts go ([`Authority::set_alerts`]). The taker is called with
/// nothing locked: one alert that takes long (a store that answers slowly) holds up its own
/// machine's, not every machine's session.
#[derive(Default)]
pub(super) struct Alerts(Mutex<Handing>);

#[derive(Default)]
struct Handing {
    taker: Option<Taker>,
    /// Those that came before there was one, oldest first.
    held: VecDeque<MachineAlert>,
    /// The machines with an alert being handed over now, each with those that came
    /// meanwhile: whoever hands that one over goes on with them, so they stay in order.
    behind: BTreeMap<String, VecDeque<MachineAlert>>,
    /// The ids of each machine's last alerts, oldest first.
    ids: BTreeMap<String, VecDeque<String>>,
    /// Where the ids are kept over a restart ([`IDS_FILE`]), and the lines added to it since
    /// it was last written whole.
    kept: Option<(PathBuf, usize)>,
}

/// The file of the ids taken, a line `FINGERPRINT ID` each, oldest first: a Node whose
/// connection ended with the Site Manager's stop sends its last alerts again to the one that
/// starts, which took them twice.
const IDS_FILE: &str = "alert-ids";

/// Lines added to [`IDS_FILE`] before it is written whole again, with the ids still held.
const IDS_ADDED: usize = 4000;

/// `id` put last among a machine's `ids`, which keep the newest [`IDS`].
fn keep_id(ids: &mut VecDeque<String>, id: &str) {
    if ids.len() >= IDS {
        ids.pop_front();
    }
    ids.push_back(id.to_owned());
}

impl Handing {
    /// The ids held, written whole to their file.
    fn write_ids(&mut self) {
        let Some((path, added)) = &mut self.kept else {
            return;
        };
        let mut all = String::new();
        for (fingerprint, ids) in &self.ids {
            for id in ids {
                all.push_str(&format!("{fingerprint} {id}\n"));
            }
        }
        if let Err(e) = idn_common::fsutil::write(&*path, all.as_bytes()) {
            idn_open_protocol::log::log(&format!(
                "trust: the alerts taken can't be kept ({}): {e}",
                path.display()
            ));
        }
        *added = 0;
    }

    /// The machine's `id` added to the file. (One that can't be a line's word is held
    /// while this runs only.)
    fn keep(&mut self, fingerprint: &str, id: &str) {
        let Some((path, added)) = &mut self.kept else {
            return;
        };
        if !safe_name(fingerprint) || id.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return;
        }
        if *added >= IDS_ADDED {
            return self.write_ids();
        }
        *added += 1;
        let line = format!("{fingerprint} {id}\n");
        let done = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&*path)
            .and_then(|mut f| io::Write::write_all(&mut f, line.as_bytes()));
        if let Err(e) = done {
            idn_open_protocol::log::log(&format!(
                "trust: an alert taken can't be kept ({}): {e}",
                path.display()
            ));
        }
    }
}

/// The id a Node gave its alert `m`, by which one sent again is known.
fn id_of(m: &Element) -> Option<&str> {
    m.attr("id").filter(|i| !i.is_empty() && i.len() <= 64)
}

/// `a` given to the application's `taker`: a panic there loses that alert alone. (The
/// machine stayed "being handed over", and none of its alerts came through again.)
fn hand(taker: &Taker, a: MachineAlert) {
    let fingerprint = a.fingerprint.clone();
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| taker(a))).is_err() {
        idn_open_protocol::log::log(&format!(
            "trust: taking an alert of {fingerprint} panicked: that alert is lost"
        ));
    }
}

/// `a` put last in `q`, which keeps the newest [`HELD`].
fn keep_newest(q: &mut VecDeque<MachineAlert>, a: MachineAlert) {
    if q.len() >= HELD {
        q.pop_front();
    }
    q.push_back(a);
}

impl Alerts {
    /// With the ids taken before, kept in the folder `dir` ([`IDS_FILE`]): an alert sent
    /// again over a restart is known too.
    pub(super) fn kept_in(dir: &std::path::Path) -> Alerts {
        let path = dir.join(IDS_FILE);
        let mut st = Handing::default();
        if let Ok(all) = std::fs::read_to_string(&path) {
            // (A line cut short by a stop is no id anybody sends.)
            for (fingerprint, id) in all.lines().filter_map(|l| l.split_once(' ')) {
                keep_id(st.ids.entry(fingerprint.to_owned()).or_default(), id);
            }
        }
        st.kept = Some((path, 0));
        // (Grown since it was last written whole: begun again with what is held.)
        if !st.ids.is_empty() {
            st.write_ids();
        }
        Alerts(Mutex::new(st))
    }

    /// Whether the alert `m` of the machine `fingerprint` was taken already: a Node sends
    /// the last ones again when its connection was lost, not knowing whether they arrived.
    pub(super) fn known(&self, fingerprint: &str, m: &Element) -> bool {
        id_of(m).is_some_and(|id| {
            self.0
                .lock_ok()
                .ids
                .get(fingerprint)
                .is_some_and(|ids| ids.iter().any(|i| i == id))
        })
    }

    /// The machine `fingerprint`'s alert `m`, told once however often it is sent.
    pub(super) fn take(&self, fingerprint: &str, m: &Element) {
        if let Some(id) = id_of(m) {
            let mut st = self.0.lock_ok();
            let ids = st.ids.entry(fingerprint.to_owned()).or_default();
            if ids.iter().any(|i| i == id) {
                return;
            }
            keep_id(ids, id);
            st.keep(fingerprint, id);
        }
        self.tell(MachineAlert::read(fingerprint, m));
    }

    pub(super) fn tell(&self, a: MachineAlert) {
        let taker = {
            let mut guard = self.0.lock_ok();
            let st = &mut *guard;
            let Some(taker) = st.taker.clone() else {
                return keep_newest(&mut st.held, a);
            };
            if let Some(q) = st.behind.get_mut(&a.fingerprint) {
                return keep_newest(q, a);
            }
            st.behind.insert(a.fingerprint.clone(), VecDeque::new());
            taker
        };
        let fingerprint = a.fingerprint.clone();
        hand(&taker, a);
        self.hand_over_behind(&taker, &fingerprint);
    }

    pub(super) fn set(&self, taker: Taker) {
        let held = {
            let mut st = self.0.lock_ok();
            let held = std::mem::take(&mut st.held);
            // What these machines send from now on waits until theirs are given.
            for a in &held {
                st.behind.entry(a.fingerprint.clone()).or_default();
            }
            st.taker = Some(taker.clone());
            held
        };
        let machines: BTreeSet<String> = held.iter().map(|a| a.fingerprint.clone()).collect();
        for a in held {
            hand(&taker, a);
        }
        for fingerprint in &machines {
            self.hand_over_behind(&taker, fingerprint);
        }
    }

    /// What came of the machine meanwhile given to `taker`, until there is no more.
    fn hand_over_behind(&self, taker: &Taker, fingerprint: &str) {
        while let Some(a) = self.next_behind(fingerprint) {
            hand(taker, a);
        }
    }

    /// The machine's next alert waiting; with none, its next one is handed over by who
    /// brings it.
    fn next_behind(&self, fingerprint: &str) -> Option<MachineAlert> {
        let mut st = self.0.lock_ok();
        let next = st.behind.get_mut(fingerprint)?.pop_front();
        if next.is_none() {
            st.behind.remove(fingerprint);
        }
        next
    }
}

/// Whether a file of a reports folder is one still being written, not a report.
pub(super) fn being_written(name: &str) -> bool {
    name.ends_with(".tmp")
}

/// Whether the crash report `m` of the machine `fingerprint` is kept already.
pub(super) fn report_kept(dir: &std::path::Path, fingerprint: &str, m: &Element) -> bool {
    let name = m.attr("name").unwrap_or("");
    safe_name(fingerprint)
        && safe_name(name)
        && dir.join("reports").join(fingerprint).join(name).is_file()
}

/// Keeps a Node's crash report under `reports/<device>/` once (the newest 500 a device).
pub(super) fn keep_report(dir: &std::path::Path, fingerprint: &str, m: &Element) -> io::Result<()> {
    let name = m.attr("name").unwrap_or("");
    if !safe_name(fingerprint) || !safe_name(name) || !name.starts_with("crash-") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a bad name"));
    }
    let d = dir.join("reports").join(fingerprint);
    std::fs::create_dir_all(&d)?;
    let path = d.join(name);
    if path.exists() {
        return Ok(());
    }
    // (Whole or not at all: a report cut short by a full disk was taken for the kept one
    // when the Node sent it again.)
    idn_common::fsutil::remove_stale_temps(&d, idn_common::fsutil::stale_temp_age());
    idn_common::fsutil::write(&path, m.text.as_bytes())?;
    let mut all: Vec<_> = std::fs::read_dir(&d)?
        .flatten()
        .filter(|e| !being_written(&e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect();
    all.sort();
    let extra = all.len().saturating_sub(500);
    for p in all.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}
