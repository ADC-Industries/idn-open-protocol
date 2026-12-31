//! The Site Manager's settings for this machine (idn-node.md §N.44, §N.45): handed to
//! whoever wants them, one hand-over at a time; its addresses and revocation list kept in
//! the site's slot (idn-link.md §L.4.5).

use super::*;
use idn_common::code::{Code, Refusal};

impl LinkClient {
    /// Called with the Site Manager's settings for this machine whenever they change, and
    /// now with the latest, if any (before this returns).
    pub fn set_on_config(&self, f: impl Fn(&serde_json::Value) + Send + Sync + 'static) {
        let f: OnConfig = Arc::new(f);
        // Set before the latest are read, and both under `one`: settings that come
        // meanwhile are handed over after these. (Set last, those that came during the
        // call found nobody to hand them to, until the next change.)
        let _one = self.0.config.one.lock_ok();
        *self.0.config.on_config.lock_ok() = Some(f.clone());
        let now = self.0.config.now.lock_ok().clone();
        if !now.is_null() {
            f(&now);
        }
    }

    /// Settings the active site's Site Manager pushed another way (the machine's LAN
    /// trust connection: `site_settings`, idn-node.md §N.45): the same settings as its
    /// link's (`modules`, `remote_unattended`; no revocation list, addresses or options:
    /// the trust connection carries those itself), handed to whoever wants them on a
    /// change, as the link's are. `{}`: the site's are gone (the machine left it).
    pub fn take_settings(&self, settings: serde_json::Value) {
        let changed = {
            let mut c = self.0.config.now.lock_ok();
            let changed = *c != settings;
            *c = settings;
            changed
        };
        if changed {
            self.hand_over_config();
        }
    }

    /// Hands the latest settings to `on_config`, if set.
    fn hand_over_config(&self) {
        if self.0.config.on_config.lock_ok().is_none() {
            return;
        }
        // On a thread of its own, the latest settings, one at a time: a reload restarts
        // modules and waits for the outbox's disk, and ran on one of the link's two
        // runtime threads.
        let (me, client) = (self.0.clone(), self.clone());
        crate::blocking::detached(
            "handing over the site's settings",
            move || client.stopped(),
            move || {
                let _one = me.config.one.lock_ok();
                let Some(f) = me.config.on_config.lock_ok().clone() else {
                    return;
                };
                let latest = me.config.now.lock_ok().clone();
                f(&latest);
            },
        );
    }

    /// The Site Manager's latest settings for this machine.
    pub fn site_config(&self) -> serde_json::Value {
        self.0.config.now.lock_ok().clone()
    }

    /// What the site's tokens are checked with, as its link last said (the CA, the site,
    /// this machine, the site's options): for a machine with no trust connection to the
    /// site, e.g. one joined by token from elsewhere. `None` until the first settings come.
    pub fn site_keys(&self) -> Option<idn_web::SiteKeys> {
        self.0.config.keys.lock_ok().clone()
    }

    /// The settings `site` pushed (at its hello: `hello`, or later on its link). Dropped when `site`
    /// is no longer the active site's link: a stream task of the last site's link can end
    /// after a switch, and its settings and revocation list aren't the new site's. (The
    /// check and the write under the site's lock: a switch clears the settings in the same
    /// take of it that changes the site, so settings written before it are cleared and
    /// those after it are the new site's.) An error says why nothing was taken: `conflict`
    /// for another site's, `bad_request` for what doesn't read.
    pub(super) fn apply_config(
        &self,
        cfg: &[u8],
        creds: &Arc<DeviceCreds>,
        site: &LinkSite,
        hello: bool,
    ) -> Result<(), Refusal> {
        let v: serde_json::Value = serde_json::from_slice(cfg)
            .map_err(|e| Code::BadRequest.why(format!("the settings don't read: {e}")))?;
        // The settings (all but the revocation list and the addresses) to whoever wants
        // them, on a change.
        let mut settings = v.clone();
        let mut options = None;
        if let Some(o) = settings.as_object_mut() {
            o.remove("crl");
            o.remove("urls");
            options = o.remove("options");
        }
        let keys = options
            .as_ref()
            .and_then(|o| o.as_str())
            .and_then(SiteOptions::from_xml)
            .inspect(SiteOptions::warn_unknown)
            .and_then(|o| site_keys(creds, o));
        let changed = {
            let cur = self.0.site.now.lock_ok();
            if !cur.as_ref().is_some_and(|s| s.same_link(site)) {
                return Err(Code::Conflict.why("this machine's active site changed: not applied"));
            }
            // The site's options: never back to an older version than held on one link
            // (a late push); a hello's are the Site Manager's as it is now, whatever
            // their version (one restored from a backup counts from where it was).
            if let Some(k) = keys {
                let mut held = self.0.config.keys.lock_ok();
                if hello
                    || held
                        .as_ref()
                        .is_none_or(|h| h.site != k.site || h.options.version <= k.options.version)
                {
                    *held = Some(k);
                }
            }
            let mut c = self.0.config.now.lock_ok();
            let changed = *c != settings;
            *c = settings.clone();
            changed
        };
        if changed {
            self.hand_over_config();
        }
        // The Site Manager's addresses now (idn-link.md §L.4.5): kept in the site's slot
        // for the next connections (the 2 s look at the site takes them up), so a machine
        // taken elsewhere reaches it at its new address.
        // (With the address this link was reached at kept last when the list lacks it: a
        // list that doesn't reach it from here can't take away the one that does.)
        let url_now = self.0.site.url_now.lock_ok().clone();
        if let Some(urls) = v
            .get("urls")
            .and_then(link_urls)
            .map(|u| merged_urls(u, url_now.as_deref()))
            && urls != site.urls
            && self.still_site(site)
        {
            // Off the runtime's threads (it waits for the Node's settings lock and the
            // disk); the latest list only, if several come before one is kept.
            *self.0.site.urls_to_keep.lock_ok() = Some((site.slot.clone(), urls));
            let (me, client) = (self.0.clone(), self.clone());
            // (Not awaited: it finishes on its own.)
            crate::blocking::detached(
                "keeping the site's addresses",
                move || client.stopped(),
                move || {
                    let _rt = runtime().enter();
                    let _one = me.site.urls_keeping.lock_ok();
                    let latest = me.site.urls_to_keep.lock_ok().take();
                    if let Some((slot, urls)) = latest {
                        me.sites.keep_urls(&slot, &urls);
                    }
                },
            );
        }
        // A newer revocation list: kept in the site's slot for the next connections, with
        // what the ones before it name beside it.
        if let Some(crl) = v
            .get("crl")
            .and_then(|c| c.as_str())
            .filter(|c| !c.is_empty())
            && let Ok(der) = unb64(crl)
            && let Ok(Some(crl)) = creds.anchor.accept_crl(&der)
        {
            let der = crl.der;
            let slot = {
                let mut cur = self.0.site.now.lock_ok();
                cur.as_mut().filter(|s| s.same_link(site)).map(|s| {
                    s.crl = der.clone();
                    s.slot.clone()
                })
            };
            if let Some(slot) = slot {
                // Off the runtime's threads as the addresses are (it writes to disk and
                // takes the Node's settings and member locks); one at a time, each keeping
                // the newest list held then, so an older one can't land last.
                let (me, client) = (self.0.clone(), self.clone());
                // (Not awaited: it finishes on its own.)
                crate::blocking::detached(
                    "keeping the site's revocation list",
                    move || client.stopped(),
                    move || {
                        let _rt = runtime().enter();
                        let _one = me.site.crl_keeping.lock_ok();
                        let der = me
                            .site
                            .now
                            .lock_ok()
                            .as_ref()
                            .filter(|s| s.slot == slot)
                            .map(|s| s.crl.clone())
                            .unwrap_or(der);
                        me.sites.keep_crl(&slot, &der);
                    },
                );
            }
        }
        Ok(())
    }
}

/// The most addresses taken from a Site Manager's hello.
const MAX_URLS: usize = 16;

/// A hello's `urls` (idn-link.md §L.4.5) when they are a usable list: 1 to [`MAX_URLS`]
/// `idn://`, `wss://` or `ws://` addresses ([`crate::transport::check_url`]). Anything
/// else: `None` (the addresses kept as they are).
fn link_urls(v: &serde_json::Value) -> Option<Vec<String>> {
    let a = v.as_array()?;
    if a.is_empty() || a.len() > MAX_URLS {
        return None;
    }
    a.iter()
        .map(|u| {
            let u = u.as_str()?.trim();
            crate::transport::check_url(u).ok()?;
            Some(u.to_owned())
        })
        .collect()
}

/// The Site Manager's new list `urls`, with `now` (the address the link in use was
/// reached at) last when the list lacks it, [`MAX_URLS`] at most (the list's own cut to
/// make room).
fn merged_urls(mut urls: Vec<String>, now: Option<&str>) -> Vec<String> {
    if let Some(n) = now
        && !urls.iter().any(|u| u == n)
    {
        urls.truncate(MAX_URLS - 1);
        urls.push(n.to_owned());
    }
    urls
}

/// The keys a site's tokens are checked with here: the CA and site from the link's
/// credentials, `options` as the site sent them.
fn site_keys(creds: &DeviceCreds, options: SiteOptions) -> Option<idn_web::SiteKeys> {
    idn_web::SiteKeys::from_creds(&creds.anchor, creds.key.fingerprint(), Arc::new(options))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_in_use_is_kept_beside_a_new_list() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(merged_urls(v(&["wss://new/l"]), None), v(&["wss://new/l"]));
        assert_eq!(
            merged_urls(v(&["wss://new/l"]), Some("wss://new/l")),
            v(&["wss://new/l"])
        );
        assert_eq!(
            merged_urls(
                v(&["idn://new:1", "wss://new/l"]),
                Some("ws://10.0.0.2:8080/l")
            ),
            v(&["idn://new:1", "wss://new/l", "ws://10.0.0.2:8080/l"])
        );
        let full: Vec<String> = (0..MAX_URLS).map(|i| format!("wss://h{i}/l")).collect();
        let m = merged_urls(full.clone(), Some("wss://old/l"));
        assert_eq!(m.len(), MAX_URLS);
        assert_eq!(m[..MAX_URLS - 1], full[..MAX_URLS - 1]);
        assert_eq!(m[MAX_URLS - 1], "wss://old/l");
    }

    #[test]
    fn a_hellos_addresses_are_taken_only_when_usable() {
        use serde_json::json;
        assert_eq!(
            link_urls(&json!([
                "idn://sm.example.org:29201",
                "wss://sm.example.org/link"
            ])),
            Some(vec![
                "idn://sm.example.org:29201".to_owned(),
                "wss://sm.example.org/link".to_owned()
            ])
        );
        assert_eq!(link_urls(&json!([])), None);
        assert_eq!(link_urls(&json!("idn://a:1")), None);
        assert_eq!(link_urls(&json!(["https://a"])), None);
        assert_eq!(link_urls(&json!(["idn://"])), None);
        assert_eq!(link_urls(&json!(["idn://:29201"])), None);
        assert_eq!(link_urls(&json!(["idn://a b"])), None);
        assert_eq!(link_urls(&json!(["idn://a", 5])), None);
        let many = |n| json!(vec!["idn://a:1"; n]);
        assert!(link_urls(&many(MAX_URLS)).is_some());
        assert_eq!(link_urls(&many(MAX_URLS + 1)), None);
        let long = format!("wss://{}", "a".repeat(crate::transport::MAX_URL_LEN));
        assert_eq!(link_urls(&json!([long])), None);
    }
}
