//! Updates from the Site Manager (G10, idn-site-manager.md §SM.9): the releases of the
//! applications carrying IDN that it keeps (each checked as it comes against IDN's release
//! keys and the carriers' keys, [`release::site_keys`]), sent only to the machines each
//! release's application carries (their reports' `managed_by`), the pieces the machines
//! fetch (with a token the update gives them), and the rollout — one machine first by
//! default, the rest once its install is done. Each machine is sent the release the way
//! it is connected: on the LAN trust connection when it reports there, else over the link
//! (held until it connects; lab N28), so one rollout reaches both.
use idn_common::sync::LockOk as _;
use idn_open_protocol::release::{self, Release};
use idn_open_protocol::trust::Authority;
use idn_open_protocol::xml::Element;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long the first machine has (installing, then its check-in) before a staged rollout
/// stops; "at the next restart", a day.
const FIRST_NOW: Duration = Duration::from_secs(20 * 60);
const FIRST_RESTART: Duration = Duration::from_secs(24 * 3600);

/// Offers a release to one machine over the link: (fingerprint, product, version, when,
/// by whom). Set by the link component when it runs beside the API.
pub(crate) type LinkOffer =
    std::sync::Arc<dyn Fn(&str, &str, &str, &str, &str) -> Result<(), String> + Send + Sync>;

/// A rollout under way.
struct Job {
    product: String,
    version: String,
    when: String,
    token: String,
    /// Who started it (the link's audit of what goes over it).
    by: String,
    /// The first machine (staged), and the others, still to be sent.
    first: Option<String>,
    rest: Vec<String>,
    started: Instant,
    state: String,
    /// Each machine sent to, and whether it took it.
    sent: Vec<SendResult>,
}

pub(super) struct Updates {
    /// The Site Manager's folder: the releases kept in `releases/`, each checked as it
    /// comes and as it is opened; the carriers' keys in [`release::CARRIER_KEYS`].
    dir: std::path::PathBuf,
    /// Tokens for the pieces: the product and version they open, until when.
    tokens: Mutex<HashMap<String, (String, String, Instant)>>,
    job: Mutex<Option<Job>>,
    /// The link's way to a machine, once the link component runs.
    link: std::sync::RwLock<Option<LinkOffer>>,
}

impl Updates {
    pub(super) fn new(site_dir: &Path) -> Updates {
        Updates {
            dir: site_dir.to_owned(),
            tokens: Mutex::default(),
            job: Mutex::default(),
            link: std::sync::RwLock::default(),
        }
    }

    /// How a machine not on the LAN is sent a release from now on (the link's offer).
    pub(crate) fn set_link(&self, f: LinkOffer) {
        *self.link.write().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    fn link(&self) -> Option<LinkOffer> {
        self.link.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The releases kept, checked against the carriers' keys as they are now
    /// (`IDN_RELEASE_KEYS`, and [`release::CARRIER_KEYS`] in the Site Manager's folder).
    fn store(&self) -> release::Store {
        release::Store::new(self.dir.join("releases"))
            .with_product_keys(release::site_keys(&self.dir))
            .max_size(release::release_max_size())
    }

    fn open(&self, product: &str, version: &str) -> io::Result<Release> {
        self.store().open(product, version)
    }

    /// The releases kept, by product, newest version first: `[{version, notes, created,
    /// product, track, platforms, size}]`.
    pub(super) fn list(&self) -> Vec<Value> {
        self.store()
            .list()
            .iter()
            .map(|r| {
                let m = &r.manifest;
                json!({"version": m.version, "notes": m.notes, "created": m.created,
                   "product": m.product, "track": m.track,
                   "platforms": m.packages.iter().map(|p| p.platform.clone()).collect::<Vec<_>>(),
                   "size": m.packages.iter().map(|p| p.size).sum::<u64>()})
            })
            .collect()
    }

    /// A piece of an upload, at `offset` (0 starts it again).
    pub(super) fn upload_piece(&self, offset: u64, body: &[u8]) -> io::Result<()> {
        self.store().upload_piece(offset, body)
    }

    /// The upload whole: checked (signed with IDN's key or its product's carrier key,
    /// whole), kept by its product and version. Its manifest.
    pub(super) fn upload_done(&self) -> io::Result<release::Manifest> {
        self.store().upload_done()
    }

    pub(super) fn delete(&self, product: &str, version: &str) -> io::Result<()> {
        if self.store().remove(product, version)? {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "no such release"))
        }
    }

    /// A piece of `product`'s `version` `platform` package for a machine with the update's
    /// token (one rollout's, for that release only).
    pub(super) fn piece(
        &self,
        product: &str,
        version: &str,
        platform: &str,
        offset: u64,
        len: usize,
        token: &str,
    ) -> Result<Vec<u8>, &'static str> {
        let ok = self
            .tokens
            .lock_ok()
            .get(token)
            .is_some_and(|(p, v, until)| p == product && v == version && Instant::now() < *until);
        if !ok {
            return Err("403 Forbidden");
        }
        self.store()
            .piece(product, version, platform, offset, len)
            .map_err(|_| "404 Not Found")
    }

    /// Starts a rollout of `product`'s `version` to `to` (`when`: `now` or `restart`;
    /// `staged`: one machine first).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        &self,
        a: &Authority,
        product: &str,
        version: &str,
        to: Vec<String>,
        when: &str,
        staged: bool,
        port: u16,
        by: &str,
    ) -> Result<Value, String> {
        if to.is_empty() {
            return Err("choose the machines".into());
        }
        if !matches!(when, "now" | "restart") {
            return Err("when: now or restart".into());
        }
        let r = self.open(product, version).map_err(|e| e.to_string())?;
        // Only the machines the release's application carries (idn-site-manager.md §SM.9):
        // the others refused here with the reason (the machine refuses too).
        let (refused, to) = split_carried(&a.node_reports(), &r.manifest.product, to);
        if to.is_empty() {
            return Err(all_refused(&refused));
        }
        // A beta release to machines on the beta track only (each machine's track: the
        // device option `update.track`, "stable" unless set).
        let track_of = |fp: &str| machine_track(a, fp);
        let off: Vec<&String> = to
            .iter()
            .filter(|fp| !release::track_fits(&r.manifest.track, &track_of(fp)))
            .collect();
        if !off.is_empty() {
            return Err(format!(
                "a {} release: {} machine(s) on the stable track (set their update.track to beta)",
                r.manifest.track,
                off.len()
            ));
        }
        if self
            .job
            .lock_ok()
            .as_ref()
            .is_some_and(|j| j.first.is_some())
        {
            return Err("an update is waiting for its first machine: wait, or stop it".into());
        }
        let token = self.new_token(product, version);
        let mut job = Job {
            product: product.to_owned(),
            version: version.to_owned(),
            when: when.to_owned(),
            token,
            by: by.to_owned(),
            first: None,
            rest: Vec::new(),
            started: Instant::now(),
            state: String::new(),
            sent: Vec::new(),
        };
        let (first, rest) = if staged && to.len() > 1 {
            (vec![to[0].clone()], to[1..].to_vec())
        } else {
            (to, Vec::new())
        };
        let link = self.link();
        let sent = send_all(a, &first, &r, &job.token, when, port, link.as_ref(), by);
        let first_ok = sent.first().is_some_and(|s| s.1.is_ok());
        job.sent.extend(refused);
        job.sent.extend(sent);
        if rest.is_empty() {
            job.state = "sent".into();
        } else {
            job.first = Some(first[0].clone());
            job.rest = rest;
            job.state = if first_ok {
                "first".into()
            } else {
                "stopped: the first machine refused it".into()
            };
            if !first_ok {
                job.first = None;
            }
        }
        let out = self.job_json(&job);
        *self.job.lock_ok() = Some(job);
        Ok(out)
    }

    /// A token for the pieces of `product`'s `version`, long enough for every machine's
    /// download (a day: "at the next restart" fetches now).
    fn new_token(&self, product: &str, version: &str) -> String {
        let token = idn_open_protocol::random::token_hex(16);
        let now = Instant::now();
        let mut tokens = self.tokens.lock_ok();
        // Those past their day dropped: one is made for every rollout and offer.
        tokens.retain(|_, (_, _, until)| *until > now);
        tokens.insert(
            token.clone(),
            (
                product.to_owned(),
                version.to_owned(),
                now + Duration::from_secs(24 * 3600),
            ),
        );
        token
    }

    /// The link API's offer to the machines of `to` reporting on the LAN (§SM.9.2, one
    /// rollout either way): not staged, each machine on its own (another carrier, the
    /// track: refused with why, the others sent it), with a token of its own. The panel's
    /// rollout ([`start`](Self::start)'s job) is left as it is: neither overwrites the
    /// other.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_lan(
        &self,
        a: &Authority,
        product: &str,
        version: &str,
        to: Vec<String>,
        when: &str,
        port: u16,
        by: &str,
    ) -> Vec<SendResult> {
        if to.is_empty() {
            return Vec::new();
        }
        let r = match self.open(product, version) {
            Ok(r) => r,
            Err(e) => return to.into_iter().map(|fp| (fp, Err(e.to_string()))).collect(),
        };
        let (mut out, to) = split_carried(&a.node_reports(), &r.manifest.product, to);
        // Off the release's track: each refused alone, as the link's are.
        let (off, to) = split_track(&r.manifest.track, to, |fp| machine_track(a, fp));
        out.extend(off);
        if to.is_empty() {
            return out;
        }
        let token = self.new_token(product, version);
        let link = self.link();
        out.extend(send_all(a, &to, &r, &token, when, port, link.as_ref(), by));
        out
    }

    /// The staged rollout's next step: the first machine done → the rest; failed or too
    /// long → stopped.
    /// `linked`: the link's side of the machines (a first machine on the link says how its
    /// install went in its `node/update` value).
    pub(super) fn tick(&self, a: &Authority, port: u16, linked: &crate::machines::LinkSides) {
        let mut g = self.job.lock_ok();
        let Some(job) = g.as_mut() else { return };
        let Some(first) = job.first.clone() else {
            return;
        };
        let u = a
            .node_reports()
            .into_iter()
            .find(|r| r.fingerprint == first)
            .and_then(|r| r.report.child("update").cloned());
        let (state, version) = u
            .as_ref()
            .map(|u| {
                (
                    u.attr("state").unwrap_or("").to_owned(),
                    u.attr("version").unwrap_or("").to_owned(),
                )
            })
            .filter(|(_, v)| *v == job.version)
            .or_else(|| {
                let v = &linked.get(&first)?.values.get("node/update")?["value"];
                let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
                Some((s("state"), s("version")))
            })
            .unwrap_or_default();
        let limit = if job.when == "now" {
            FIRST_NOW
        } else {
            FIRST_RESTART
        };
        if version == job.version && state == "done" {
            job.first = None;
            job.state = "sent".into();
            let rest = std::mem::take(&mut job.rest);
            let (product, version, token, when, by) = (
                job.product.clone(),
                job.version.clone(),
                job.token.clone(),
                job.when.clone(),
                job.by.clone(),
            );
            // Sent without the job locked (the panel's status waits on it: else up to 10 s
            // a machine, one after another).
            drop(g);
            if let Ok(r) = self.open(&product, &version) {
                let link = self.link();
                let sent = send_all(a, &rest, &r, &token, &when, port, link.as_ref(), &by);
                if let Some(job) = self.job.lock_ok().as_mut()
                    && job.token == token
                {
                    job.sent.extend(sent);
                }
            }
        } else if version == job.version && matches!(state.as_str(), "failed" | "rolled_back") {
            job.first = None;
            job.state = format!(
                "stopped: the first machine {}",
                if state == "failed" {
                    "failed"
                } else {
                    "rolled back"
                }
            );
        } else if job.started.elapsed() > limit {
            job.first = None;
            job.state = "stopped: the first machine didn't finish in time".into();
        }
    }

    /// Stops a staged rollout before the rest are sent.
    pub(super) fn stop(&self) {
        if let Some(j) = self.job.lock_ok().as_mut()
            && j.first.is_some()
        {
            j.first = None;
            j.state = "stopped".into();
        }
    }

    fn job_json(&self, j: &Job) -> Value {
        json!({"product": j.product, "version": j.version, "when": j.when, "state": j.state, "first": j.first,
               "waiting": j.rest,
               "sent": j.sent.iter().map(|(fp, r)| json!({
                   "fingerprint": fp, "ok": r.is_ok(), "error": r.as_ref().err(),
                   // Held for the link: taken by the Site Manager, not yet by the machine
                   // (its `node/update` says how it goes; a refusal there comes later).
                   "held": matches!(r, Ok(Via::Link)),
                   "state": match r {
                       Ok(Via::Lan) => "sent",
                       Ok(Via::Link) => "held for the link",
                       Err(_) => "refused",
                   },
               })).collect::<Vec<_>>()})
    }

    pub(super) fn state(&self) -> Value {
        json!({
            "releases": self.list(),
            "job": self.job.lock_ok().as_ref().map(|j| self.job_json(j)),
            "platform": release::platform(),
            "keys": self.store().key_count(),
        })
    }
}

/// Sends `r` to machine `fp`: the signed manifest (the machine checks it), where and how to
/// fetch its package.
/// [`send`] to each of `to`, all at once; their results in order.
#[allow(clippy::too_many_arguments)]
fn send_all(
    a: &Authority,
    to: &[String],
    r: &Release,
    token: &str,
    when: &str,
    port: u16,
    link: Option<&LinkOffer>,
    by: &str,
) -> Vec<SendResult> {
    std::thread::scope(|s| {
        let running: Vec<_> = to
            .iter()
            .map(|fp| (fp, s.spawn(move || send(a, fp, r, token, when, port, link, by))))
            .collect();
        running
            .into_iter()
            .map(|(fp, t)| {
                let res = t
                    .join()
                    .unwrap_or_else(|_| Err("internal error sending the update".into()));
                (fp.clone(), res)
            })
            .collect()
    })
}

#[allow(clippy::too_many_arguments)]
fn send(
    a: &Authority,
    fp: &str,
    r: &Release,
    token: &str,
    when: &str,
    port: u16,
    link: Option<&LinkOffer>,
    by: &str,
) -> Result<Via, String> {
    let report = a
        .node_reports()
        .into_iter()
        .find(|x| x.fingerprint == fp)
        .map(|x| x.report);
    // Not reporting its `<update>` state on the LAN: over the link, which checks its
    // carrier and track there and holds it until the machine connects (lab N28).
    if !report.as_ref().is_some_and(|x| x.child("update").is_some()) {
        return match link {
            Some(offer) => {
                offer(fp, &r.manifest.product, &r.manifest.version, when, by).map(|()| Via::Link)
            }
            None => Err("it hasn't reported its update state yet and isn't on the link: try \
                 again once it is online"
                .into()),
        };
    }
    // Not carried by the release's application (idn-site-manager.md §SM.9; since the
    // rollout started, for the rest of a staged one): not sent.
    if let Some(why) = not_carried(report.as_ref(), &r.manifest.product) {
        return Err(why);
    }
    let b64 = |b: &[u8]| idn_common::text::base64(b);
    let e = Element::new("update")
        .with_attr("version", &r.manifest.version)
        .with_attr("when", when)
        .with_attr("port", &port.to_string())
        .with_attr("token", token)
        .with_attr("manifest", &b64(&r.manifest_bytes))
        .with_attr("signature", &b64(&r.signature));
    match a.update_node(fp, e, Duration::from_secs(10)) {
        Ok(reply) if reply.attr("ok") == Some("true") => Ok(Via::Lan),
        Ok(reply) => Err(reply
            .attr("error")
            .unwrap_or("the machine refused")
            .to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

/// The application carrying a machine's IDN Node (idn-site-manager.md §SM.9): its report's
/// `<update managed_by>`; `None`: no carrier (it takes no releases).
pub(super) fn managed_by_of(report: &Element) -> Option<String> {
    report
        .child("update")?
        .attr("managed_by")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// Why a release of `product` isn't sent to the machine whose report is `report`: none
/// when its carrier is that product.
fn not_carried(report: Option<&Element>, product: &str) -> Option<String> {
    match report.and_then(managed_by_of) {
        Some(p) if p == product => None,
        Some(p) => Some(format!("carried by {p}, not {product}: its releases only")),
        None => Some("no carrier registered: the application that installed IDN there updates it".into()),
    }
}

/// How a machine was sent a release: on the LAN trust connection (it took it), or held
/// for the link until it connects (its `node/update` says how it goes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    Lan,
    Link,
}

/// A machine and how sending it an update went (`Err`: why not).
pub(crate) type SendResult = (String, Result<Via, String>);

/// `to` less the machines a release of `product` isn't for (by their reports: another
/// carrier, or none), and those, each with the reason. A machine with no report yet is
/// kept (sending it says why).
fn split_carried(
    reports: &[idn_open_protocol::trust::NodeReport],
    product: &str,
    to: Vec<String>,
) -> (Vec<SendResult>, Vec<String>) {
    let mut refused = Vec::new();
    let mut rest = Vec::new();
    for fp in to {
        let why = reports
            .iter()
            .find(|x| x.fingerprint == fp)
            .and_then(|x| not_carried(Some(&x.report), product));
        match why {
            Some(w) => refused.push((fp, Err(w))),
            None => rest.push(fp),
        }
    }
    (refused, rest)
}

/// `to` less the machines whose update track doesn't take a `track` release (a beta one on
/// a stable machine, §SM.9.1), and those, each with why; `track_of` gives a machine's.
fn split_track(
    track: &str,
    to: Vec<String>,
    track_of: impl Fn(&str) -> String,
) -> (Vec<SendResult>, Vec<String>) {
    let mut refused = Vec::new();
    let mut rest = Vec::new();
    for fp in to {
        let t = track_of(&fp);
        if release::track_fits(track, &t) {
            rest.push(fp);
        } else {
            let why = format!("a {track} release, and the machine is on the {t} track");
            refused.push((fp, Err(why)));
        }
    }
    (refused, rest)
}

/// The answer when no machine chosen takes the release: their reasons, each once (one
/// machine's: its reason as is).
fn all_refused(refused: &[SendResult]) -> String {
    let mut why: Vec<&str> = Vec::new();
    for w in refused
        .iter()
        .filter_map(|(_, r)| r.as_ref().err().map(String::as_str))
    {
        if !why.contains(&w) {
            why.push(w);
        }
    }
    if why.is_empty() {
        "choose the machines".into()
    } else {
        why.join("; ")
    }
}

/// A machine's update track: the device option `update.track`, "stable" unless set.
pub(super) fn machine_track(a: &Authority, fp: &str) -> String {
    a.options()
        .entries()
        .into_iter()
        .find(|(s, k, _)| {
            *s == idn_open_protocol::trust::OptionScope::Device(fp.to_owned())
                && k == "update.track"
        })
        .map(|(_, _, v)| v)
        .unwrap_or_else(|| release::STABLE.to_owned())
}

impl Updates {
    /// The newest release (by version) kept for `product` that a machine on `track` may
    /// take (§N.42), its version.
    pub(super) fn newest_for(&self, product: &str, track: &str) -> Option<String> {
        self.store()
            .newest_for(product, track)
            .map(|r| r.manifest.version)
    }
}

/// Back to the release installed on `fp` before its current one (the machine hands the
/// package it kept to its carrier; with none kept, its answer comes back as the error).
pub(super) fn rollback(a: &Authority, fp: &str) -> Result<(), String> {
    match a.update_node(fp, Element::new("rollback"), Duration::from_secs(10)) {
        Ok(reply) if reply.attr("ok") == Some("true") => Ok(()),
        Ok(reply) => Err(reply
            .attr("error")
            .unwrap_or("the machine refused")
            .to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_goes_only_to_the_machines_its_application_carries() {
        let report = |fp: &str, update: Option<Element>| idn_open_protocol::trust::NodeReport {
            fingerprint: fp.into(),
            report: match update {
                Some(u) => Element::new("idn_node_report").with_child(u),
                None => Element::new("idn_node_report"),
            },
            age: Duration::ZERO,
            address: None,
        };
        let carried = |p: &str| {
            Some(
                Element::new("update")
                    .with_attr("managed_by", p)
                    .with_attr("managed_by_source", "carrier"),
            )
        };
        let reports = [
            report("aa", carried("example-player")),
            report("bb", carried("other-app")),
            report("cc", Some(Element::new("update").with_attr("managed_by", " "))),
            report("dd", Some(Element::new("update").with_attr("state", "done"))),
        ];
        assert_eq!(
            managed_by_of(&reports[0].report).as_deref(),
            Some("example-player")
        );
        assert_eq!(managed_by_of(&reports[2].report), None);
        let (refused, rest) = split_carried(
            &reports,
            "example-player",
            ["aa", "bb", "cc", "dd", "ee"].map(String::from).to_vec(),
        );
        // Its own carrier's, and one not reported yet (sending it says why).
        assert_eq!(rest, ["aa", "ee"]);
        let why: Vec<(&str, &str)> = refused
            .iter()
            .map(|(fp, r)| (fp.as_str(), r.as_ref().unwrap_err().as_str()))
            .collect();
        assert_eq!(why[0], ("bb", "carried by other-app, not example-player: its releases only"));
        assert!(why[1].1.starts_with("no carrier registered"), "{:?}", why[1]);
        assert_eq!(why.len(), 3);
        // Every machine chosen refused: the reasons, each once.
        assert_eq!(
            all_refused(&refused[1..]),
            "no carrier registered: the application that installed IDN there updates it"
        );
        assert_eq!(all_refused(&[]), "choose the machines");
        assert!(not_carried(None, "example-player").is_some());
    }

    /// The link API's offer to machines on the LAN (§SM.9.2): a beta release refuses the
    /// stable machines one by one and goes to the beta ones (lab N28 follow-up).
    #[test]
    fn a_beta_release_skips_only_the_stable_machines() {
        let tracks = |fp: &str| {
            if fp.starts_with('b') {
                release::BETA.to_owned()
            } else {
                release::STABLE.to_owned()
            }
        };
        let to = ["b1", "s1", "b2"].map(String::from).to_vec();
        let (off, rest) = split_track(release::BETA, to.clone(), tracks);
        assert_eq!(rest, ["b1", "b2"]);
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].0, "s1");
        assert_eq!(
            off[0].1.as_ref().unwrap_err(),
            &format!("a {} release, and the machine is on the {} track", release::BETA, release::STABLE)
        );
        // A stable release: every machine.
        let (off, rest) = split_track(release::STABLE, to.clone(), tracks);
        assert!(off.is_empty());
        assert_eq!(rest, to);
        // How each is said in the job: sent, held for the link, refused.
        let dir = idn_common::testing::TempDir::new("idn-site-updates-via");
        let u = Updates::new(&dir);
        let j = Job {
            product: "p".into(),
            version: "1".into(),
            when: "now".into(),
            token: String::new(),
            by: String::new(),
            first: None,
            rest: Vec::new(),
            started: Instant::now(),
            state: "sent".into(),
            sent: vec![
                ("a".into(), Ok(Via::Lan)),
                ("b".into(), Ok(Via::Link)),
                ("c".into(), Err("no".into())),
            ],
        };
        let v = u.job_json(&j);
        let states: Vec<&str> = v["sent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["sent", "held for the link", "refused"]);
        assert_eq!(v["sent"][1]["held"], true);
        assert_eq!(v["sent"][0]["held"], false);
    }

    #[test]
    fn versions_as_names_and_pieces_by_token() {
        for v in ["0.3.0", "0.3.0-rv9", "1.0.0+build.5", "v2_beta"] {
            assert!(release::safe_version(v), "{v}");
        }
        for v in ["", "../x", "a/b", ".hidden", "a b", "x\\y"] {
            assert!(!release::safe_version(v), "{v}");
        }
        let dir = idn_common::testing::TempDir::new("idn-site-updates");
        let u = Updates::new(&dir);
        // Uploads in order only.
        u.upload_piece(0, b"abc").unwrap();
        assert!(u.upload_piece(10, b"x").is_err());
        u.upload_piece(3, b"def").unwrap();
        assert_eq!(
            std::fs::read(dir.join("releases").join("upload.part")).unwrap(),
            b"abcdef"
        );
        // Not a release: refused, and gone.
        assert!(u.upload_done().is_err());
        assert!(!dir.join("releases").join("upload.part").exists());
        let later = Instant::now() + Duration::from_secs(60);
        const P: &str = "example-player";
        u.tokens
            .lock_ok()
            .insert("t1".into(), (P.into(), "0.3.0".into(), later));
        u.tokens.lock_ok().insert(
            "t0".into(),
            (P.into(), "0.3.0".into(), Instant::now() - Duration::from_millis(1)),
        );
        // No token, a wrong one, another version's, another product's, an expired one.
        for (p, v, t) in [
            (P, "0.3.0", ""),
            (P, "0.3.0", "t2"),
            (P, "0.2.0", "t1"),
            ("other-app", "0.3.0", "t1"),
            (P, "0.3.0", "t0"),
        ] {
            assert_eq!(
                u.piece(p, v, "linux-x86_64", 0, 10, t),
                Err("403 Forbidden"),
                "{p} {v} {t}"
            );
        }
        // The right token: then whether the release is here.
        assert_eq!(
            u.piece(P, "0.3.0", "linux-x86_64", 0, 10, "t1"),
            Err("404 Not Found")
        );
        // A new token drops the expired ones, the others kept.
        let t = u.new_token(P, "0.3.0");
        let tokens = u.tokens.lock_ok();
        assert!(tokens.contains_key(&t) && tokens.contains_key("t1"));
        assert!(!tokens.contains_key("t0"));
    }
}
