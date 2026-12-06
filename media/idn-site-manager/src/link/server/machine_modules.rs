//! Modules and settings for the machines: kept, removed, given to each by scope, and
//! pushed to the connected ones.

use super::*;

/// The site option for unattended remote support (§SM.10.2), `true` or `false`.
pub(crate) const REMOTE_UNATTENDED: &str = "remote.unattended";

/// Machines sent their settings at once (each waits up to [`PUSH_WAIT`] for its answer).
const PUSH_AT_ONCE: usize = 8;
/// How long a machine has to take its settings before it gets them at its next connection.
const PUSH_WAIT: Duration = Duration::from_secs(10);

impl SiteManager {
    /// Every stored module file: (scope, name, text); scope `machine:<fp>` or
    /// `tag:<key>=<value>`.
    pub fn module_files(&self) -> io::Result<Vec<(String, String, String)>> {
        let mut v = Vec::new();
        self.0.store.read(|r| {
            r.scan(MODULES, .., false, |k, val| {
                if let Some((scope, name)) = k.rsplit_once(':') {
                    v.push((scope.to_owned(), name.to_owned(), val));
                }
                Ok(true)
            })
        })?;
        Ok(v)
    }

    /// Checks and stores a module file for `scope` (`machine:<fp>` or `tag:<k>=<v>`),
    /// then sends the machines it applies to their new settings. Refused: a file that
    /// isn't valid, or names actions (only a machine's own files may).
    pub async fn put_module(&self, scope: &str, name: &str, text: &str) -> io::Result<Vec<String>> {
        let invalid = |m: String| idn_common::err::invalid_input(m);
        if !(scope.starts_with("machine:") || scope.starts_with("tag:") && scope.contains('='))
            || name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
        {
            return Err(invalid(
                "scope: machine:<fingerprint> or tag:<key>=<value>; name: letters, digits, - and _"
                    .into(),
            ));
        }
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
        let key = format!("{scope}:{name}");
        self.0.store.write(|w| w.insert(MODULES, key.as_str(), text))?;
        self.push_settings(scope).await;
        Ok(warnings)
    }

    pub async fn remove_module(&self, scope: &str, name: &str) -> io::Result<bool> {
        let key = format!("{scope}:{name}");
        let gone = self
            .0
            .store
            .write(|w| Ok(w.remove(MODULES, key.as_str())?.is_some()))?;
        if gone {
            self.push_settings(scope).await;
        }
        Ok(gone)
    }

    /// The module files for a machine: those of its tags, then its own (a name of its
    /// own wins).
    pub fn modules_for(&self, m: &Machine) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let files = self.module_files().unwrap_or_default();
        for (scope, name, text) in &files {
            if let Some(tag) = scope.strip_prefix("tag:")
                && let Some((k, v)) = tag.split_once('=')
                && m.tags.get(k).is_some_and(|x| x == v)
            {
                out.insert(name.clone(), text.clone());
            }
        }
        for (scope, name, text) in &files {
            if scope.strip_prefix("machine:") == Some(m.fingerprint.as_str()) {
                out.insert(name.clone(), text.clone());
            }
        }
        out
    }

    /// What a machine is told at hello and on a change: the CRL, its modules and the
    /// link's addresses now (idn-link.md §L.4.5; absent when none are set).
    pub(super) fn config_for(&self, m: &Machine) -> serde_json::Value {
        let mut v = serde_json::json!({
            "crl": b64(self.0.authority.crl_der()),
            "modules": self.modules_for(m),
            // The site's unattended remote support (§SM.10.2); absent or false: the
            // machine asks the person there before a screen session.
            "remote_unattended": self.remote_unattended_for(&m.fingerprint),
        });
        let urls = self.public_urls();
        if !urls.is_empty() {
            v["urls"] = serde_json::json!(urls);
        }
        v
    }

    /// The site's `remote.unattended` option for machine `fp` (its own over the site's);
    /// off unless set.
    pub(crate) fn remote_unattended_for(&self, fp: &str) -> bool {
        self.0
            .authority
            .options()
            .for_device(fp)
            .bool(REMOTE_UNATTENDED)
            .unwrap_or(false)
    }

    /// Each machine linked now with its own `remote.unattended` (the machine's, else the
    /// site's), from one look at the site's options.
    pub(crate) fn remote_unattended_online(&self) -> HashMap<String, bool> {
        let fps: Vec<String> = self.0.online.lock_ok().keys().cloned().collect();
        let opts = self.0.authority.options();
        fps.into_iter()
            .map(|fp| {
                let on = opts.for_device(&fp).bool(REMOTE_UNATTENDED).unwrap_or(false);
                (fp, on)
            })
            .collect()
    }

    /// The site-wide `remote.unattended` (§SM.10.2): screen sessions start without asking
    /// the person at the machine. Off unless set.
    pub fn remote_unattended(&self) -> bool {
        self.0
            .authority
            .options()
            .for_device("")
            .bool(REMOTE_UNATTENDED)
            .unwrap_or(false)
    }

    /// Sets the site-wide `remote.unattended` (a site option: the LAN's machines get it
    /// with the options, the link's with their settings, sent to those connected now).
    pub async fn set_remote_unattended(&self, on: bool) -> io::Result<()> {
        self.0.authority.set_option(
            &idn_open_protocol::trust::OptionScope::Site,
            REMOTE_UNATTENDED,
            if on { "true" } else { "false" },
        )?;
        self.files_changed();
        self.push_site_settings().await;
        Ok(())
    }

    /// Sends every connected machine its settings now (a site-wide setting changed).
    pub(crate) async fn push_site_settings(&self) {
        self.push_settings("site").await;
    }

    /// Sends one connected machine its settings now (one of its own changed).
    pub(crate) async fn push_machine_settings(&self, fp: &str) {
        self.push_settings(&format!("machine:{fp}")).await;
    }

    /// Sends the connected machines a scope applies to (`machine:<fp>`, `tag:<k>=<v>`, or
    /// `site`: every one) their settings now, [`PUSH_AT_ONCE`] at a time (one by one, a
    /// site of slow or dying links waited 10 s for each in turn).
    pub(super) async fn push_settings(&self, scope: &str) {
        use futures::StreamExt as _;
        let machines = self.machines().unwrap_or_default();
        let mut pushes = Vec::new();
        for m in machines.into_iter().filter(|m| m.online.is_some()) {
            let applies = match scope.split_once(':') {
                Some(("machine", fp)) => fp == m.fingerprint,
                Some(("tag", kv)) => kv
                    .split_once('=')
                    .is_some_and(|(k, v)| m.tags.get(k).is_some_and(|x| x == v)),
                _ => scope == "site",
            };
            if !applies {
                continue;
            }
            let Some(link) = self
                .0
                .online
                .lock_ok()
                .get(&m.fingerprint)
                .map(|(l, _, _)| l.clone())
            else {
                continue;
            };
            let it = Item::new(
                wire::OP_CONFIG,
                "idn.config",
                serde_json::to_vec(&self.config_for(&m)).unwrap_or_default(),
            );
            pushes.push((m.name, link, it));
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
}
