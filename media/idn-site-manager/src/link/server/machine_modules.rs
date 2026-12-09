//! What the Site Manager pushes to machines (E6, idn-site-manager.md §SM.5.3): one
//! definition ([`SiteManager::config_for`]: the site's options, the module files by site,
//! tag and machine, unattended remote support, the CRL and the link's addresses), read
//! from the site's one settings store (`crate::site_settings`, §SM.5.4), and one push
//! ([`SiteManager::push_settings`]) that delivers it over whichever way each machine is
//! connected: its link (`idn.config`), else its LAN trust connection (`site_settings`,
//! idn-node.md §N.45).

use super::*;
use crate::site_settings::{Kind, Scope};

/// The site option for unattended remote support (§SM.10.2), `true` or `false`.
pub(crate) const REMOTE_UNATTENDED: &str = "remote.unattended";

/// Machines sent their settings at once (each waits up to [`PUSH_WAIT`] for its answer).
const PUSH_AT_ONCE: usize = 8;
/// How long a machine has to take its settings before it gets them at its next connection.
const PUSH_WAIT: Duration = Duration::from_secs(10);
/// The pushed value that carries the settings on the LAN trust connection.
pub(crate) const LAN_SETTINGS: &str = "site_settings";

impl SiteManager {
    /// The site's one settings store (§SM.5.4).
    pub fn settings(&self) -> &crate::site_settings::SiteSettings {
        &self.0.settings
    }

    /// Every stored module file: (scope, name, text), by scope then name; scope `site`,
    /// `machine:<fp>` or `tag:<key>=<value>`.
    pub fn module_files(&self) -> io::Result<Vec<(String, String, String)>> {
        let mut v: Vec<(String, String, String)> = self
            .0
            .settings
            .of_kind(Kind::Module)?
            .into_iter()
            .map(|e| (e.scope.text(), e.name, e.value))
            .collect();
        v.sort();
        Ok(v)
    }

    /// Checks and stores a module file for `scope` (`site`, `machine:<fp>` or
    /// `tag:<k>=<v>`), then sends the machines it applies to their new settings. Refused:
    /// a file that isn't valid, or names actions (only a machine's own files may).
    pub async fn put_module(&self, scope: &str, name: &str, text: &str) -> io::Result<Vec<String>> {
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
            return Err(invalid(
                "actions can only be set in a machine's own files".into(),
            ));
        }
        let mut warnings = Vec::new();
        for d in &parsed.modbus {
            for p in d.points.iter().filter(|p| p.writable) {
                warnings.push(format!(
                    "{}/{}: writable is ignored here (only a machine's own files can allow writes)",
                    d.name, p.name
                ));
            }
        }
        if parsed.mqtt.is_some() {
            warnings.push("[mqtt] is ignored here (it is set on the machine itself)".into());
        }
        // (idn-link.md §L.9.3: a pushed file can't open a machine's ports.)
        if parsed.streams.is_some() || !parsed.service.is_empty() || !parsed.forward.is_empty() {
            warnings.push(
                "[streams], [[service]] and [[forward]] are ignored here (set on the machine itself)"
                    .into(),
            );
        }
        self.0.settings.put(Kind::Module, &scope, name, text)?;
        self.push_settings(&scope).await;
        Ok(warnings)
    }

    /// Removes the module file `name` of `scope`; whether there was one (and the machines
    /// it applied to sent their settings).
    pub async fn remove_module(&self, scope: &str, name: &str) -> io::Result<bool> {
        let Some(scope) = Scope::parse(scope).filter(|s| Kind::Module.takes(s)) else {
            return Ok(false);
        };
        let gone = self.0.settings.remove(Kind::Module, &scope, name)?;
        if gone {
            self.push_settings(&scope).await;
        }
        Ok(gone)
    }

    /// The module files for machine `fp` with `tags`: the site's, its tags', its own (the
    /// most specific wins a name; `crate::site_settings`).
    fn modules_of(&self, fp: &str, tags: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        self.0.settings.modules_for(fp, tags)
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
            idn_open_protocol::log::log(&format!("site manager: the site's options: {e}"));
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
        self.0.authority.set_option(
            &idn_open_protocol::trust::OptionScope::Site,
            REMOTE_UNATTENDED,
            if on { "true" } else { "false" },
        )?;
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
    /// every one) their settings now, each the way the one rule says
    /// ([`crate::reach`], `Purpose::Settings`): its link, else its LAN trust connection
    /// ([`push_lan`](Self::push_lan)); [`PUSH_AT_ONCE`] at a time (one by one, a site of
    /// slow or dying links waited 10 s for each in turn).
    pub(crate) async fn push_settings(&self, scope: &Scope) {
        use crate::reach::{LinkSeen, Purpose, Way};
        use futures::StreamExt as _;
        // Who is reached which way now: the one list (E9), the link's side from its live
        // connections (a record's last word may be a second old).
        let online: std::collections::HashSet<String> =
            self.0.online.lock_ok().keys().cloned().collect();
        let seen: Vec<LinkSeen> = self
            .machines()
            .unwrap_or_default()
            .into_iter()
            .map(|m| LinkSeen {
                online: online.contains(&m.fingerprint),
                fingerprint: m.fingerprint,
                name: m.name,
                tags: m.tags,
                revoked: m.revoked,
            })
            .collect();
        let a = &self.0.authority;
        let reached = crate::reach::presence(&a.devices(), |fp| a.node_online(fp), &seen);
        let mut lan: Vec<(String, serde_json::Value)> = Vec::new();
        let mut pushes = Vec::new();
        for r in reached.iter().filter(|r| r.in_scope(scope)) {
            // (A record offline now gets its settings at its hello: nothing worked out.)
            let Some(way) = r.way_for(Purpose::Settings) else {
                continue;
            };
            let cfg = self.config_of(&r.fingerprint, &r.tags);
            match way {
                Way::Trust => lan.push((r.fingerprint.clone(), lan_settings(cfg))),
                Way::Link => {
                    let link = self
                        .0
                        .online
                        .lock_ok()
                        .get(&r.fingerprint)
                        .map(|(l, _, _)| l.clone());
                    if let Some(link) = link {
                        let body = serde_json::to_vec(&cfg).unwrap_or_default();
                        let it = Item::new(wire::OP_CONFIG, "idn.config", body);
                        pushes.push((r.name.clone(), link, it));
                    }
                }
            }
        }
        if !lan.is_empty() {
            let me = self.clone();
            let _ = tokio::task::spawn_blocking(move || me.push_lan(lan)).await;
        }
        futures::stream::iter(pushes)
            .for_each_concurrent(PUSH_AT_ONCE, |(name, link, it)| async move {
                let r = tokio::time::timeout(PUSH_WAIT, async {
                    let (mut s, mut r) = link.open().await?;
                    wire::write_item(&mut s, &it).await?;
                    tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
                    wire::read_answer(&mut r).await
                })
                .await;
                if !matches!(r, Ok(Ok((wire::ST_OK, _)))) {
                    // It gets them at its next connection.
                    idn_open_protocol::log::log(&format!(
                        "site manager: settings to {name}: not taken now"
                    ));
                }
            })
            .await;
    }

    /// Sends machines on the LAN their settings over their trust connection (the value
    /// [`LAN_SETTINGS`], idn-node.md §N.45), [`PUSH_AT_ONCE`] at a time, each waiting up
    /// to [`PUSH_WAIT`]; one that doesn't take them now gets them when it next connects.
    fn push_lan(&self, to: Vec<(String, serde_json::Value)>) {
        for chunk in to.chunks(PUSH_AT_ONCE) {
            std::thread::scope(|s| {
                for (fp, cfg) in chunk {
                    let a = &self.0.authority;
                    s.spawn(move || {
                        let text = cfg.to_string();
                        if let Err(e) = a.set_node(fp, &[(LAN_SETTINGS, text.as_str())], PUSH_WAIT)
                        {
                            idn_open_protocol::log::log(&format!(
                                "site manager: settings to {} on the LAN: not taken now ({e})",
                                fp.get(..16).unwrap_or(fp)
                            ));
                        }
                    });
                }
            });
        }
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
