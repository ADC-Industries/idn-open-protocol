//! What goes down to a machine: stored, sent in order while its link lasts, and done.

use super::*;

/// The most items kept waiting for one machine from applications: its queue is not a
/// place to put an unbounded amount while it is away.
pub const MAX_WAITING_DOWN: usize = 10_000;

/// The key range of machine `fp`'s waiting items: its fingerprint, then any sequence.
fn down_range(fp: &str) -> (Vec<u8>, Vec<u8>) {
    let from = fp.as_bytes().to_vec();
    let mut to = from.clone();
    to.extend_from_slice(&[0xff; 8]);
    (from, to)
}

/// What one try of an item sent down came to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tried {
    /// Taken (or a repeat the machine had taken already): done.
    Taken,
    /// Refused for good (`code`, why): to the dead letters at once, so it can't hold up
    /// the items behind it.
    Refused(&'static str, String),
    /// Not taken now (no answer, the link failed, nothing on the machine takes a message
    /// yet): kept and sent again, up to [`InboxLimits::downlink_tries`] tries.
    Again(String),
}

/// What the machine's answer `sent` to item `it` means for it.
fn tried(sent: &io::Result<(u8, Vec<u8>)>, it: &Item) -> Tried {
    match sent {
        Ok((st, _)) if *st == wire::ST_OK || *st == wire::ST_DUPLICATE => Tried::Taken,
        // Nothing on the machine takes it now (its local MQTT endpoint off, still
        // starting, or failed to start): that may last a moment only (an endpoint turned
        // on and started after the link was up).
        Ok((wire::ST_UNKNOWN, _)) if it.op == wire::OP_MESSAGE && it.kind == KIND_MQTT => {
            Tried::Again("nothing on the machine takes it".into())
        }
        Ok((wire::ST_UNKNOWN, _)) => {
            Tried::Refused("unknown", "nothing on the machine takes it".into())
        }
        Ok((wire::ST_TIMEOUT, _)) => Tried::Again("the machine timed out".into()),
        Ok((wire::ST_ERROR, why)) => Tried::Refused(
            "error",
            format!("not taken: {}", crate::machine_ops::machine_refusal(why)),
        ),
        Ok((st, why)) => Tried::Refused(
            "refused",
            format!(
                "refused ({st}): {}",
                crate::machine_ops::machine_refusal(why)
            ),
        ),
        Err(e) => Tried::Again(format!("not taken: {e}")),
    }
}

/// One waiting item as `GET /api/machines/{fp}/to` lists it.
#[derive(Debug, Clone, Serialize)]
pub struct WaitingDown {
    /// The item's id (hex), as `POST /api/machines/{fp}/to` answered it.
    pub id: String,
    /// Its type (`idn.mqtt` for a publish on the machine's broker).
    #[serde(rename = "type")]
    pub kind: String,
    /// When it was made (ms since 1970).
    pub time_ms: i64,
    /// Tries so far that it wasn't taken (since the Site Manager started).
    pub tries: u32,
}

impl SiteManager {
    pub(super) fn downlink_notify(&self, fp: &str) -> Arc<tokio::sync::Notify> {
        self.0
            .downlink
            .lock_ok()
            .entry(fp.to_owned())
            .or_default()
            .clone()
    }

    /// Whether an application may queue something for machine `fp` now (the API's
    /// `POST /api/machines/{fp}/to`, MQTT's `idn/<machine>/to/<topic>`): its record, or
    /// `NotFound` when there is none or it is revoked, `WouldBlock` when
    /// [`MAX_WAITING_DOWN`] items already wait for it.
    pub fn down_open(&self, fp: &str) -> io::Result<Machine> {
        let Some(m) = self.find_machine(fp)?.filter(|m| !m.revoked) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"));
        };
        if self.waiting_down(fp) >= MAX_WAITING_DOWN {
            return Err(idn_common::code::Code::TooMany.io_as(
                io::ErrorKind::WouldBlock,
                format_args!("{MAX_WAITING_DOWN} messages already waiting for this machine"),
            ));
        }
        Ok(m)
    }

    /// Removes everything waiting for machine `fp` (it was revoked), in the write `w`.
    pub(super) fn drop_down_in(w: &idn_store::Write<'_>, fp: &str) -> io::Result<u64> {
        let (from, to) = down_range(fp);
        w.remove_range(OUTBOUND, from.as_slice()..=to.as_slice())
    }

    /// Stores an item for a machine; it goes when the machine is connected, in order.
    pub fn send_down(&self, fp: &str, it: &Item) -> io::Result<()> {
        self.0.store.write(|w| Self::send_down_in(w, fp, it))?;
        self.downlink_notify(fp).notify_one();
        Ok(())
    }

    /// [`send_down`](Self::send_down) in the write `w` (the caller wakes the delivery
    /// once it is committed).
    pub(super) fn send_down_in(w: &idn_store::Write<'_>, fp: &str, it: &Item) -> io::Result<()> {
        let seq = w.get(COUNTS, "outbound")?.unwrap_or(0) + 1;
        w.insert(COUNTS, "outbound", &seq)?;
        let mut key = fp.as_bytes().to_vec();
        key.extend_from_slice(&seq.to_be_bytes());
        w.insert(OUTBOUND, key.as_slice(), store::encode(it).as_slice())
    }

    /// The oldest item waiting for `fp`: (key, item).
    pub(crate) fn next_down(&self, fp: &str) -> io::Result<Option<(Vec<u8>, Item)>> {
        let (from, to) = down_range(fp);
        let mut next = None;
        self.0.store.read(|r| {
            r.scan(OUTBOUND, from.as_slice()..=to.as_slice(), false, |k, v| {
                // One that can't be read is passed over.
                match store::decode(&v) {
                    Some(it) => {
                        next = Some((k, it));
                        Ok(false)
                    }
                    None => Ok(true),
                }
            })
        })?;
        Ok(next)
    }

    pub(super) fn done_down(&self, key: &[u8]) -> io::Result<()> {
        self.0.down_tries.lock_ok().remove(key);
        self.0.store.write(|w| w.remove(OUTBOUND, key)).map(drop)
    }

    /// One more try of the waiting item `key` that wasn't taken: the tries so far.
    fn down_tried(&self, key: &[u8]) -> u32 {
        let mut t = self.0.down_tries.lock_ok();
        let n = t.entry(key.to_vec()).or_default();
        *n += 1;
        *n
    }

    /// The items waiting for machine `fp`, oldest first, at most `n`.
    pub fn down_waiting(&self, fp: &str, n: usize) -> io::Result<Vec<WaitingDown>> {
        let (from, to) = down_range(fp);
        let mut out = Vec::new();
        self.0.store.read(|r| {
            r.scan(OUTBOUND, from.as_slice()..=to.as_slice(), false, |k, v| {
                if let Some(it) = store::decode(&v) {
                    out.push((k, it));
                }
                Ok(out.len() < n)
            })
        })?;
        let tries = self.0.down_tries.lock_ok();
        Ok(out
            .into_iter()
            .map(|(k, it)| WaitingDown {
                id: it.id_hex(),
                kind: it.kind,
                time_ms: it.time_ms,
                tries: tries.get(&k).copied().unwrap_or(0),
            })
            .collect())
    }

    /// Drops the item `id_hex` waiting for machine `fp` (an administrator's, through the
    /// API: one the machine won't take, before its tries run out). Whether it was
    /// waiting.
    pub fn drop_down(&self, fp: &str, id_hex: &str) -> io::Result<bool> {
        let (from, to) = down_range(fp);
        let key = self.0.store.write(|w| {
            let mut found = None;
            w.scan(OUTBOUND, from.as_slice()..=to.as_slice(), false, |k, v| {
                if store::decode(&v).is_some_and(|it| it.id_hex() == id_hex) {
                    found = Some(k);
                    return Ok(false);
                }
                Ok(true)
            })?;
            if let Some(k) = &found {
                w.remove(OUTBOUND, k.as_slice())?;
            }
            Ok(found)
        })?;
        let Some(key) = key else {
            return Ok(false);
        };
        self.0.down_tries.lock_ok().remove(&key);
        // (A delivery waiting on it goes on to the next.)
        self.downlink_notify(fp).notify_one();
        Ok(true)
    }

    /// Items waiting for each of the machines `fps`, in one read.
    pub(crate) fn waiting_down_all<'a>(
        &self,
        fps: impl Iterator<Item = &'a str>,
    ) -> HashMap<String, usize> {
        let mut out = HashMap::new();
        let _ = self.0.store.read(|r| {
            for fp in fps {
                let (from, to) = down_range(fp);
                let n = r.count(OUTBOUND, from.as_slice()..=to.as_slice())?;
                if n > 0 {
                    out.insert(fp.to_owned(), n as usize);
                }
            }
            Ok(())
        });
        out
    }

    /// Items waiting for a machine.
    pub fn waiting_down(&self, fp: &str) -> usize {
        let (from, to) = down_range(fp);
        self.0
            .store
            .read(|r| r.count(OUTBOUND, from.as_slice()..=to.as_slice()))
            .map_or(0, |n| n as usize)
    }

    /// Sends what waits for the machine, in order, while its link lasts.
    pub(super) async fn deliver_down(self, fp: String, link: Link) {
        self.clone().deliver_down_on(fp, link).await;
        // The machine's wake-up went with that delivery: entries no delivery holds go, so
        // the table doesn't keep every machine ever linked.
        self.0
            .downlink
            .lock_ok()
            .retain(|_, n| Arc::strong_count(n) > 1);
    }

    async fn deliver_down_on(self, fp: String, link: Link) {
        let wake = self.downlink_notify(&fp);
        loop {
            let next = {
                let me = self.clone();
                let fp = fp.clone();
                tokio::task::spawn_blocking(move || me.next_down(&fp)).await
            };
            let next = match next {
                Ok(Ok(next)) => next,
                // The store unreadable for a moment: said, and tried again after the
                // retry interval while the link lasts.
                Ok(Err(e)) => {
                    static SAID: std::sync::Mutex<idn_open_protocol::log::Throttle> =
                        std::sync::Mutex::new(idn_open_protocol::log::Throttle::new(
                            Duration::from_secs(60),
                        ));
                    SAID.lock_ok().log(
                        &named_line(
                            self.0.cfg.log_name.as_deref(),
                            &format!(
                                "site manager: down to {}: reading its queue: {e} (tried again in {} s)",
                                &fp[..fp.len().min(8)],
                                self.0.cfg.inbox.downlink_retry.as_secs()
                            ),
                        ),
                        "queue read errors",
                    );
                    tokio::select! {
                        _ = link.closed() => return,
                        _ = tokio::time::sleep(self.0.cfg.inbox.downlink_retry) => {}
                    }
                    continue;
                }
                // (The runtime stopping.)
                Err(_) => return,
            };
            let Some((key, it)) = next else {
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = link.closed() => return,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
                continue;
            };
            // The whole exchange bounded (opening a stream on a stalled link waits too).
            let sent = tokio::time::timeout(Duration::from_secs(60), async {
                let (mut s, mut r) = link.open().await?;
                wire::write_item(&mut s, &it).await?;
                tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
                wire::read_answer(&mut r).await
            })
            .await
            .unwrap_or_else(|_| Err(err("no answer")));
            let id: String = it.id[..4].iter().map(|b| format!("{b:02x}")).collect();
            let name = &fp[..fp.len().min(8)];
            let (code, why) = match tried(&sent, &it) {
                Tried::Taken => {
                    static SAID: std::sync::Mutex<idn_open_protocol::log::Throttle> =
                        std::sync::Mutex::new(idn_open_protocol::log::Throttle::new(
                            Duration::from_secs(1),
                        ));
                    SAID.lock_ok().log(
                        &named_line(
                            self.0.cfg.log_name.as_deref(),
                            &format!("site manager: down {id} ({}) to {name}: taken", it.kind),
                        ),
                        "sent down",
                    );
                    let (me, key) = (self.clone(), key.clone());
                    let gone = tokio::task::spawn_blocking(move || me.done_down(&key))
                        .await
                        .unwrap_or_else(|e| Err(idn_common::err::other(e)));
                    // Still in the queue: said, and gone on with after the retry interval
                    // (sent again then, the machine knows it as a repeat). It was sent again
                    // at once, for as long as the store took no changes.
                    if let Err(e) = gone {
                        static KEPT: std::sync::Mutex<idn_open_protocol::log::Throttle> =
                            std::sync::Mutex::new(idn_open_protocol::log::Throttle::new(
                                Duration::from_secs(60),
                            ));
                        KEPT.lock_ok().log(
                            &named_line(
                                self.0.cfg.log_name.as_deref(),
                                &format!(
                                    "site manager: down {id} to {name}: taken, but not \
                                     removed from its queue: {e} (sent again in {} s)",
                                    self.0.cfg.inbox.downlink_retry.as_secs()
                                ),
                            ),
                            "items not removed from their queue",
                        );
                        tokio::select! {
                            _ = link.closed() => return,
                            _ = tokio::time::sleep(self.0.cfg.inbox.downlink_retry) => {}
                        }
                    }
                    continue;
                }
                Tried::Refused(code, why) => (code, why),
                Tried::Again(why) => {
                    let tries = self.down_tried(&key);
                    let most = self.0.cfg.inbox.downlink_tries;
                    if tries < most {
                        // Kept, and sent again after the retry interval while this link
                        // lasts, else at the next one. The rest wait behind it, in order.
                        self.log(&format!(
                            "site manager: down {id} ({}) to {name}: {why} (try {tries} of \
                             {most}; kept, sent again in {} s or at its next link)",
                            it.kind,
                            self.0.cfg.inbox.downlink_retry.as_secs()
                        ));
                        tokio::select! {
                            _ = link.closed() => return,
                            _ = tokio::time::sleep(self.0.cfg.inbox.downlink_retry) => {}
                        }
                        continue;
                    }
                    ("tries", format!("{why} ({tries} tries)"))
                }
            };
            // Refused for good, or its tries ran out: to the dead letters, and the rest go
            // on.
            let (me, f2, k2, it2) = (self.clone(), fp.clone(), key.clone(), it.clone());
            let why2 = why.clone();
            let dead =
                tokio::task::spawn_blocking(move || me.down_to_dead(&f2, &k2, &it2, code, &why2))
                    .await
                    .unwrap_or_else(|e| Err(idn_common::err::other(e)));
            match dead {
                Ok(n) => {
                    self.0.down_tries.lock_ok().remove(&key);
                    self.log(&format!(
                        "site manager: down {id} ({}) to {name}: {why}: a dead letter{}",
                        it.kind,
                        n.map(|n| format!(" ({n})")).unwrap_or_default()
                    ))
                }
                // (Not moved: kept, and tried again after the retry interval.)
                Err(e) => {
                    self.log(&format!(
                        "site manager: down {id} ({}) to {name}: {why}: not made a dead \
                         letter: {e} (kept)",
                        it.kind
                    ));
                    tokio::select! {
                        _ = link.closed() => return,
                        _ = tokio::time::sleep(self.0.cfg.inbox.downlink_retry) => {}
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: &str) -> Item {
        Item::new(wire::OP_MESSAGE, kind, b"x".to_vec())
    }

    /// A refusal goes to the dead letters at once; an unanswered item (or nothing on the
    /// machine taking a message yet) is tried again; only taken and repeats are done
    /// (an `ST_ERROR` was kept and sent again for ever, holding up the rest).
    #[test]
    fn what_a_try_down_comes_to() {
        let mqtt = item(KIND_MQTT);
        let other = item("plant.recipe");
        assert_eq!(tried(&Ok((wire::ST_OK, vec![])), &mqtt), Tried::Taken);
        assert_eq!(
            tried(&Ok((wire::ST_DUPLICATE, vec![])), &other),
            Tried::Taken
        );
        assert!(matches!(
            tried(&Ok((wire::ST_ERROR, b"bad".to_vec())), &mqtt),
            Tried::Refused("error", w) if w.contains("bad")
        ));
        assert!(matches!(
            tried(&Ok((wire::ST_UNKNOWN, vec![])), &other),
            Tried::Refused("unknown", _)
        ));
        assert!(matches!(
            tried(&Ok((wire::ST_UNKNOWN, vec![])), &mqtt),
            Tried::Again(_)
        ));
        assert!(matches!(
            tried(&Ok((wire::ST_REFUSED, vec![])), &mqtt),
            Tried::Refused("refused", _)
        ));
        assert!(matches!(
            tried(&Err(err("no answer")), &mqtt),
            Tried::Again(_)
        ));
    }

    #[test]
    fn a_machines_range_holds_its_items_only() {
        let fp = "ab".repeat(32);
        let (from, to) = down_range(&fp);
        let mut mine = fp.as_bytes().to_vec();
        mine.extend_from_slice(&7u64.to_be_bytes());
        assert!(from <= mine && mine <= to);
        let mut other = "ac".repeat(32).into_bytes();
        other.extend_from_slice(&1u64.to_be_bytes());
        assert!(other > to);
    }
}
