//! What the Site Manager pushes to machines (E6, idn-site-manager.md §SM.5.3): one
//! definition ([`SiteManager::config_for`]: the site's options, the module files by site,
//! tag and machine, unattended remote support, the CRL and the link's addresses), read
//! from the site's one settings store (`crate::site_settings`, §SM.5.4), and one push
//! ([`SiteManager::push_settings`]) that delivers it over whichever way each machine is
//! connected: its link (`idn.config`), then its LAN trust connection (`site_settings`,
//! idn-node.md §N.45) when the link gives no answer; what no way took is kept owed and
//! sent when the machine is next reached ([`Owed`], a lab check).

use super::*;
use crate::reach::{Purpose, Tried, Way};
use crate::site_settings::{Kind, Scope};

/// The site option for unattended remote support (§SM.10.2), `true` or `false`.
pub(crate) const REMOTE_UNATTENDED: &str = "remote.unattended";

/// Machines sent their settings at once (each waits up to [`PUSH_WAIT`] on a way for its
/// answer).
const PUSH_AT_ONCE: usize = 8;
/// How long a machine has to take its settings on one way before the other is tried (or
/// they are kept owed).
const PUSH_WAIT: Duration = Duration::from_secs(10);
/// How often settings still owed are tried again by default, seconds
/// (`IDN_SETTINGS_RETRY_S`).
pub const SETTINGS_RETRY_DEFAULT_S: u64 = 15;

/// How often settings still owed are tried again: `IDN_SETTINGS_RETRY_S` (at least 1),
/// else [`SETTINGS_RETRY_DEFAULT_S`].
fn settings_retry() -> Duration {
    let secs = idn_common::switches::value("IDN_SETTINGS_RETRY_S")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s >= 1)
        .unwrap_or(SETTINGS_RETRY_DEFAULT_S);
    Duration::from_secs(secs)
}

/// What a machine is owed of its settings (§SM.5.3; a lab check: a change its link didn't
/// take, the link not yet declared dead, never reached it), kept per machine while the
/// Site Manager runs. A delivery always sends the settings as they are when it is made,
/// one a machine at a time, so the newest wins and nothing older comes after it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Owed {
    /// Changes of its settings so far, and how many of them it has taken (it took the
    /// settings as they were after that many): owed while fewer.
    wanted: u64,
    taken: u64,
    /// The link (by its number) a try went unanswered on since: those settings may still
    /// arrive there, late, older than what it took since the other way; the newest are
    /// sent on that link once it answers. A link that went doesn't matter (its late items
    /// went with it, and a new link's hello carries the newest).
    late_on: Option<u64>,
    /// The way it took the newest it answered for; none: it refused them.
    via: Option<Way>,
    /// What was last logged of a try no way took: after how many changes, and why.
    said: Option<(u64, String)>,
}

impl Owed {
    /// Whether to log that the settings as they were after `n` changes weren't taken, for
    /// `why`: once for a change, and again when the reason is another (they are tried again
    /// every some seconds for as long as the machine is reached).
    fn say(&mut self, n: u64, why: &str) -> bool {
        let new = self
            .said
            .as_ref()
            .is_none_or(|(of, was)| *of != n || was != why);
        if new {
            self.said = Some((n, why.to_owned()));
        }
        new
    }

    /// Whether anything is still to be sent to it.
    fn owed(&self) -> bool {
        self.taken < self.wanted || self.late_on.is_some()
    }

    /// The ways to try now for machine `r`, its link now numbered `link`: the one rule's
    /// ([`Purpose::Settings`]: its link, then its LAN) while a change is owed; else its
    /// link alone while a try may still arrive late there; else none.
    fn ways(&mut self, r: &crate::reach::Reach, link: Option<u64>) -> Vec<Way> {
        if self.late_on.is_some() && self.late_on != link {
            self.late_on = None;
        }
        if self.taken < self.wanted {
            r.ways_for(Purpose::Settings)
        } else if self.late_on.is_some() && r.on(Way::Link) {
            vec![Way::Link]
        } else {
            Vec::new()
        }
    }

    /// After a delivery of the settings as they were after `n` changes, on link number
    /// `link`: how it went (`tried`: taken, or refused, which isn't tried again, on `way`; or
    /// no answer), and whether a try on the link went out with no answer.
    fn after(
        &mut self,
        n: u64,
        way: Option<Way>,
        tried: &Tried<()>,
        link_late: bool,
        link: Option<u64>,
    ) {
        if !matches!(tried, Tried::NoAnswer { .. }) {
            if matches!(tried, Tried::Taken(())) {
                self.via = way;
            } else if n > self.taken {
                // (Refused on the link once the LAN took the same: it has them.)
                self.via = None;
            }
            self.taken = self.taken.max(n);
            if way == Some(Way::Link) {
                self.late_on = None;
            }
        }
        if link_late {
            self.late_on = link;
        }
    }
}

/// The pushed value that carries the settings on the LAN trust connection.
pub(crate) const LAN_SETTINGS: &str = "site_settings";

impl SiteManager {
    /// The site's one settings store (§SM.5.4).
    pub fn settings(&self) -> &crate::site_settings::SiteSettings {
        &self.0.settings
    }

    /// Every stored module file: (scope, name, text), by scope then name; scope `site`,
    /// `machine:<fp>` or `tag:<key>=<value>`. The scopes in the order they apply, each
    /// overriding the ones before for a name: the site's, the tags', the machines'
    /// (by their text they came machine, site, tag).
    pub fn module_files(&self) -> io::Result<Vec<(String, String, String)>> {
        let mut v: Vec<(String, String, String)> = self
            .0
            .settings
            .of_kind(Kind::Module)?
            .into_iter()
            .map(|e| (e.scope.text(), e.name, e.value))
            .collect();
        let rank = |scope: &str| match scope {
            "site" => 0,
            s if s.starts_with("tag:") => 1,
            _ => 2,
        };
        v.sort_by(|a, b| (rank(&a.0), a).cmp(&(rank(&b.0), b)));
        Ok(v)
    }

    /// Checks and stores a module file for `scope` (`site`, `machine:<fp>` or
    /// `tag:<k>=<v>`), then sends the machines it applies to their new settings. Refused:
    /// a file that isn't valid, or names actions (only a machine's own files may).
    pub async fn put_module(&self, scope: &str, name: &str, text: &str) -> io::Result<Vec<String>> {
        Ok(self.put_module_sent(scope, name, text).await?.0)
    }

    /// [`put_module`](Self::put_module), and how its settings went to each machine
    /// ([`push_settings`](Self::push_settings): by fingerprint, `link`, `lan`, `pending`
    /// or `refused`), for the audit's `via`.
    pub(crate) async fn put_module_sent(
        &self,
        scope: &str,
        name: &str,
        text: &str,
    ) -> io::Result<(Vec<String>, BTreeMap<String, &'static str>)> {
        let invalid = |m: String| idn_common::err::invalid_input(m);
        let scope = Scope::parse(scope).filter(|s| Kind::Module.takes(s));
        let Some(scope) = scope.filter(|_| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
        }) else {
            return Err(invalid(
                "scope: site, machine:<fingerprint> or tag:<key>=<value>; name: letters, digits, - and _"
                    .into(),
            ));
        };
        let parsed: idn_link::config::Settings =
            toml::from_str(text).map_err(|e| invalid(format!("not valid: {e}")))?;
        if !parsed.action.is_empty() {
            return Err(idn_common::code::Code::NotAllowed.io_as(
                io::ErrorKind::InvalidInput,
                "actions can only be set in a machine's own files",
            ));
        }
        let warnings = pushed_warnings(&parsed);
        // (The store's commit off the runtime's workers.)
        let (sc, n, t) = (scope.clone(), name.to_owned(), text.to_owned());
        sidecar::blocking(self, move |sm| sm.0.settings.put(Kind::Module, &sc, &n, &t)).await?;
        let sent = self.push_settings(&scope).await;
        Ok((warnings, sent))
    }

    /// Removes the module file `name` of `scope`; whether there was one (and the machines
    /// it applied to sent their settings).
    pub async fn remove_module(&self, scope: &str, name: &str) -> io::Result<bool> {
        let Some(scope) = Scope::parse(scope).filter(|s| Kind::Module.takes(s)) else {
            return Ok(false);
        };
        let (sc, n) = (scope.clone(), name.to_owned());
        let gone =
            sidecar::blocking(self, move |sm| sm.0.settings.remove(Kind::Module, &sc, &n)).await?;
        if gone {
            self.push_settings(&scope).await;
        }
        Ok(gone)
    }

    /// The module files for machine `fp` with `tags`: the site's, its tags', its own (the
    /// most specific wins a name; `crate::site_settings`).
    fn modules_of(&self, fp: &str, tags: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        self.0
            .settings
            .modules_for(fp, tags, self.0.cfg.log_name.as_deref())
    }

    /// What a machine is told at hello and on a change: the CRL, its modules, the site's
    /// options and the link's addresses now (idn-link.md §L.4.5, §L.4.8; addresses absent when none are set).
    pub(super) fn config_for(&self, m: &Machine) -> serde_json::Value {
        self.config_of(&m.fingerprint, &m.tags)
    }

    /// [`config_for`](Self::config_for) by fingerprint and tags: the one definition of what
    /// machine `fp` is pushed, whichever way it is connected. Its modules and the options
    /// are the site's one settings store's (§SM.5.4).
    pub fn config_of(&self, fp: &str, tags: &BTreeMap<String, String>) -> serde_json::Value {
        let options = self.site_options();
        let mut v = serde_json::json!({
            "crl": b64(self.0.authority.crl_der()),
            "modules": self.modules_of(fp, tags),
            // The site's unattended remote support (§SM.10.2); absent or false: the
            // machine asks the person there before a screen session.
            "remote_unattended": unattended(&options, fp),
            // The site's options, for a machine with no trust connection to check the
            // site's tokens with (the users' "not before"; idn-link.md §L.4.8).
            "options": options.to_xml(),
        });
        let urls = self.public_urls();
        if !urls.is_empty() {
            v["urls"] = serde_json::json!(urls);
        }
        v
    }

    /// The site's options document as the one settings store keeps it (the authority keeps
    /// it there: §SM.5.4), its machines named as the authority names them (the document
    /// as the trust connection sends it); an empty one (said) when the store can't be read.
    fn site_options(&self) -> idn_open_protocol::trust::SiteOptions {
        let mut o = self.0.settings.options().unwrap_or_else(|e| {
            self.log(&format!("site manager: the site's options: {e}"));
            Default::default()
        });
        let devices = self.0.authority.devices();
        o.name_devices(|fp| {
            devices
                .iter()
                .find(|d| d.fingerprint == fp)
                .map(|d| d.name.clone())
        });
        o
    }

    /// The site's `remote.unattended` option for machine `fp` (its own over the site's);
    /// off unless set.
    pub(crate) fn remote_unattended_for(&self, fp: &str) -> bool {
        unattended(&self.site_options(), fp)
    }

    /// The site-wide `remote.unattended` (§SM.10.2): screen sessions start without asking
    /// the person at the machine. Off unless set.
    pub fn remote_unattended(&self) -> bool {
        unattended(&self.site_options(), "")
    }

    /// Sets the site-wide `remote.unattended` (a site option, kept in the one settings
    /// store by the authority: the LAN's machines get it with the options and their
    /// settings, the link's with their settings, sent to those connected now).
    pub async fn set_remote_unattended(&self, on: bool) -> io::Result<()> {
        sidecar::blocking(self, move |sm| {
            sm.0.authority.set_option(
                &idn_open_protocol::trust::OptionScope::Site,
                REMOTE_UNATTENDED,
                if on { "true" } else { "false" },
            )
        })
        .await?;
        self.push_site_settings().await;
        Ok(())
    }

    /// Sends every connected machine its settings now (a site-wide setting changed).
    pub(crate) async fn push_site_settings(&self) {
        self.push_settings(&Scope::Site).await;
    }

    /// Sends one connected machine its settings now (one of its own changed).
    pub(crate) async fn push_machine_settings(&self, fp: &str) {
        self.push_settings(&Scope::Machine(fp.to_owned())).await;
    }

    /// Sends the connected machines a scope applies to (a machine, a tag, or the site:
    /// every one) their settings now, [`PUSH_AT_ONCE`] at a time: each by the ways the one
    /// rule gives ([`crate::reach`], `Purpose::Settings`: its link, then its LAN trust
    /// connection), the next tried when one gives no answer, and kept owed when none
    /// does, to be sent when it is next reached ([`retry_settings`](Self::retry_settings);
    /// a lab check: a change "not taken now" on a link not yet declared dead never reached
    /// the machine). How it went to each, by fingerprint: `link`, `lan`, `pending` (owed)
    /// or `refused`.
    pub(crate) async fn push_settings(&self, scope: &Scope) -> BTreeMap<String, &'static str> {
        // (A record offline now gets its settings at its hello: nothing worked out.)
        let to: Vec<crate::reach::Reach> = self
            .reached()
            .into_iter()
            .filter(|r| r.in_scope(scope) && r.way_for(Purpose::Settings).is_some())
            .collect();
        // Owed from now (a delivery under way may have read them before this change).
        {
            let mut owed = self.0.settings_owed.lock_ok();
            for r in &to {
                owed.entry(r.fingerprint.clone()).or_default().wanted += 1;
            }
        }
        self.deliver_settings_to(to).await
    }

    /// Settings still owed (a change no way took, or one that may yet arrive late on a
    /// link) tried again every [`settings_retry`] for those machines reached now (a lab
    /// check). For the Site Manager's life.
    pub(super) async fn retry_settings(self) {
        loop {
            tokio::time::sleep(settings_retry()).await;
            if self.stopping() {
                return;
            }
            let owed: std::collections::HashSet<String> = self
                .0
                .settings_owed
                .lock_ok()
                .iter()
                .filter(|(_, o)| o.owed())
                .map(|(fp, _)| fp.clone())
                .collect();
            if owed.is_empty() {
                continue;
            }
            let to: Vec<crate::reach::Reach> = self
                .reached()
                .into_iter()
                .filter(|r| owed.contains(&r.fingerprint))
                .collect();
            if !to.is_empty() {
                self.deliver_settings_to(to).await;
            }
        }
    }

    /// Who is reached which way now: the one list (E9), the link's side from its live
    /// connections (a record's last word may be a second old), a Node silent on its trust
    /// connection for long not counted ([`crate::reach::node_reporting`]).
    fn reached(&self) -> Vec<crate::reach::Reach> {
        let online: std::collections::HashSet<String> =
            self.0.online.lock_ok().keys().cloned().collect();
        let seen: Vec<crate::reach::LinkSeen> = self
            .machines()
            .unwrap_or_default()
            .into_iter()
            .map(|m| crate::reach::LinkSeen {
                online: online.contains(&m.fingerprint),
                fingerprint: m.fingerprint,
                name: m.name,
                tags: m.tags,
                revoked: m.revoked,
            })
            .collect();
        let a = &self.0.authority;
        let mut reached = crate::reach::presence(
            &a.devices(),
            |fp| crate::reach::node_reporting(a, fp),
            &seen,
        );
        // A machine with no link record has the tags it was given on the LAN (§SM.4.5):
        // settings scoped to a tag reach it too.
        let lan = self.lan_tags();
        for r in reached.iter_mut().filter(|r| !r.held && r.tags.is_empty()) {
            if let Some(t) = lan.get(&r.fingerprint) {
                r.tags = t.clone();
            }
        }
        reached
    }

    /// [`deliver_settings`](Self::deliver_settings) to each of `to`, [`PUSH_AT_ONCE`] at a
    /// time, each on a thread of its own; how it went to each, by fingerprint.
    async fn deliver_settings_to(
        &self,
        to: Vec<crate::reach::Reach>,
    ) -> BTreeMap<String, &'static str> {
        use futures::StreamExt as _;
        futures::stream::iter(to)
            .map(|r| {
                let me = self.clone();
                async move {
                    let fp = r.fingerprint.clone();
                    let via = tokio::task::spawn_blocking(move || me.deliver_settings(&r))
                        .await
                        .unwrap_or("pending");
                    (fp, via)
                }
            })
            .buffer_unordered(PUSH_AT_ONCE)
            .collect::<BTreeMap<String, &'static str>>()
            .await
    }

    /// Delivers machine `r` its settings as they are now if it is owed them, by the ways
    /// [`Owed::ways`] gives ([`crate::reach::deliver`]), and keeps what it is still owed:
    /// `link` or `lan` (the way that took them), `refused`, or `pending` (no way took
    /// them: sent when it is next reached). One delivery a machine at a time, its
    /// settings read under it: the newest reach it last. Blocking (its link's try waited
    /// for on the runtime): on a thread outside the runtime's workers.
    fn deliver_settings(&self, r: &crate::reach::Reach) -> &'static str {
        let fp = r.fingerprint.as_str();
        let one = self
            .0
            .settings_one
            .lock_ok()
            .entry(fp.to_owned())
            .or_default()
            .clone();
        let _one = one.lock_ok();
        let link = self
            .0
            .online
            .lock_ok()
            .get(fp)
            .map(|(l, _, id)| (l.clone(), *id));
        let link_id = link.as_ref().map(|(_, id)| *id);
        let (n, ways, was) = {
            let mut all = self.0.settings_owed.lock_ok();
            let o = all.entry(fp.to_owned()).or_default();
            let ways = o.ways(r, link_id);
            (o.wanted, ways, o.clone())
        };
        if ways.is_empty() {
            return match was.via {
                _ if was.owed() => "pending",
                Some(w) => w.name(),
                None => "refused",
            };
        }
        // (Read after the count: a change after it is sent again by its own push.)
        let cfg = self.config_of(fp, &r.tags);
        let mut link_late = false;
        let (way, tried) = crate::reach::deliver(&ways, |w| match w {
            Way::Link => {
                let t = self.settings_on_link(link.as_ref().map(|(l, _)| l), &cfg);
                link_late |= matches!(t, Tried::NoAnswer { sent: true, .. });
                t
            }
            Way::Trust => self.settings_on_lan(fp, &cfg),
        });
        let say = {
            let mut all = self.0.settings_owed.lock_ok();
            let o = all.entry(fp.to_owned()).or_default();
            o.after(n, way, &tried, link_late, link_id);
            match &tried {
                Tried::NoAnswer { why, .. } => o.say(n, why),
                _ => true,
            }
        };
        let name = &r.name;
        match tried {
            Tried::Taken(()) => {
                if way == Some(Way::Trust) && ways.first() == Some(&Way::Link) {
                    self.log(&format!(
                        "site manager: settings to {name}: taken on the LAN (its link gave no \
                         answer)"
                    ));
                }
                way.map_or("pending", Way::name)
            }
            Tried::Refused(why) => {
                self.log(&format!(
                    "site manager: settings to {name}: refused ({why})"
                ));
                "refused"
            }
            Tried::NoAnswer { why, .. } => {
                if say {
                    self.log(&format!(
                        "site manager: settings to {name}: not taken now ({why}); kept, sent \
                         when it is next reached"
                    ));
                }
                "pending"
            }
        }
    }

    /// Settings `cfg` on the machine's link `link` (none: not on the link now), waiting up
    /// to [`PUSH_WAIT`] for its answer. Blocking (waited for on the runtime).
    fn settings_on_link(&self, link: Option<&Link>, cfg: &serde_json::Value) -> Tried<()> {
        let Some(link) = link else {
            return Tried::NoAnswer {
                why: "not on the link now".into(),
                sent: false,
            };
        };
        let body = serde_json::to_vec(cfg).unwrap_or_default();
        let it = Item::new(wire::OP_CONFIG, "idn.config", body);
        let r = self.0.rt.block_on(async {
            tokio::time::timeout(PUSH_WAIT, async {
                let (mut s, mut r) = link.open().await?;
                wire::write_item(&mut s, &it).await?;
                tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
                wire::read_answer(&mut r).await
            })
            .await
        });
        match r {
            Ok(Ok((wire::ST_OK, _))) => Tried::Taken(()),
            Ok(Ok((st, why))) => Tried::Refused(format!(
                "{st}: {}",
                crate::machine_ops::machine_refusal(&why)
            )),
            Ok(Err(e)) => crate::reach::no_answer(&e),
            Err(_) => Tried::NoAnswer {
                why: format!("the link gave no answer in {} s", PUSH_WAIT.as_secs()),
                sent: true,
            },
        }
    }

    /// Settings `cfg` on machine `fp`'s LAN trust connection (the value [`LAN_SETTINGS`],
    /// idn-node.md §N.45), waiting up to [`PUSH_WAIT`] for its answer. Blocking.
    fn settings_on_lan(&self, fp: &str, cfg: &serde_json::Value) -> Tried<()> {
        let text = lan_settings(cfg.clone()).to_string();
        match self
            .0
            .authority
            .set_node_lan(fp, &[(LAN_SETTINGS, text.as_str())], PUSH_WAIT)
        {
            Ok(reply) => lan_answer(&reply),
            Err(e) => crate::reach::no_answer(&e),
        }
    }
}

/// A Node's answer to its settings on the trust connection: taken; `not_running` (its
/// modules haven't started yet, the trust connection up before them) is no answer, so they
/// stay owed and are sent again; any other no is a refusal, with its reason.
fn lan_answer(reply: &idn_open_protocol::xml::Element) -> Tried<()> {
    if reply.attr("ok") == Some("true") {
        return Tried::Taken(());
    }
    let no = crate::machine_ops::node_refusal(reply, "the machine refused");
    if no.code == idn_common::code::Code::NotRunning {
        Tried::NoAnswer {
            why: no.text,
            sent: false,
        }
    } else {
        Tried::Refused(no.text)
    }
}

/// `remote.unattended` for machine `fp` in the options `o` (its own over the site's; `""`:
/// the site's); off unless set.
fn unattended(o: &idn_open_protocol::trust::SiteOptions, fp: &str) -> bool {
    o.for_device(fp).bool(REMOTE_UNATTENDED).unwrap_or(false)
}

/// The settings as the LAN trust connection carries them: what the link's `idn.config`
/// carries but the CRL, the options and the link's addresses (the trust connection has
/// its own: the CRL and options/1, and `link_urls`).
pub(crate) fn lan_settings(mut cfg: serde_json::Value) -> serde_json::Value {
    if let Some(o) = cfg.as_object_mut() {
        for k in ["crl", "options", "urls"] {
            o.remove(k);
        }
    }
    cfg
}

/// What a machine ignores in a pushed file `s`, as short texts for the caller (the
/// machine's own files alone may carry these).
fn pushed_warnings(s: &idn_link::config::Settings) -> Vec<String> {
    let mut warnings = Vec::new();
    for d in &s.modbus {
        for p in d.points.iter().filter(|p| p.writable) {
            warnings.push(format!(
                "{}/{}: writable is ignored here (only a machine's own files can allow writes)",
                d.name, p.name
            ));
        }
    }
    if s.mqtt.is_some() {
        warnings.push("[mqtt] is ignored here (it is set on the machine itself)".into());
    }
    // (idn-link.md §L.9.3: a pushed file can't open a machine's ports.)
    if s.streams.is_some() || !s.service.is_empty() || !s.forward.is_empty() {
        warnings.push(
            "[streams], [[service]] and [[forward]] are ignored here (set on the machine itself)"
                .into(),
        );
    }
    // (A query may run on a connection the machine's own files name; a pushed file can't
    // add one.)
    for c in s.sql.iter().flat_map(|q| &q.connection) {
        warnings.push(format!(
            "sql: connection '{}' in a pushed file is ignored; connections come from the machine's own settings",
            c.name
        ));
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pushed file's SQL connection is named in the answer as ignored; a file with
    /// none says nothing.
    #[test]
    fn a_pushed_sql_connection_is_warned_about() {
        let with: idn_link::config::Settings = toml::from_str(
            "[sql]\nenabled = true\n[[sql.connection]]\nname = \"plant\"\ndriver = \"x\"\n",
        )
        .unwrap();
        let w = pushed_warnings(&with);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].starts_with("sql: connection 'plant'"), "{w:?}");
        let without: idn_link::config::Settings =
            toml::from_str("[sql]\nenabled = true\n").unwrap();
        assert!(pushed_warnings(&without).is_empty());
    }

    /// One definition, two ways (E6): the LAN's settings are the link's, less what the
    /// trust connection carries itself.
    #[test]
    fn the_lan_is_pushed_the_links_settings() {
        let cfg = serde_json::json!({
            "crl": "AA==", "options": "<idn_site_options/>", "urls": ["idn://x:29206"],
            "modules": {"silo": "[[modbus]]"}, "remote_unattended": true,
        });
        assert_eq!(
            lan_settings(cfg),
            serde_json::json!({"modules": {"silo": "[[modbus]]"}, "remote_unattended": true})
        );
    }

    /// What a machine is owed (a lab check): a change is owed until a way takes it, the
    /// rule's ways tried; after a link try that went unanswered and the change taken the
    /// other way, the newest goes on that link alone, and that is forgotten once the link
    /// goes (a new link's hello carries the newest).
    #[test]
    fn settings_are_owed_until_taken() {
        use crate::reach::Reach;
        let both = Reach {
            fingerprint: "c".into(),
            trust: true,
            link: true,
            held: true,
            ..Default::default()
        };
        let took = Tried::Taken(());
        let none = Tried::NoAnswer {
            why: "no".into(),
            sent: true,
        };
        let mut o = Owed::default();
        assert!(!o.owed());
        assert!(o.ways(&both, Some(1)).is_empty());
        // A change: the link first, then the LAN.
        o.wanted += 1;
        assert!(o.owed());
        assert_eq!(o.ways(&both, Some(1)), [Way::Link, Way::Trust]);
        // No way took it: still owed.
        o.after(1, None, &none, true, Some(1));
        assert!(o.owed());
        assert_eq!(o.late_on, Some(1));
        // The LAN took it; the link's try may still arrive there, late.
        o.after(1, Some(Way::Trust), &took, true, Some(1));
        assert_eq!((o.taken, o.via), (1, Some(Way::Trust)));
        assert!(o.owed());
        assert_eq!(o.ways(&both, Some(1)), [Way::Link]);
        // The newest taken on that link: nothing owed.
        o.after(1, Some(Way::Link), &took, false, Some(1));
        assert!(!o.owed());
        // Settings read before a newer change: the newer still owed.
        o.wanted = 3;
        o.after(2, Some(Way::Link), &took, false, Some(1));
        assert!(o.owed());
        assert_eq!(o.taken, 2);
        // A link try unanswered, then the link gone: nothing left to send.
        o.after(3, Some(Way::Trust), &took, true, Some(1));
        assert!(o.owed());
        let lan_only = Reach {
            link: false,
            ..both.clone()
        };
        assert!(o.ways(&lan_only, None).is_empty());
        assert!(!o.owed());
    }

    /// Settings not taken are logged once for a change, and again for another reason.
    #[test]
    fn not_taken_is_said_once_for_each_reason() {
        let mut o = Owed::default();
        assert!(o.say(1, "no modules here"));
        assert!(!o.say(1, "no modules here"));
        assert!(!o.say(1, "no modules here"));
        assert!(o.say(1, "no answer in time"), "another reason");
        assert!(!o.say(1, "no answer in time"));
        assert!(o.say(2, "no answer in time"), "another change");
        assert!(!o.say(2, "no answer in time"));
    }

    /// A Node's answer on the LAN: its modules not running yet leaves the change owed, any
    /// other no is a refusal with its reason (not owed, and no way took it), yes is taken.
    #[test]
    fn a_no_on_the_lan_is_not_taken() {
        let answer = |ok: &str| {
            idn_open_protocol::xml::Element::new("idn_node_set_result").with_attr("ok", ok)
        };
        let no = |code: &str, why: &str| {
            lan_answer(
                &answer("false")
                    .with_attr("error", why)
                    .with_attr("code", code),
            )
        };
        let mut o = Owed {
            wanted: 1,
            ..Default::default()
        };

        let t = no("not_running", "no modules here");
        assert_eq!(
            t,
            Tried::NoAnswer {
                why: "no modules here".into(),
                sent: false
            }
        );
        o.after(1, None, &t, false, None);
        assert!(o.owed());

        let t = lan_answer(&answer("true"));
        assert_eq!(t, Tried::Taken(()));
        o.after(1, Some(Way::Trust), &t, false, None);
        assert_eq!((o.owed(), o.via), (false, Some(Way::Trust)));

        o.wanted = 2;
        let t = no("conflict", "another site");
        assert_eq!(t, Tried::Refused("another site".into()));
        o.after(2, Some(Way::Trust), &t, false, None);
        assert_eq!((o.owed(), o.via), (false, None));

        // No words, no code: refused all the same.
        assert_eq!(
            lan_answer(&answer("false")),
            Tried::Refused("the machine refused".into())
        );
    }
}
