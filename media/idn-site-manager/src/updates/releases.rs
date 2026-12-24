//! The releases kept: uploads, carriers' keys, pieces for machines, and the pins.

use super::*;

impl Updates {
    /// The releases kept: built once, and again when the carriers' keys file changes
    /// (it was read again at every call).
    pub(crate) fn store(&self) -> release::Store {
        let keys_at = std::fs::metadata(self.dir.join(release::CARRIER_KEYS))
            .and_then(|m| m.modified())
            .ok();
        let mut kept = self.releases.lock_ok();
        if let Some((at, s)) = kept.as_ref()
            && *at == keys_at
        {
            return s.clone();
        }
        let s = release_store(&self.dir);
        *kept = Some((keys_at, s.clone()));
        s
    }

    /// `product`'s `version`, opened (checked).
    pub(crate) fn open(&self, product: &str, version: &str) -> io::Result<Release> {
        self.store().open(product, version)
    }

    // ---- releases

    /// The releases kept, by product, newest version first: `[{version, notes, created,
    /// product, track, platforms: [{platform, name, size}], size}]`.
    pub fn releases(&self) -> Vec<Value> {
        self.store()
            .list()
            .into_iter()
            .map(|r| {
                let m = r.manifest;
                json!({
                    "version": m.version, "notes": m.notes, "created": m.created,
                    "product": m.product, "track": m.track,
                    "platforms": m.packages.iter().map(|p| json!({
                        "platform": p.platform, "name": p.name, "size": p.size,
                    })).collect::<Vec<_>>(),
                    "size": m.packages.iter().map(|p| p.size).sum::<u64>(),
                })
            })
            .collect()
    }

    /// Takes a release file (uploaded to `path`): kept if it is signed by IDN's key or its
    /// product's carrier key (else removed, `InvalidInput` with why). Its manifest.
    pub fn add_release(&self, path: &Path, by: &str) -> io::Result<Value> {
        let m = self.store().add(path);
        // Kept or refused (and removed), the folder's files changed.
        self.changed();
        self.kept(m?, by)
    }

    /// A piece of an upload in pieces (the LAN API's), at `offset` (0 starts it again).
    pub fn upload_piece(&self, offset: u64, body: &[u8]) -> io::Result<()> {
        self.store().upload_piece(offset, body)
    }

    /// The upload in pieces whole: checked and kept as [`add_release`](Self::add_release)
    /// keeps a file. Its manifest.
    pub fn upload_done(&self, by: &str) -> io::Result<Value> {
        let m = self.store().upload_done();
        self.changed();
        self.kept(m?, by)
    }

    pub(super) fn kept(&self, m: release::Manifest, by: &str) -> io::Result<Value> {
        self.audit(
            by,
            "",
            "release.add",
            json!({ "version": m.version, "product": m.product }),
        );
        Ok(m.to_json())
    }

    /// Removes `product`'s `version`; `false`: none kept. Refused (`InvalidInput`) while a
    /// staged rollout of it waits to send it to the rest, or sends it to them.
    pub fn remove_release(&self, product: &str, version: &str, by: &str) -> io::Result<bool> {
        let rolling = self
            .job
            .lock_ok()
            .as_ref()
            .is_some_and(|j| j.under_way() && j.product == product && j.version == version);
        if rolling {
            return Err(Code::Busy.io_as(
                io::ErrorKind::InvalidInput,
                "a staged rollout of this release is under way: stop it first",
            ));
        }
        let gone = self.store().remove(product, version)?;
        if gone {
            self.changed();
            self.audit(
                by,
                "",
                "release.remove",
                json!({ "product": product, "version": version }),
            );
        }
        Ok(gone)
    }

    /// The carrying applications' release keys set here, each with the product it signs
    /// for: `(product, hex key)`, besides IDN's own and `IDN_RELEASE_KEYS`.
    pub fn release_keys(&self) -> io::Result<Vec<(String, String)>> {
        Ok(release::read_carrier_keys(&self.dir)?
            .iter()
            .map(|(p, k)| (p.clone(), idn_common::hex::hex(k)))
            .collect())
    }

    /// Sets the carrying applications' release keys (`(product, hex public key)`: each key
    /// signs that product's releases only; none: only IDN's and the environment's),
    /// audited. A product or key that isn't one is refused (`InvalidInput`), none changed.
    pub fn set_release_keys(&self, keys: &[(String, String)], by: &str) -> io::Result<()> {
        let parsed = keys
            .iter()
            .map(|(p, k)| {
                if !release::valid_product(p) {
                    return Err(invalid(format!("product {p:?}: 1 to 40 of a-z, 0-9 and -")));
                }
                let k = release::parse_key(k).ok_or_else(|| {
                    invalid(format!(
                        "{k:?} isn't a release key's public half (64 hex digits)"
                    ))
                })?;
                Ok((p.clone(), k))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let was = self.release_keys().unwrap_or_default();
        release::write_carrier_keys(&self.dir, &parsed)?;
        // (The release store built again with them, whatever the file's time says.)
        *self.releases.lock_ok() = None;
        self.changed();
        let now = self.release_keys().unwrap_or_default();
        self.audit(by, "", "release.keys", json!({ "from": was, "to": now }));
        Ok(())
    }

    /// The newest release (by version) kept for `product` that a machine on `track` may
    /// take (§N.42), its version.
    pub fn newest_for(&self, product: &str, track: &str) -> Option<String> {
        self.store()
            .newest_for(product, track)
            .map(|r| r.manifest.version)
    }

    // ---- the LAN's pieces

    /// A piece of `product`'s `version` `platform` package for a LAN machine with an
    /// update's token (one rollout's, for that release only).
    pub(crate) fn piece(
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

    /// A token for the pieces of `product`'s `version`, for [`TOKEN_FOR`].
    pub(super) fn new_token(&self, product: &str, version: &str) -> String {
        let token = idn_open_protocol::random::token_hex(16);
        let now = Instant::now();
        let mut tokens = self.tokens.lock_ok();
        // Those past their day dropped: one is made for every rollout and offer.
        tokens.retain(|_, (_, _, until)| *until > now);
        tokens.insert(
            token.clone(),
            (product.to_owned(), version.to_owned(), now + TOKEN_FOR),
        );
        token
    }

    // ---- pins

    /// The pinned machines, from the site's store; an error when they can't be read there,
    /// or when the file a Site Manager from before kept them in is still there and can't
    /// be read (left in place: an offer to a tag or every machine then waits, rather than
    /// reaching the machines held back, and no pin is written over the others
    /// 3). Such a file is moved in as soon as it can be read.
    pub fn pins(&self) -> io::Result<Vec<String>> {
        let row = || {
            self.store
                .read(|r| r.get(crate::site_state::SITE_STATE, PINS))
        };
        let mut b = row()?;
        if b.is_none() && move_pins(&self.store, &self.dir, self.log_name.as_deref())? {
            self.changed();
            b = row()?;
        }
        let Some(b) = b else {
            return Ok(Vec::new());
        };
        let v = serde_json::from_slice::<Value>(&b).map_err(|e| {
            idn_common::err::invalid_data(format_args!(
                "the site's store's {PINS}: can't be read: {e}"
            ))
        })?;
        Ok(v["pinned"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Pins a machine (`true`: offers to a tag or every machine skip it, and what was held
    /// for it is withdrawn) or lets it be updated again. A machine neither way reaches
    /// isn't pinned (one already pinned can still be let go): `NotFound`.
    pub fn set_pin(&self, fp: &str, on: bool, by: &str) -> io::Result<()> {
        {
            let _one = self.pins_lock.lock_ok();
            let mut p = self.pins()?;
            let known = self.census().iter().any(|(f, ..)| f == fp);
            if !known && (on || !p.iter().any(|x| x == fp)) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"));
            }
            p.retain(|x| x != fp);
            if on {
                p.push(fp.to_owned());
            }
            crate::site_state::save(&self.store, PINS, &json!({ "pinned": p }))?;
        }
        self.audit(by, fp, "update.pin", json!({ "pinned": on }));
        if on {
            // An offer held for it from before the pin isn't installed when it connects.
            for w in self.ways() {
                w.withdraw(fp, by);
            }
            // Nor is it sent the release later by a staged rollout waiting on its first
            // machine (§SM.9.4; the rest went to it all the same).
            let mut g = self.job.lock_ok();
            if let Some(job) = g.as_mut()
                && job.rest.iter().any(|x| x == fp)
            {
                job.rest.retain(|x| x != fp);
                job.sent.push((fp.to_owned(), Err("pinned".to_owned())));
                self.keep_job(Some(&*job));
            }
        }
        Ok(())
    }
}
