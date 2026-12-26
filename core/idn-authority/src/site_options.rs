//! The site's options document (§E.20): set, removed, kept (where the authority's
//! [`OptionsStore`](idn_open_protocol::trust::OptionsStore) keeps it) and pushed to every connected
//! device.

use super::*;

impl Authority {
    /// The site's options document (§E.20).
    pub fn options(&self) -> idn_open_protocol::trust::options::SiteOptions {
        self.0.options.lock_ok().options.clone()
    }

    /// Sets an option (site-wide, or for a device, output or input), saves the document
    /// and pushes it to every connected device. Returns the new version.
    pub fn set_option(
        &self,
        scope: &idn_open_protocol::trust::options::OptionScope,
        key: &str,
        value: &str,
    ) -> io::Result<u64> {
        self.change_options(scope, |o, name| o.set(scope, key, value, name))
    }

    /// Removes an option; see [`set_option`](Authority::set_option).
    pub fn unset_option(
        &self,
        scope: &idn_open_protocol::trust::options::OptionScope,
        key: &str,
    ) -> io::Result<u64> {
        self.change_options(scope, |o, _| Ok(o.unset(scope, key)))
    }

    /// Keeps the site's options in `store` from now on (an application's store, opened
    /// after the authority was). The document there is taken when it is at least as new
    /// as the one held (by version); else, the store having none or an older one, the one
    /// held is saved there. Then pushed to the connected devices when it changed.
    pub fn keep_options_in(
        &self,
        store: Arc<dyn idn_open_protocol::trust::options::OptionsStore>,
    ) -> io::Result<()> {
        // Read, and its devices named, before the options' lock: a slow store doesn't hold
        // up those reading the options, and the devices' lists are locked before the
        // options, never after. (Nothing else writes to `store` yet: what is read stays so.)
        let mut kept = store.load()?;
        if let Some(doc) = &mut kept {
            doc.name_devices(|fp| self.device_name(fp));
        }
        let pushed = {
            // (Its version against the document held now, which may have changed meanwhile.)
            let mut st = self.0.options.lock_ok();
            let changed = match kept {
                Some(doc) if doc.version >= st.options.version => {
                    let changed = doc != st.options;
                    st.options = doc;
                    changed
                }
                _ => {
                    store.save(&st.options)?;
                    false
                }
            };
            st.options_store = store;
            changed.then(|| {
                (
                    st.options.to_xml(),
                    self.0.sessions.lock_ok().online.clone(),
                )
            })
        };
        if let Some((xml, online)) = pushed {
            send_to_all(&online, &xml);
        }
        Ok(())
    }

    /// A device's name for the operator, from its newest certificate.
    fn device_name(&self, fp: &str) -> Option<String> {
        self.0
            .lists
            .lock_ok()
            .devices
            .iter()
            .rev()
            .find(|r| r.info.fingerprint == fp)
            .map(|r| display_name(&r.info.name))
    }

    pub(super) fn change_options(
        &self,
        scope: &idn_open_protocol::trust::options::OptionScope,
        f: impl FnOnce(&mut idn_open_protocol::trust::options::SiteOptions, &str) -> io::Result<u64>,
    ) -> io::Result<u64> {
        let (version, xml, online) = {
            // The device's name beside a device scope, for the operator: its newest
            // certificate's, as everywhere else (was its oldest).
            let name = match scope {
                idn_open_protocol::trust::options::OptionScope::Device(fp) => {
                    self.device_name(fp).unwrap_or_default()
                }
                _ => String::new(),
            };
            let mut st = self.0.options.lock_ok();
            let mut o = st.options.clone();
            let version = f(&mut o, &name)?;
            // Kept first (whole or not at all: a cut-off file stopped the authority's next
            // start), then taken and pushed: a change the store refused is no change.
            st.options_store.save(&o)?;
            st.options = o;
            (
                version,
                st.options.to_xml(),
                self.0.sessions.lock_ok().online.clone(),
            )
        };
        // Pushed after releasing the lock, like the CRL.
        send_to_all(&online, &xml);
        Ok(version)
    }
}
