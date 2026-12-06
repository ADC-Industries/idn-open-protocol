//! What goes down to a machine: stored, sent in order while its link lasts, and done.

use super::*;

/// The most items kept waiting for one machine from applications: its queue is not a
/// place to put an unbounded amount while it is away.
pub const MAX_WAITING_DOWN: usize = 10_000;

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
        let Some(m) = self.machine(fp).filter(|m| !m.revoked) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such machine"));
        };
        if self.waiting_down(fp) >= MAX_WAITING_DOWN {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{MAX_WAITING_DOWN} messages already waiting for this machine"),
            ));
        }
        Ok(m)
    }

    /// Removes everything waiting for machine `fp` (it was revoked), in the write `w`.
    pub(super) fn drop_down_in(w: &idn_store::Write<'_>, fp: &str) -> io::Result<u64> {
        let from = fp.as_bytes().to_vec();
        let mut to = from.clone();
        to.extend_from_slice(&[0xff; 8]);
        w.remove_range(OUTBOUND, from.as_slice()..=to.as_slice())
    }

    /// Stores an item for a machine; it goes when the machine is connected, in order.
    pub fn send_down(&self, fp: &str, it: &Item) -> io::Result<()> {
        self.0.store.write(|w| {
            let seq = w.get(COUNTS, "outbound")?.unwrap_or(0) + 1;
            w.insert(COUNTS, "outbound", &seq)?;
            let mut key = fp.as_bytes().to_vec();
            key.extend_from_slice(&seq.to_be_bytes());
            w.insert(OUTBOUND, key.as_slice(), store::encode(it).as_slice())
        })?;
        self.downlink_notify(fp).notify_one();
        Ok(())
    }

    /// The oldest item waiting for `fp`: (key, item).
    pub(super) fn next_down(&self, fp: &str) -> io::Result<Option<(Vec<u8>, Item)>> {
        let from = fp.as_bytes().to_vec();
        let mut to = from.clone();
        to.extend_from_slice(&[0xff; 8]);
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
        self.0.store.write(|w| w.remove(OUTBOUND, key)).map(drop)
    }

    /// Items waiting for each of the machines `fps`, in one read.
    pub(crate) fn waiting_down_all<'a>(
        &self,
        fps: impl Iterator<Item = &'a str>,
    ) -> HashMap<String, usize> {
        let mut out = HashMap::new();
        let _ = self.0.store.read(|r| {
            for fp in fps {
                let from = fp.as_bytes().to_vec();
                let mut to = from.clone();
                to.extend_from_slice(&[0xff; 8]);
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
        let from = fp.as_bytes().to_vec();
        let mut to = from.clone();
        to.extend_from_slice(&[0xff; 8]);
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
                        &format!(
                            "site manager: down to {}: reading its queue: {e} (tried again in {} s)",
                            &fp[..fp.len().min(8)],
                            self.0.cfg.downlink_retry.as_secs()
                        ),
                        "queue read errors",
                    );
                    tokio::select! {
                        _ = link.closed() => return,
                        _ = tokio::time::sleep(self.0.cfg.downlink_retry) => {}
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
            let kept_if_unknown = it.op == wire::OP_MESSAGE && it.kind == "idn.mqtt";
            match &sent {
                Ok((wire::ST_UNKNOWN, _)) if !kept_if_unknown => {
                    idn_open_protocol::log::log(&format!(
                        "site manager: down {id} ({}) to {name}: nothing on the machine takes it (not sent again)",
                        it.kind
                    ))
                }
                Ok((wire::ST_UNKNOWN, _)) | Err(_) => idn_open_protocol::log::log(&format!(
                    "site manager: down {id} ({}) to {name}: {} (kept, sent again in {} s or at its next link)",
                    it.kind,
                    match &sent {
                        Err(e) => format!("not taken: {e}"),
                        _ => "nothing on the machine takes it".to_owned(),
                    },
                    self.0.cfg.downlink_retry.as_secs()
                )),
                Ok((wire::ST_ERROR, why)) => idn_open_protocol::log::log(&format!(
                    "site manager: down {id} ({}) to {name}: not taken: {} (kept, sent again in {} s or at its next link)",
                    it.kind,
                    String::from_utf8_lossy(why),
                    self.0.cfg.downlink_retry.as_secs()
                )),
                Ok((st, _)) => {
                    static SAID: std::sync::Mutex<idn_open_protocol::log::Throttle> =
                        std::sync::Mutex::new(idn_open_protocol::log::Throttle::new(
                            Duration::from_secs(1),
                        ));
                    let what = if *st == wire::ST_OK || *st == wire::ST_DUPLICATE {
                        "taken".to_owned()
                    } else {
                        format!("refused ({st}), not sent again")
                    };
                    SAID.lock_ok().log(
                        &format!("site manager: down {id} ({}) to {name}: {what}", it.kind),
                        "sent down",
                    );
                }
            }
            match sent {
                // Nothing on the machine takes it now (its local MQTT endpoint off,
                // still starting, or failed to start): kept, as while the machine is
                // offline, and sent again after the retry interval or at its next link —
                // "nothing takes it" may last a moment only (an endpoint turned on and
                // started after the link was up). The rest wait behind it, in order.
                Ok((wire::ST_UNKNOWN, _))
                    if it.op == wire::OP_MESSAGE && it.kind == "idn.mqtt" =>
                {
                    tokio::select! {
                        _ = link.closed() => return,
                        _ = tokio::time::sleep(self.0.cfg.downlink_retry) => {}
                    }
                }
                // Taken (or refused for good: not sent again, so one item can't block
                // the rest).
                Ok((st, _)) if st != wire::ST_ERROR => {
                    let _ = self.done_down(&key);
                }
                // Not taken (an error, no answer in time): kept, and sent again after the
                // retry interval while this link lasts, else at the next one.
                _ => {
                    tokio::select! {
                        _ = link.closed() => return,
                        _ = tokio::time::sleep(self.0.cfg.downlink_retry) => {}
                    }
                }
            }
        }
    }
}
