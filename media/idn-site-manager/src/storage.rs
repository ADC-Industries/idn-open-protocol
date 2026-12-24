//! The site's named storage locations ([`idn_storage`]): the one list, kept here with the
//! sign-ins sealed, and its part sent to each machine over the link
//! ([`idn_storage::LINK_STORAGE`]).
//!
//! A machine is sent the locations it uses, with their sign-ins, and no others: its own, and
//! of the site's the one the cloud backup's plan names when the plan goes to that machine
//! ([`State::cloud_plan_goes`]) and those its features name, which it says itself in every
//! answer (`wants`). They go when they change, when transfers are to be paused or slowed or to
//! go on, and every [`ASK_EVERY`]; where the site has locations of its own, a machine is also
//! asked what it wants every [`ASK_WANTS`], with nothing sent. Each answer says how the
//! locations do there and who uses them too. Nothing is sent before a site has had a location
//! or an order for transfers. The asking has a thread of its own and asks several machines at
//! once.
//!
//! What each machine last said it uses is kept ([`MACHINES_FILE`]), so a Site Manager started
//! again goes on where it was: a machine keeps what it uses, and a location one uses isn't
//! removed while that machine is away. One that never said it uses nothing, as far as is
//! known: it is sent none of the site's but the backup's, not even their ids.
//!
//! `wants` is the machine's own word: a machine of the site can obtain the sign-in of any
//! location of the site's by naming it. A location only some may use belongs to one machine
//! ([`Scope::Machine`]).
//!
//! The Site Manager's own machine is one of them too ([`SITE_MANAGER`]): it uses
//! [`Storage`] in its own folder.

use super::*;
use idn_storage::health::worst;
use idn_storage::{
    Health, LINK_STORAGE, Listed, LiveMode, LiveRule, Location, Order, SITE_MANAGER, Scope,
    State as Works, Storage, locations,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// A machine is asked how its locations do, and told them again, this often (s).
const ASK_EVERY: u64 = 300;
/// …and asked only, with no location sent, this often: a feature there may name another one
/// now (s).
const ASK_WANTS: u64 = 30;
/// One that couldn't be asked, or refused, is asked again after this (s).
const ASK_AGAIN: u64 = 30;
/// How long a machine is waited for, and one that tests a location.
const MACHINE_WAIT: Duration = Duration::from_secs(10);
const TEST_WAIT: Duration = Duration::from_secs(100);
/// A Google sign-in not finished in this long is let go of (rclone's sign-in stopped).
const SIGN_IN_LIFE: Duration = Duration::from_secs(15 * 60);
/// The orders to pause or slow transfers, in the state folder: they hold over a restart, and
/// where the work folder didn't come along.
pub(crate) const ORDERS_FILE: &str = "storage-orders.json";
/// What each machine last said it uses, in the state folder.
pub(crate) const MACHINES_FILE: &str = "storage-machines.json";
/// The most locations a machine's answer is believed to name, and the longest name kept of a
/// feature there.
const MOST_NAMED: usize = 256;
const FEATURE_MOST: usize = 200;

/// The storage locations of a Site Manager.
pub(super) struct SiteStorage {
    /// This machine's (the list is the site's).
    pub(super) here: Arc<Storage>,
    dir: PathBuf,
    running: Mutex<Running>,
    /// Held while a file of these is written: the newest is written last.
    saving: Mutex<()>,
}

#[derive(Default)]
struct Running {
    stopped: bool,
    /// The machines are being asked ([`Asking`]).
    asking: bool,
    /// What each machine was sent and said, by its fingerprint.
    machines: BTreeMap<String, Machine>,
    orders: Orders,
    /// A Google sign-in under way, and since when.
    sign_in: Option<(std::time::Instant, idn_rclone::drive::SignIn)>,
}

#[derive(Default)]
struct Machine {
    /// The hash of what it was last sent ("" to be sent again), and when that was.
    sent: String,
    sent_at: u64,
    /// When it was last asked, with something sent or not.
    at: u64,
    /// The locations its features name, as it last said; `None`: it hasn't yet.
    wants: Option<BTreeSet<String>>,
    /// The features there that use a location it has, by the location's id, said with `wants`.
    uses: BTreeMap<String, Vec<String>>,
    /// It didn't take it, and why ("" it did).
    error: String,
    /// How each location does there, by its id.
    healths: BTreeMap<String, Health>,
    /// Whether its transfers are paused or slowed, as it said (`null`: neither).
    live: Value,
    /// The site's locations it didn't take, as it has one of its own by that id.
    clashes: Vec<String>,
}

impl Machine {
    /// It says it uses the locations `wants` (a list of ids; anything else: it doesn't say)
    /// for the features `uses`. Whether that is new.
    fn said(&mut self, wants: &Value, uses: BTreeMap<String, Vec<String>>) -> bool {
        let Some(w) = wants.as_array() else {
            return false;
        };
        let ids = w.iter().filter_map(Value::as_str).take(MOST_NAMED);
        let wants = Some(ids.map(str::to_owned).collect::<BTreeSet<_>>());
        let cut = |u: String| u.chars().take(FEATURE_MOST).collect::<String>();
        let uses = uses
            .into_iter()
            .filter(|(_, u)| !u.is_empty())
            .take(MOST_NAMED)
            .map(|(id, u)| (id, u.into_iter().take(MOST_NAMED).map(cut).collect()))
            .collect();
        let new = self.wants != wants || self.uses != uses;
        self.wants = wants;
        self.uses = uses;
        new
    }
}

/// A machine to ask: its fingerprint, the item, and the hash the item is known by.
type Work = (String, Value, String);

impl Machine {
    /// What it is to be sent at `now`, `item` (known by `hash`) being what it is to have:
    /// that when it is due, `{}` when it is only to be asked (`wants`: where that matters),
    /// or nothing yet.
    fn due(&self, item: Value, hash: &str, wants: bool, now: u64) -> Option<Value> {
        let since = |at: u64| now.saturating_sub(at);
        if !self.error.is_empty() {
            return (since(self.at) >= ASK_AGAIN).then_some(item);
        }
        if self.sent != hash || since(self.sent_at) >= ASK_EVERY {
            return Some(item);
        }
        (wants && since(self.at) >= ASK_WANTS).then(|| json!({}))
    }
}

/// The machines kept in `file`, with what each last said it uses.
fn load_machines(file: &Path) -> BTreeMap<String, Machine> {
    let v = idn_common::fsutil::load_json::<Value>(file).unwrap_or_else(|e| {
        idn_open_protocol::log::log(&format!("storage: {e}: what the machines use isn't known"));
        None
    });
    let v = v.unwrap_or_default();
    let all = v["machines"].as_object().into_iter().flatten();
    all.filter_map(|(fp, m)| {
        let mut machine = Machine::default();
        machine.said(&m["wants"], uses_of(&m["uses"]));
        machine.wants.is_some().then(|| (fp.clone(), machine))
    })
    .collect()
}

/// `{ID: [feature]}` read back.
fn uses_of(v: &Value) -> BTreeMap<String, Vec<String>> {
    let all = v.as_object().into_iter().flatten();
    all.map(|(id, u)| {
        let u = u.as_array().into_iter().flatten();
        let names = u.filter_map(Value::as_str).map(str::to_owned);
        (id.clone(), names.collect())
    })
    .collect()
}

/// `machines` as [`load_machines`] reads them: those that ever said what they use.
fn machines_json(machines: &BTreeMap<String, Machine>) -> Value {
    let all: serde_json::Map<String, Value> = machines
        .iter()
        .filter_map(|(fp, m)| {
            let wants = m.wants.as_ref()?;
            Some((fp.clone(), json!({"wants": wants, "uses": m.uses})))
        })
        .collect();
    json!({ "machines": all })
}

/// Whether the machine `machine` may use a location of the scope `scope`.
fn is_for(scope: &Scope, machine: &str) -> bool {
    match scope {
        Scope::Site => true,
        Scope::Machine(m) => m == machine,
    }
}

/// Who uses the location `id` of the scope `scope` on the machines `names`, as they last
/// said: each machine's fingerprint, and `MACHINE: FEATURE`.
fn used_on(
    machines: &BTreeMap<String, Machine>,
    names: &BTreeMap<String, String>,
    id: &str,
    scope: &Scope,
) -> Vec<(String, String)> {
    let mut all = Vec::new();
    for (fp, m) in machines.iter().filter(|(fp, _)| is_for(scope, fp)) {
        let Some(name) = names.get(fp) else { continue };
        match m.uses.get(id).filter(|u| !u.is_empty()) {
            Some(u) => all.extend(u.iter().map(|u| (fp.clone(), format!("{name}: {u}")))),
            // (Named there, and not had there yet.)
            None if m.wants.as_ref().is_some_and(|w| w.contains(id)) => {
                all.push((fp.clone(), format!("{name}: a feature there")));
            }
            None => {}
        }
    }
    all
}

/// What a storage place's own error is as a refusal, `before` said first: its code with
/// what went wrong at the place itself ([`idn_storage::code_of`]).
pub(crate) fn place_error(e: &io::Error, before: &str) -> SiteError {
    idn_storage::code_of(e).why(format!("{before}{e}"))
}

/// The settings of the location `l`'s place, sign-in too, once `v` (a change's fields) is made
/// to it. Of one whose sign-in can't be opened here, only what is shown of it and what `v`
/// gives is there.
pub(crate) fn remote_after(l: &Listed, v: &Value) -> Result<Value, SiteError> {
    if let Ok(old) = &l.location {
        return Ok(old.changed(v)?.remote.to_json());
    }
    let new = &v["remote"];
    if !new["kind"].is_null() && new["kind"] != l.kind.as_str() {
        return Ok(new.clone());
    }
    let mut r = l.public["remote"].clone();
    if let Some(r) = r.as_object_mut() {
        // (Cut short, or only said to be there: no settings.)
        for k in ["access_key", "service_account", "signed_in", "client_email"] {
            r.remove(k);
        }
    }
    let given = new.as_object().into_iter().flatten();
    for (k, x) in given.filter(|(_, x)| !x.is_null()) {
        r[k.as_str()] = x.clone();
    }
    Ok(r)
}

/// Whether the change `v` of the location `l` makes it another place, with other files in it:
/// not a new sign-in, nor another way to the same place.
pub(crate) fn moves(l: &Listed, v: &Value) -> Result<bool, SiteError> {
    if v["remote"].is_null() {
        return Ok(false);
    }
    let new = remote_after(l, v)?;
    let old = match &l.location {
        Ok(old) => old.remote.to_json(),
        Err(_) => l.public["remote"].clone(),
    };
    if l.location.is_err() && old["kind"] == "rclone" && new["kind"] == "rclone" {
        // (All that is known of the old one is where its text begins.)
        let begins = |r: &Value| text(r, "fs").split(',').next().map(str::to_owned);
        return Ok(begins(&old) != begins(&new));
    }
    Ok(place_of(&old) != place_of(&new))
}

/// Where a place's files are, of its settings `r`: what is left out is how it is signed in to
/// and reached.
fn place_of(r: &Value) -> Value {
    let path = |k: &str| text(r, k).trim_matches('/').to_owned();
    let name = |k: &str| text(r, k).to_lowercase();
    match text(r, "kind") {
        "folder" => json!(["folder", text(r, "path").trim_end_matches(['/', '\\'])]),
        "smb" => {
            let port = r["port"].as_u64().filter(|p| *p != 0).unwrap_or(445);
            json!(["smb", name("host"), port, name("share"), path("path")])
        }
        "s3" => {
            let endpoint = name("endpoint");
            let host = endpoint.split_once("://").map_or(&*endpoint, |(_, h)| h);
            // (Without an address, the provider's own.)
            let store = match host.trim_end_matches('/') {
                "" => match &*name("provider") {
                    "" | "aws" => "aws".to_owned(),
                    p => p.to_owned(),
                },
                h => h.to_owned(),
            };
            json!(["s3", store, text(r, "bucket"), path("path")])
        }
        "drive" => {
            let folder = Some(path("folder")).filter(|f| !f.is_empty());
            let folder = folder.unwrap_or_else(|| "IDN".to_owned());
            json!(["drive", folder, text(r, "shared_drive")])
        }
        "rclone" => rclone_place(text(r, "fs")),
        other => json!([other]),
    }
}

/// [`place_of`] an rclone remote, as rclone writes it (`:sftp,host=nas,user=a,pass=…:path`):
/// its options without those of the sign-in, and its path.
fn rclone_place(fs: &str) -> Value {
    const SIGN_IN: &[&str] = &["user", "username", "domain", "client_id", "key_file"];
    let (lead, rest) = match fs.strip_prefix(':') {
        Some(rest) => (":", rest),
        None => ("", fs),
    };
    let (mut options, mut path) = (Vec::new(), None);
    let (mut from, mut quote) = (0, None);
    for (i, c) in rest.char_indices() {
        match (quote, c) {
            (Some(q), _) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, ',') => {
                options.push(&rest[from..i]);
                from = i + 1;
            }
            (None, ':') => {
                options.push(&rest[from..i]);
                path = Some(&rest[i + 1..]);
                break;
            }
            _ => {}
        }
    }
    if path.is_none() {
        options.push(&rest[from..]);
    }
    let first = format!("{lead}{}", options.remove(0));
    options.retain(|o| {
        let of_sign_in = o.split_once('=').is_some_and(|(k, _)| SIGN_IN.contains(&k));
        !of_sign_in && idn_rclone::rc::secrets_in(o).is_empty()
    });
    options.sort_unstable();
    json!([
        "rclone",
        first,
        options,
        path.map(|p| p.trim_end_matches('/'))
    ])
}

/// The scope of the location `l` once `v` (a change's fields) is made to it.
fn scope_after(l: &Listed, v: &Value) -> Scope {
    let now = match &l.scope {
        Scope::Site => ("site", ""),
        Scope::Machine(m) => ("machine", m.as_str()),
    };
    let scope = v["scope"].as_str().map_or(now.0, str::trim);
    let machine = v["machine"].as_str().map_or(now.1, str::trim);
    match scope {
        "machine" => Scope::Machine(machine.to_owned()),
        _ => Scope::Site,
    }
}

/// Whether the call `v` says `k`: true.
fn says(v: &Value, k: &str) -> bool {
    v[k].as_bool().unwrap_or(false)
}

/// The orders to pause or slow transfers: the whole site's, and one machine's, which wins
/// there.
#[derive(Default)]
struct Orders {
    site: Option<Order>,
    machines: BTreeMap<String, Order>,
}

impl Orders {
    fn load(file: &Path) -> Orders {
        let v = idn_common::fsutil::load_json::<Value>(file)
            .unwrap_or_default()
            .unwrap_or_default();
        let machines = v["machines"].as_object().into_iter().flatten();
        Orders {
            site: Order::from_json(&v["site"]).ok(),
            machines: machines
                .filter_map(|(m, o)| Some((m.clone(), Order::from_json(o).ok()?)))
                .collect(),
        }
    }

    fn to_json(&self) -> Value {
        let machines: serde_json::Map<String, Value> = self
            .machines
            .iter()
            .filter(|(_, o)| o.holds())
            .map(|(m, o)| (m.clone(), o.to_json()))
            .collect();
        json!({"site": self.site.as_ref().filter(|o| o.holds()).map(Order::to_json),
            "machines": machines})
    }

    /// `rule` for the machine `machine`, or the whole site (then no machine's own holds any
    /// more); `None`: transfers go on there.
    fn give(&mut self, machine: Option<&str>, rule: Option<&LiveRule>) {
        let order = rule.map(Order::new);
        let Some(m) = machine else {
            self.machines.clear();
            self.site = order;
            return;
        };
        // (Going on is an order too while the rest of the site is paused.)
        let site = self.site.as_ref().filter(|o| o.holds());
        match order.or_else(|| site.map(|o| Order::go_on(o.lifts_at))) {
            Some(o) => self.machines.insert(m.to_owned(), o),
            None => self.machines.remove(m),
        };
    }

    /// What holds for the machine `machine` (`None`: nothing, transfers go on).
    fn of(&self, machine: &str) -> Option<&Order> {
        let own = self.machines.get(machine).filter(|o| o.holds());
        own.or(self.site.as_ref().filter(|o| o.holds()))
            .filter(|o| o.mode.is_some())
    }

    fn any(&self) -> bool {
        self.site.as_ref().is_some_and(Order::holds) || self.machines.values().any(Order::holds)
    }
}

/// The machines being asked, until dropped.
struct Asking(Arc<State>);

impl Drop for Asking {
    fn drop(&mut self) {
        self.0.storage.running.lock_ok().asking = false;
    }
}

impl SiteStorage {
    /// Of the Site Manager whose folder is `dir`.
    pub(super) fn new(dir: &Path) -> SiteStorage {
        let orders = Orders::load(&dir.join(ORDERS_FILE));
        let machines = load_machines(&dir.join(MACHINES_FILE));
        SiteStorage {
            here: Storage::at(dir),
            dir: dir.to_owned(),
            running: Mutex::new(Running {
                orders,
                machines,
                ..Default::default()
            }),
            saving: Mutex::default(),
        }
    }

    /// The outages found here are told as the Site Manager's events, and a change of the
    /// list sent to its store, for `state` from now on.
    pub(super) fn begin(&self, state: &Arc<State>) {
        let events = Arc::downgrade(state);
        self.here.set_sink(move |e| {
            if let Some(s) = events.upgrade() {
                s.watch
                    .events
                    .emit(e.name, e.level, &e.text, e.fields.clone());
            }
        });
        let dir = self.dir.clone();
        self.here
            .locations()
            .on_change(move || crate::files::changed(&dir));
        // (An order that held before the restart holds from the first transfer on.)
        state.storage_live_here();
    }

    /// No machine is asked any more, and a Google sign-in under way let go of.
    pub(super) fn tell_stop(&self) {
        // (What an answer just said may not be written down yet.)
        let some = !self.running.lock_ok().machines.is_empty();
        if some && let Err(e) = self.save_machines() {
            idn_open_protocol::log::log(&format!("storage: {MACHINES_FILE}: {e}"));
        }
        let sign_in = {
            let mut r = self.running.lock_ok();
            r.stopped = true;
            r.sign_in.take()
        };
        // (Its end is waited for with nothing locked.)
        drop(sign_in);
    }

    /// [`SiteStorage::tell_stop`], and what it runs here ended.
    pub(super) fn stop(&self) {
        self.tell_stop();
        self.here.stop();
    }

    /// What `machine` is sent: the locations it uses with their sign-ins (`plan`: the one the
    /// cloud backup's plan names, when the plan goes there), and whether its transfers are
    /// paused or slowed; and the hash it is known by (without the time an order has left,
    /// which is another each time).
    fn item(&self, machine: &str, plan: Option<&str>) -> (Value, String) {
        let (live, wants) = {
            let r = self.running.lock_ok();
            let wants = r.machines.get(machine).and_then(|m| m.wants.clone());
            (r.orders.of(machine).cloned(), wants)
        };
        let (mut given, mut keep) = (Vec::new(), Vec::new());
        for l in self.here.locations().list() {
            let its = match (&l.scope, &wants) {
                (Scope::Machine(m), _) => m == machine,
                (Scope::Site, _) if plan == Some(l.id.as_str()) => true,
                (Scope::Site, Some(w)) => w.contains(&l.id),
                // (It never said it uses any.)
                (Scope::Site, None) => false,
            };
            match &l.location {
                Ok(x) if its => given.push(x.to_json()),
                // (Its sign-in can't be opened here now: the machine goes on with the one
                // it has.)
                Err(_) if its => keep.push(l.id.clone()),
                _ => {}
            }
        }
        let mut item = json!({"locations": given, "keep": keep,
            "live": live.as_ref().map(|o| o.id.clone())});
        let hash = idn_open_protocol::hash::sha256_hex(item.to_string().as_bytes());
        item["live"] = json!(live.map(|o| o.to_item()));
        (item, hash)
    }

    /// Whether there is, or was, anything to tell the machines.
    fn in_use(&self) -> bool {
        let r = self.running.lock_ok();
        r.orders.any() || !r.machines.is_empty() || self.dir.join(locations::FILE).exists()
    }

    /// A machine's `answer` kept (an error: it gave none, or refused) to the item known by
    /// `hash`; `whole`: sent, not only asked with nothing in it. Whether it uses other
    /// locations than it last said ([`SiteStorage::save_machines`]).
    fn answered(
        &self,
        machine: &str,
        hash: String,
        whole: bool,
        answer: &Result<Value, SiteError>,
    ) -> bool {
        let mut r = self.running.lock_ok();
        let m = r.machines.entry(machine.to_owned()).or_default();
        m.at = idn_common::epoch::secs();
        match answer {
            Ok(v) => {
                if whole {
                    m.sent = hash;
                    m.sent_at = m.at;
                }
                m.error.clear();
                let clashes: Vec<String> = v["clashes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c.as_str().map(str::to_owned))
                    .collect();
                if clashes.is_empty() {
                    // (One it let go of: the site's is sent again.)
                    if !m.clashes.is_empty() {
                        m.sent.clear();
                    }
                } else {
                    m.error = format!(
                        "it has locations of its own by the same id: {}",
                        clashes.join(", ")
                    );
                }
                m.clashes = clashes;
                m.healths = v["locations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| {
                        Some((
                            l["id"].as_str()?.to_owned(),
                            Health::from_json(&l["health"]),
                        ))
                    })
                    .collect();
                m.live = v["live"].clone();
                let uses = m.healths.iter();
                let uses = uses.map(|(id, h)| (id.clone(), h.used_by.clone()));
                let uses = uses.collect();
                m.said(&v["wants"], uses)
            }
            // (What it said before stays: it is still the last that is known.)
            Err(e) => {
                m.sent.clear();
                m.error = e.text.clone();
                false
            }
        }
    }

    /// The location `id` has another sign-in or address now: a failure a machine told of was
    /// the old one's. (The machine forgets it too when it is sent the location; until then,
    /// or while it is away, it isn't shown as if it were the new one's.)
    fn forget_failures(&self, id: &str) {
        let mut r = self.running.lock_ok();
        for h in r
            .machines
            .values_mut()
            .filter_map(|m| m.healths.get_mut(id))
        {
            h.forget_failure();
        }
    }

    /// Whether the machine `machine` isn't known to use any location.
    fn uses_none(&self, machine: &str) -> bool {
        let r = self.running.lock_ok();
        let wants = r.machines.get(machine).and_then(|m| m.wants.as_ref());
        wants.is_none_or(BTreeSet::is_empty)
    }

    fn save_orders(&self) -> io::Result<()> {
        self.save(ORDERS_FILE, |r| r.orders.to_json())
    }

    fn save_machines(&self) -> io::Result<()> {
        self.save(MACHINES_FILE, |r| machines_json(&r.machines))
    }

    /// What `of` gives now, in the file `name` of the state folder.
    fn save(&self, name: &str, of: impl FnOnce(&Running) -> Value) -> io::Result<()> {
        let _one = self.saving.lock_ok();
        let now = {
            let r = self.running.lock_ok();
            // (A machine's late answer: the folder may be another's by now.)
            if r.stopped {
                return Ok(());
            }
            of(&r)
        };
        idn_common::fsutil::write(self.dir.join(name), now.to_string())?;
        crate::files::changed(&self.dir);
        Ok(())
    }
}

/// One sign for a location from how it does on each machine: a machine that hasn't used it
/// says nothing where another has.
fn of_all(states: &[Works]) -> Works {
    let used: Vec<Works> = states
        .iter()
        .copied()
        .filter(|s| *s != Works::NeverUsed)
        .collect();
    match used.is_empty() {
        true => Works::NeverUsed,
        false => worst(used),
    }
}

/// The fields of a location signed in to with Google's `token`, as
/// [`State::storage_drive_finish`]'s call `v` gives them.
fn signed_in(v: &Value, token: &str) -> Value {
    // (The client the token was made for, none too: another's doesn't go with it.)
    let mut remote = json!({"kind": "drive", "token": token, "service_account": "",
        "client_id": text(v, "client_id"), "client_secret": text(v, "client_secret")});
    for k in ["folder", "shared_drive"] {
        if !v[k].is_null() {
            remote[k] = json!(text(v, k));
        }
    }
    let mut given = json!({ "remote": remote });
    for k in ["id", "name", "limit", "moved"] {
        if !v[k].is_null() {
            given[k] = v[k].clone();
        }
    }
    if text(v, "id").is_empty()
        && let Some(g) = given.as_object_mut()
    {
        g.remove("id"); // (A new one gets its own.)
    }
    given
}

/// The text field `k` of `v`; "" when it isn't there.
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}

/// No storage location has that id.
fn no_location(id: &str) -> SiteError {
    Code::NotFound.why(format!("no storage location {id:?}"))
}

impl State {
    /// The site's machines (not revoked): their fingerprints and names.
    fn storage_machines(&self) -> BTreeMap<String, String> {
        self.authority
            .devices()
            .into_iter()
            .filter(|d| !d.revoked)
            .map(|d| (d.fingerprint, d.name))
            .collect()
    }

    /// What machine `fp` is sent now ([`SiteStorage::item`]); `goes`:
    /// [`State::cloud_plan_goes`].
    fn storage_item(&self, fp: &str, goes: &(String, BTreeSet<String>)) -> (Value, String) {
        let plan = goes.1.contains(fp).then_some(goes.0.as_str());
        self.storage.item(fp, plan)
    }

    /// Every few seconds: an order for transfers followed here, and the machines due (their
    /// locations changed, an order, their status, what they want) asked on a thread of its own.
    pub(crate) fn storage_poll(self: &Arc<Self>) {
        self.storage_live_here();
        // (A Google sign-in not finished in its time: rclone's, waiting on its local port,
        // stopped.)
        let expired = {
            let mut r = self.storage.running.lock_ok();
            r.sign_in.take_if(|(at, _)| at.elapsed() >= SIGN_IN_LIFE)
        };
        drop(expired);
        if !self.storage.in_use() {
            return;
        }
        let Some(link) = self.link_side.lock_ok().clone() else {
            return;
        };
        let known = self.storage_machines();
        let left = {
            let mut r = self.storage.running.lock_ok();
            let before = r.machines.len();
            r.machines.retain(|fp, _| known.contains_key(fp));
            r.machines.len() != before
        };
        if left {
            self.storage_machines_kept();
        }
        let online: Vec<&String> = known.keys().filter(|fp| link.online(fp)).collect();
        let goes = self.cloud_plan_goes();
        let list = self.storage.here.locations().list();
        let of_site = list.iter().any(|l| l.scope == Scope::Site);
        let items: Vec<Work> = online
            .into_iter()
            .map(|fp| {
                let (item, hash) = self.storage_item(fp, &goes);
                (fp.clone(), item, hash)
            })
            .collect();
        let now = idn_common::epoch::secs();
        let work: Vec<_> = {
            let mut r = self.storage.running.lock_ok();
            if r.asking || r.stopped {
                return;
            }
            let work: Vec<Work> = items
                .into_iter()
                .filter_map(|(fp, item, hash)| {
                    let item = match r.machines.get(&fp) {
                        Some(m) => m.due(item, &hash, of_site, now)?,
                        None => item,
                    };
                    Some((fp, item, hash))
                })
                .collect();
            if work.is_empty() {
                return;
            }
            r.asking = true;
            work
        };
        let me = Asking(self.clone());
        let _ = std::thread::Builder::new()
            .name("idn-storage-ask".into())
            .spawn(move || {
                let me = me;
                let at_once = crate::updates::sends_at_once().min(work.len());
                let queue = Mutex::new(work.into_iter());
                let next = || queue.lock_ok().next();
                let ask = || {
                    while let Some((fp, item, hash)) = next() {
                        let _ =
                            me.0.storage_ask(link.as_ref(), &fp, item, hash, MACHINE_WAIT);
                    }
                };
                std::thread::scope(|threads| {
                    for _ in 1..at_once {
                        // (One that can't start: the others ask its machines.)
                        let _ = std::thread::Builder::new()
                            .name("idn-storage-ask".into())
                            .spawn_scoped(threads, ask);
                    }
                    ask();
                });
            });
    }

    /// The machine `fp` sent `item` (`{}`: only asked), its answer kept and given.
    fn storage_ask(
        &self,
        link: &dyn machine_ops::LinkSide,
        fp: &str,
        item: Value,
        hash: String,
        wait: Duration,
    ) -> Result<Value, SiteError> {
        let whole = item.get("locations").is_some();
        let answer = match link.request(fp, LINK_STORAGE, item.to_string().into_bytes(), wait) {
            Ok((st, body)) if st == idn_link::wire::ST_OK => serde_json::from_slice(&body)
                .map_err(|e| Code::MachineRefused.why(format!("its answer: {e}"))),
            // (A program that has no storage locations. From one that uses some, it is
            // only stopping.)
            Ok((st, _)) if st == idn_link::wire::ST_UNKNOWN => {
                match self.storage.uses_none(fp) {
                    true => Ok(json!({"wants": []})),
                    false => Err(Code::MachineOffline
                        .why("nothing there answers for its storage locations now")),
                }
            }
            Ok((_, body)) => Err(machine_ops::machine_refusal(&body)),
            Err(e) => Err(e.into()),
        };
        if self.storage.answered(fp, hash, whole, &answer) {
            self.storage_machines_kept();
        }
        answer
    }

    /// What the machines use written down.
    fn storage_machines_kept(&self) {
        // (Known all the same; only a restart would forget it.)
        if let Err(e) = self.storage.save_machines() {
            self.log(&format!("storage: {MACHINES_FILE}: {e}"));
        }
    }

    /// The order that holds for this machine, followed.
    fn storage_live_here(&self) {
        let order = {
            let r = self.storage.running.lock_ok();
            r.orders.of(SITE_MANAGER).cloned()
        };
        if let Err(e) = self.storage.here.follow_live(order) {
            self.log(&format!("storage: transfers couldn't be paused: {e}"));
        }
    }

    // -----------------------------------------------------------------------------------
    // The commands.

    /// The `storage.…` command `cmd` with the body `v`: its answer, or why not.
    pub(super) fn storage_command(&self, cmd: &str, v: &Value) -> Result<Value, SiteError> {
        match cmd {
            "storage.locations" => Ok(self.storage_state()),
            "storage.location_add" => self.storage_add(v),
            "storage.location_change" => self.storage_change(v),
            "storage.location_remove" => self.storage_remove(v),
            "storage.location_test" => self.storage_test(v),
            "storage.recovery_export" => self.storage_recovery(v),
            "storage.live" => self.storage_live(v),
            "storage.drive_start" => self.storage_drive_start(v),
            "storage.drive_finish" => self.storage_drive_finish(v),
            other => Err(Code::NotFound.why(format!("{other}: not a storage command"))),
        }
    }

    /// An error unless `machine` is this one or a machine of the site.
    fn storage_known(&self, machine: &str) -> Result<(), SiteError> {
        if machine == SITE_MANAGER || self.storage_machines().contains_key(machine) {
            Ok(())
        } else {
            Err(Code::NotFound.why(format!(
                "machine: no machine of the site has the fingerprint {machine:?} (this one: \
                     {SITE_MANAGER})"
            )))
        }
    }

    /// `storage.location_add {name, remote, scope?, machine?, limit?, id?}` → `{ok, id,
    /// location}`. `id`: only for a location entered again whose id the site's settings still
    /// name (a site restored without a recovery file); refused when one here has it.
    fn storage_add(&self, v: &Value) -> Result<Value, SiteError> {
        let l = Location::from_call(v, SITE_MANAGER)?;
        if let Scope::Machine(m) = &l.scope {
            self.storage_known(m)?;
        }
        let shown = l.public_json();
        let (id, name) = (l.id.clone(), l.name.clone());
        self.storage
            .here
            .locations()
            .add(l)
            .map_err(|e| place_error(&e, ""))?;
        self.log(&format!("storage: location {name} added"));
        Ok(json!({"ok": true, "id": id, "location": shown}))
    }

    /// `storage.location_change {id, name?, remote?, scope?, machine?, limit?, force?,
    /// moved?}` → `{ok, location}`: the fields given; a sign-in left out stays. Refused as
    /// [`State::storage_may_change`] says.
    fn storage_change(&self, v: &Value) -> Result<Value, SiteError> {
        if let Some(m) = v["machine"].as_str() {
            self.storage_known(m)?;
        }
        self.storage_may_change(v)?;
        let list = self.storage.here.locations();
        let before = list.listed(text(v, "id")).and_then(|l| l.location.ok());
        let l = list
            .change(text(v, "id"), v)
            .map_err(|e| place_error(&e, ""))?;
        if before.is_none_or(|b| b.remote != l.remote) {
            self.storage.forget_failures(&l.id);
        }
        self.log(&format!("storage: location {} changed", l.name));
        Ok(json!({"ok": true, "location": l.public_json()}))
    }

    /// An error where the change `v` (`storage.location_change`'s) would take a location in
    /// use from who uses it: from a machine by another scope (`force`: all the same; from a
    /// feature here never), or from all of them by another place (`moved`: the files are there
    /// already, or may be left behind). A new sign-in alone is no such change.
    fn storage_may_change(&self, v: &Value) -> Result<(), SiteError> {
        let id = text(v, "id");
        let Some(l) = self.storage.here.locations().listed(id) else {
            return Ok(()); // (The change itself says so.)
        };
        let here = self.storage.here.used_by(id);
        let there = {
            let names = self.storage_machines();
            let r = self.storage.running.lock_ok();
            used_on(&r.machines, &names, id, &l.scope)
        };
        let scope = scope_after(&l, v);
        if !here.is_empty() && !is_for(&scope, SITE_MANAGER) {
            return Err(Code::InUse.why(format!(
                "scope: {} is in use here by: {}; give these another location first",
                l.name,
                here.join(", ")
            )));
        }
        let lose = there.iter().filter(|(fp, _)| !is_for(&scope, fp));
        let lose: Vec<&str> = lose.map(|(_, u)| u.as_str()).collect();
        if !lose.is_empty() && !says(v, "force") {
            return Err(Code::InUse.why(format!(
                "scope: {} is in use by: {}; it would be gone there (\"force\": true: all the \
                     same)",
                l.name,
                lose.join(", ")
            )));
        }
        let mut users = here;
        users.extend(there.into_iter().map(|(_, u)| u));
        if !users.is_empty() && !says(v, "moved") && moves(&l, v)? {
            return Err(Code::InUse.why(format!(
                "remote: {} is in use by: {}, and this is another place (\"moved\": true: the \
                     files were moved there, or may be left behind)",
                l.name,
                users.join(", ")
            )));
        }
        Ok(())
    }

    /// `storage.location_remove {id, force?}`: refused while a feature here or on a machine
    /// uses it, or a machine it is for has never said what it uses. `force`: whatever the
    /// machines use.
    fn storage_remove(&self, v: &Value) -> Result<Value, SiteError> {
        let id = text(v, "id");
        let listed = self.storage.here.locations().listed(id);
        let mut there = match &listed {
            Some(l) => self.storage_users(id, &l.scope),
            None => Vec::new(),
        };
        let forced = says(v, "force") && !there.is_empty();
        let whatever = match forced {
            true => format!(", though in use by: {}", there.join(", ")),
            false => String::new(),
        };
        if forced {
            there.clear();
        }
        self.storage.here.remove(id, &there).map_err(|e| {
            let how = match there.is_empty() {
                true => "",
                false => " (\"force\": true: removed whatever the machines use)",
            };
            idn_storage::code_of(&e).why(format!("{e}{how}"))
        })?;
        self.log(&format!(
            "storage: location {} removed{whatever}",
            listed.map(|l| l.name).unwrap_or_default()
        ));
        Ok(json!({"ok": true}))
    }

    /// `storage.drive_start {client_id?, client_secret?}` → `{ok, url}`: Google's consent
    /// page for a Drive's sign-in, to open in the person's browser.
    fn storage_drive_start(&self, v: &Value) -> Result<Value, SiteError> {
        // (One at a time: rclone waits on one port for it.)
        let before = self.storage.running.lock_ok().sign_in.take();
        drop(before);
        let si = idn_rclone::drive::SignIn::start(text(v, "client_id"), text(v, "client_secret"))
            .map_err(|e| place_error(&e, ""))?;
        let url = si.consent_url().to_owned();
        let mut r = self.storage.running.lock_ok();
        if r.stopped {
            return Err(Code::NotRunning.why("the Site Manager is stopping"));
        }
        r.sign_in = Some((std::time::Instant::now(), si));
        Ok(json!({"ok": true, "url": url}))
    }

    /// `storage.drive_finish {url, id? | name, folder?, shared_drive?, client_id?,
    /// client_secret?, limit?, moved?}` → `{ok, id, location}`: the address the browser went to after
    /// agreeing, pasted back. The Drive becomes a new location called `name` (`folder`: `IDN`
    /// when none is given; `shared_drive`: the ID of a shared drive it is in; none: the
    /// person's own Drive), or the location `id`, a Drive, is signed in to again, keeping
    /// what isn't given.
    fn storage_drive_finish(&self, v: &Value) -> Result<Value, SiteError> {
        let id = text(v, "id");
        // (Looked at first: a sign-in finished is used up.)
        if id.is_empty() && text(v, "name").is_empty() {
            return Err("name: the new location's (or id: the one signed in to again)".into());
        }
        if !id.is_empty() {
            let l = self.storage.here.locations().listed(id);
            let l = l.ok_or_else(|| no_location(id))?;
            if l.kind != "drive" {
                return Err(format!("id: {} is no Google Drive", l.name).into());
            }
        }
        if !id.is_empty() {
            self.storage_may_change(&signed_in(v, "{}"))?;
        }
        let si = self
            .storage
            .running
            .lock_ok()
            .sign_in
            .take()
            .filter(|(at, _)| at.elapsed() < SIGN_IN_LIFE)
            .map(|(_, si)| si)
            .ok_or_else(|| Code::Conflict.why("no sign-in under way (start it again)"))?;
        let token = si
            .finish(v["url"].as_str().unwrap_or(""))
            .map_err(|e| place_error(&e, ""))?;
        self.storage_signed_in(v, &token)
    }

    /// The location of [`State::storage_drive_finish`]'s fields `v` with the sign-in `token`.
    fn storage_signed_in(&self, v: &Value, token: &str) -> Result<Value, SiteError> {
        let mut given = signed_in(v, token);
        let id = text(v, "id");
        if id.is_empty() {
            if text(&given["remote"], "folder").is_empty() {
                given["remote"]["folder"] = json!("IDN");
            }
            return self.storage_add(&given);
        }
        let mut answer = self.storage_change(&given)?;
        answer["id"] = json!(id);
        Ok(answer)
    }

    /// Who uses the location `id` of the scope `scope` on the machines, as they last said, and
    /// which of them it is for never said what they use: `MACHINE: FEATURE`.
    fn storage_users(&self, id: &str, scope: &Scope) -> Vec<String> {
        let names = self.storage_machines();
        // (Without the link no machine is ever sent one.)
        let linked = self.link_side.lock_ok().is_some();
        let r = self.storage.running.lock_ok();
        let used = used_on(&r.machines, &names, id, scope);
        let mut all: Vec<String> = used.into_iter().map(|(_, u)| u).collect();
        let said = |fp: &str| r.machines.get(fp).is_some_and(|m| m.wants.is_some());
        let silent = names
            .iter()
            .filter(|(fp, _)| linked && is_for(scope, fp) && !said(fp));
        all.extend(silent.map(|(_, n)| format!("{n}: not known (it never said what it uses)")));
        all
    }

    /// `storage.location_test {id, machine?}` → `{ok, machine, health}`: a small file
    /// written, read back and removed, here or on `machine` (left out: a machine's own
    /// location there, a site's here). One of the site's is tested only on a machine that uses
    /// it: no other is sent its sign-in. `ok`: it worked. Waits for the end, a minute or so at
    /// most.
    fn storage_test(&self, v: &Value) -> Result<Value, SiteError> {
        let id = text(v, "id");
        let l = self
            .storage
            .here
            .locations()
            .listed(id)
            .ok_or_else(|| no_location(id))?;
        let machine = match (text(v, "machine"), &l.scope) {
            ("", Scope::Machine(m)) => m.clone(),
            ("", Scope::Site) => SITE_MANAGER.to_owned(),
            (m, Scope::Machine(its)) if m != its => {
                return Err(Code::Conflict.why(format!("machine: {} is another machine's", l.name)));
            }
            (m, _) => m.to_owned(),
        };
        self.storage_known(&machine)?;
        let health = if machine == SITE_MANAGER {
            self.storage
                .here
                .test(id)
                .map_err(|e| place_error(&e, ""))?
        } else {
            let link = self
                .link_side
                .lock_ok()
                .clone()
                .filter(|l| l.online(&machine))
                .ok_or_else(|| Code::MachineOffline.why("the machine isn't connected"))?;
            let (mut item, hash) = self.storage_item(&machine, &self.cloud_plan_goes());
            let has = |list: &str, of: fn(&Value) -> &Value| {
                let list = item[list].as_array().into_iter().flatten();
                list.map(of).any(|i| i == id)
            };
            if !has("locations", |l| &l["id"]) && !has("keep", |i| i) {
                return Err(Code::Conflict.why(format!(
                    "machine: nothing there uses {}, so its sign-in isn't sent there",
                    l.name
                )));
            }
            item["test"] = json!(id);
            let answer = self.storage_ask(link.as_ref(), &machine, item, hash, TEST_WAIT)?;
            let its = answer["locations"].as_array().into_iter().flatten();
            its.filter(|l| l["id"] == id)
                .map(|l| Health::from_json(&l["health"]))
                .next()
                .ok_or_else(|| Code::Conflict.why("the machine doesn't have the location"))?
        };
        Ok(json!({"ok": health.state == Works::Ok, "machine": machine,
            "health": health.to_json()}))
    }

    /// `storage.recovery_export {passphrase}` → `{ok, name, data}`: every location with its
    /// sign-in, encrypted with the passphrase, as a file to keep (`data`: base64).
    fn storage_recovery(&self, v: &Value) -> Result<Value, SiteError> {
        // (As typed: a passphrase may begin or end with a space.)
        let pass = v["passphrase"].as_str().unwrap_or("");
        let b = idn_storage::recovery::export(self.storage.here.locations(), pass)
            .map_err(|e| place_error(&e, ""))?;
        self.log("storage: a recovery file made");
        let t = idn_open_protocol::localtime::now();
        let name = format!(
            "storage-recovery-{:04}{:02}{:02}.idnstorage",
            t.year, t.month, t.day
        );
        Ok(json!({"ok": true, "name": name, "data": idn_common::text::base64(b)}))
    }

    /// `storage.live {mode, limit?, lift_after_s?, machine?}` → `{ok, live}`: transfers
    /// paused, slowed or going on, on `machine` or the whole site. A machine follows within
    /// seconds.
    fn storage_live(&self, v: &Value) -> Result<Value, SiteError> {
        let rule = LiveRule::from_json(v)?;
        let machine = Some(text(v, "machine")).filter(|m| !m.is_empty());
        if let Some(m) = machine {
            self.storage_known(m)?;
        }
        let live = {
            let mut r = self.storage.running.lock_ok();
            r.orders.give(machine, rule.as_ref());
            r.orders.to_json()
        };
        // (It holds; only a restart would forget it.)
        if let Err(e) = self.storage.save_orders() {
            self.log(&format!("storage: {ORDERS_FILE}: {e}"));
        }
        self.storage_live_here();
        self.log(&format!(
            "storage: transfers {} ({})",
            match rule.map(|r| r.mode) {
                None => "go on".to_owned(),
                Some(LiveMode::Pause) => "paused".to_owned(),
                Some(LiveMode::Slow(l)) => format!("slowed to {l}/s"),
            },
            machine.unwrap_or("the whole site")
        ));
        Ok(json!({"ok": true, "live": live}))
    }

    /// The status's `storage`, and `storage.locations`' answer: `{"locations":
    /// [Location::public_json and "state", "used_by", "machines": {MACHINE: health}, …],
    /// "worst", "live": {"site", "machines", "now"}, "signing_in": a Google sign-in is under
    /// way, "machine_errors": {MACHINE: error}}` (`live.now`: what holds on each machine, as
    /// it says).
    pub(super) fn storage_state(&self) -> Value {
        let names = self.storage_machines();
        let list = self.storage.here.locations().list();
        let r = self.storage.running.lock_ok();
        let mut all = Vec::new();
        let locations: Vec<Value> = list
            .iter()
            .map(|l| {
                let mut machines = serde_json::Map::new();
                let (mut states, mut used_by) = (Vec::new(), Vec::new());
                let broken = l.location.is_err();
                // (What the site's settings name is in use, on whichever machine.)
                used_by.extend(self.storage.here.used_by(&l.id));
                let here = match &l.scope {
                    Scope::Site => true,
                    Scope::Machine(m) => m == SITE_MANAGER,
                };
                // (A sign-in that can't be opened here is trouble whosever it is.)
                if here || broken {
                    let h = self.storage.here.health(&l.id);
                    states.push(h.state);
                    machines.insert(SITE_MANAGER.to_owned(), h.to_json());
                }
                for (fp, m) in &r.machines {
                    let Some(h) = m.healths.get(&l.id).filter(|_| names.contains_key(fp)) else {
                        continue;
                    };
                    states.push(h.state);
                    machines.insert(fp.clone(), h.to_json());
                }
                let there = used_on(&r.machines, &names, &l.id, &l.scope);
                used_by.extend(there.into_iter().map(|(_, u)| u));
                let state = of_all(&states);
                all.push(state);
                let mut v = l.public.clone();
                v["state"] = json!(state.as_str());
                v["used_by"] = json!(used_by);
                v["machines"] = Value::Object(machines);
                v
            })
            .collect();
        let errors: serde_json::Map<String, Value> = r
            .machines
            .iter()
            .filter(|(_, m)| !m.error.is_empty())
            .map(|(fp, m)| (fp.clone(), json!(m.error)))
            .collect();
        let mut now: serde_json::Map<String, Value> = r
            .machines
            .iter()
            .filter(|(_, m)| !m.live.is_null())
            .map(|(fp, m)| (fp.clone(), m.live.clone()))
            .collect();
        if let Some(l) = self.storage.here.live() {
            now.insert(SITE_MANAGER.to_owned(), l.to_json());
        }
        let mut live = r.orders.to_json();
        live["now"] = Value::Object(now);
        json!({"locations": locations, "worst": worst(all).as_str(), "live": live,
            "signing_in": r.sign_in.is_some(), "machine_errors": errors})
    }
}

#[cfg(test)]
mod tests;
