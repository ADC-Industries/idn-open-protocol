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
}

/// `a` put last in `q`, which keeps the newest [`HELD`].
fn keep_newest(q: &mut VecDeque<MachineAlert>, a: MachineAlert) {
    if q.len() >= HELD {
        q.pop_front();
    }
    q.push_back(a);
}

impl Alerts {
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
        taker(a);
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
            taker(a);
        }
        for fingerprint in &machines {
            self.hand_over_behind(&taker, fingerprint);
        }
    }

    /// What came of the machine meanwhile given to `taker`, until there is no more.
    fn hand_over_behind(&self, taker: &Taker, fingerprint: &str) {
        while let Some(a) = self.next_behind(fingerprint) {
            taker(a);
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
    std::fs::write(&path, m.text.as_bytes())?;
    let mut all: Vec<_> = std::fs::read_dir(&d)?.flatten().map(|e| e.path()).collect();
    all.sort();
    let extra = all.len().saturating_sub(500);
    for p in all.into_iter().take(extra) {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}
