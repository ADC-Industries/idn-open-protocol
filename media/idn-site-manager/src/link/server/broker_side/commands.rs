//! Commands from applications (idn-site-manager.md §SM.6.3): held on the volume until they
//! are answered, cancelled or expire, sent to the machine, and their answers published.

use super::*;

impl SiteManager {
    /// A command an application published to `idn/<machine>/cmd/<type>`: held on the
    /// volume (idn-site-manager.md §SM.6.3) and sent to the machine (waiting for it to connect until the
    /// message expires, 5 minutes by default), its answer published to the command's
    /// response topic. The command's item id is fixed when it arrives, so a machine that
    /// gets it twice (a Site Manager restart) runs it once.
    pub(in crate::link::server) async fn run_command(
        self,
        machine: String,
        kind: String,
        msg: Msg,
        saved: idn_mqtt::Saved,
    ) {
        let deadline = msg.props.expires_ms.unwrap_or(wire::now_ms() + 300_000);
        let m = match self.machine_by_topic_off(&machine).await {
            None => {
                return self
                    .answer_command(
                        &machine,
                        &msg.props.response_topic,
                        &msg.props.correlation,
                        (
                            wire::ST_UNKNOWN,
                            format!("no machine \"{machine}\"").into_bytes(),
                        ),
                    )
                    .await;
            }
            Some(_) if !wire::valid_kind(&kind) || wire::reserved_kind(&kind) => {
                return self
                    .answer_command(
                        &machine,
                        &msg.props.response_topic,
                        &msg.props.correlation,
                        (wire::ST_REFUSED, b"bad type".to_vec()),
                    )
                    .await;
            }
            Some(m) => m,
        };
        let held = Held {
            machine,
            fingerprint: m.fingerprint,
            item: b64(store::encode(&Item::new(
                wire::OP_REQUEST,
                &kind,
                msg.payload.to_vec(),
            ))),
            response_topic: msg.props.response_topic.clone(),
            correlation: msg.props.correlation.as_deref().map(b64),
            deadline_ms: deadline,
        };
        let me = self.clone();
        let h = held.clone();
        // Not held (the volume full or failing): answered so, not left without an answer
        let r = tokio::task::spawn_blocking(move || me.hold_command(&h)).await;
        // The publisher's PUBACK goes once the command is held (on the volume).
        saved.done(matches!(r, Ok(Ok(()))));
        match r {
            Ok(Ok(())) => self.run_held(held).await,
            Ok(Err(e)) => {
                self.answer_command(
                    &held.machine,
                    &held.response_topic,
                    &msg.props.correlation,
                    (
                        wire::ST_ERROR,
                        format!("the command couldn't be held: {e}").into_bytes(),
                    ),
                )
                .await
            }
            Err(e) => {
                self.answer_command(
                    &held.machine,
                    &held.response_topic,
                    &msg.props.correlation,
                    (
                        wire::ST_ERROR,
                        format!("the command couldn't be held: {e}").into_bytes(),
                    ),
                )
                .await
            }
        }
    }

    /// Commands held when the Site Manager stopped, run again. One an application
    /// published over MQTT (it has a response topic; the Site Manager's own, `Held::own`,
    /// has none) is let go instead when MQTT commands have since been turned off: the
    /// setting would otherwise be undone by a restart (idn-site-manager.md §SM.6).
    pub(in crate::link::server) fn resume_commands(&self) {
        let commands = self.0.broker.commands();
        let (held, dropped): (Vec<Held>, Vec<Held>) = self
            .held_all()
            .into_iter()
            .partition(|h| commands || h.response_topic.is_none());
        if !held.is_empty() {
            self.log(&format!(
                "site manager: {} command(s) held from before, sent again",
                held.len()
            ));
        }
        if !dropped.is_empty() {
            self.log(&format!(
                "site manager: {} command(s) held from MQTT let go: MQTT commands are off \
                 (IDN_MQTT_COMMANDS)",
                dropped.len()
            ));
            for h in dropped {
                if let Err(e) = self.release_command(&h.id()) {
                    self.log(&format!("site manager: a held command not let go: {e}"));
                }
            }
        }
        // (Kept for its life: a start that fails, or a stop, ends them; they stay held in
        // the store for the next start.)
        for h in held {
            self.keep_task(tokio::spawn(self.clone().run_held(h)));
        }
    }

    pub(in crate::link::server) fn hold_command_pub(&self, h: &Held) -> io::Result<()> {
        self.hold_command(h)
    }

    pub(in crate::link::server) async fn run_held_pub(self, h: Held) {
        self.run_held(h).await
    }

    fn hold_command(&self, h: &Held) -> io::Result<()> {
        let id = h.id();
        let rec = serde_json::to_vec(h).unwrap_or_default();
        self.0
            .store
            .write(|w| w.insert(COMMANDS, id.as_str(), rec.as_slice()))
    }

    fn release_command(&self, id: &str) -> io::Result<()> {
        self.0.store.write(|w| w.remove(COMMANDS, id).map(|_| ()))?;
        self.0.commands_let_go.notify_waiters();
        Ok(())
    }

    /// Whether command `id` is still held; an error when the store can't be read.
    fn command_held(&self, id: &str) -> io::Result<bool> {
        Ok(self.0.store.read(|r| r.get(COMMANDS, id))?.is_some())
    }

    /// Cancels a held command (an administrator, idn-site-manager.md §SM.6.3): it isn't sent any more; one
    /// already being run isn't stopped. False when no such command is held.
    pub fn cancel_command(&self, id: &str, by: &str) -> io::Result<bool> {
        // By its key, and taken out in the same write (every held one was read to find
        // it).
        let Some(rec) = self.0.store.write(|w| w.remove(COMMANDS, id))? else {
            return Ok(false);
        };
        self.0.commands_let_go.notify_waiters();
        let h = serde_json::from_slice::<Held>(&rec).ok();
        let kind = h
            .as_ref()
            .and_then(|h| h.item())
            .map(|i| i.kind)
            .unwrap_or_default();
        self.audit(
            by,
            h.as_ref().map_or("", |h| h.fingerprint.as_str()),
            "command.cancel",
            serde_json::json!({ "id": id, "type": kind }),
        );
        Ok(true)
    }

    /// Cancels the update offers and rollbacks held for machine `fp` (it was pinned, or
    /// is given another): one held from before mustn't arrive after it.
    pub(in crate::link::server) fn cancel_updates_for(&self, fp: &str, by: &str) {
        for h in self.held_all() {
            let kind = h.item().map(|i| i.kind).unwrap_or_default();
            if h.fingerprint == fp && kind.starts_with("idn.update.") {
                let _ = self.cancel_command(&h.id(), by);
            }
        }
    }

    /// The commands held; those that can't be read are left out, and a store that can't
    /// be read gives what was read before it failed.
    fn held_all(&self) -> Vec<Held> {
        let mut out = Vec::new();
        let _ = self.0.store.read(|r| {
            r.scan(COMMANDS, .., false, |_, v| {
                if let Ok(h) = serde_json::from_slice::<Held>(&v) {
                    out.push(h);
                }
                Ok(true)
            })
        });
        out
    }

    /// Commands held now (for the API).
    pub fn held_commands(&self) -> Vec<serde_json::Value> {
        self.held_all().into_iter().map(|h| h.view()).collect()
    }

    /// Waits until machine `fp` links (its `Online` among `linked`), `let_go` is told (a
    /// held command let go: the caller looks at whether its own still is), or `left_ms`
    /// pass.
    async fn wait_linked(
        &self,
        fp: &str,
        linked: &mut broadcast::Receiver<Event>,
        let_go: tokio::sync::futures::Notified<'_>,
        left_ms: i64,
    ) {
        let until = tokio::time::Instant::now() + Duration::from_millis(left_ms.max(0) as u64);
        tokio::pin!(let_go);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(until) => return,
                _ = &mut let_go => return,
                e = linked.recv() => match e {
                    Ok(Event::Online(f)) if f == fp => return,
                    Ok(_) => {}
                    // Some missed (a burst of events): looked at again.
                    Err(broadcast::error::RecvError::Lagged(_)) => return,
                    // (Not while the Site Manager is: it holds the sender.)
                    Err(broadcast::error::RecvError::Closed) => {
                        tokio::time::sleep_until(until).await;
                        return;
                    }
                },
            }
        }
    }

    async fn run_held(self, h: Held) {
        self.run_held_while(h, Self::command_held).await
    }

    /// [`run_held`](Self::run_held), sent only while `held` says it is still held; when that
    /// can't be told, looked at again until it can ([`READ_AGAIN_AFTER`]).
    async fn run_held_while(
        self,
        h: Held,
        held: impl Fn(&Self, &str) -> io::Result<bool> + Send + Sync,
    ) {
        let id = h.id();
        let Some(it) = h.item() else {
            // (The commit off the runtime's workers.)
            let me = self.clone();
            let _ = tokio::task::spawn_blocking(move || me.release_command(&id)).await;
            return;
        };
        let deadline = h.deadline_ms;
        // Machines linking, from before the first look at whether this one is online.
        let mut linked = self.0.events.subscribe();
        let mut unread_said = false;
        let (status, payload) = loop {
            let left = deadline - wire::now_ms();
            if left <= 0 {
                break (
                    wire::ST_TIMEOUT,
                    b"the machine wasn't reachable in time".to_vec(),
                );
            }
            // (Waiting from before the look: a cancel after it wakes the wait below.)
            let let_go = self.0.commands_let_go.notified();
            // Stopping (a stop wakes the wait below too): it stays held for the next start,
            // and this task lets go of the Site Manager and its store now, not at the
            // deadline.
            if self.stopping() {
                return;
            }
            // Cancelled meanwhile (an administrator; a pin, a newer offer): not sent.
            match held(&self, &id) {
                Ok(true) => {}
                Ok(false) => return,
                // (Neither sent nor given up: it may have been cancelled, and its caller
                // still waits for its answer.)
                Err(e) => {
                    if !unread_said {
                        unread_said = true;
                        self.log(&format!(
                            "site manager: a held command waits, the store can't be read: {e}"
                        ));
                    }
                    let left = Duration::from_millis(left as u64);
                    tokio::select! {
                        _ = tokio::time::sleep(READ_AGAIN_AFTER.min(left)) => {}
                        _ = let_go => {}
                    }
                    continue;
                }
            }
            let online = self.0.online.lock_ok().contains_key(&h.fingerprint);
            if !online {
                // Until it links, a held command is let go, or the deadline: the store
                // isn't read meanwhile (it was every 500 ms, for a day for an update
                // offer).
                self.wait_linked(&h.fingerprint, &mut linked, let_go, left)
                    .await;
                continue;
            }
            let t = Duration::from_millis(left.min(60_000) as u64);
            match self.command_item(&h.fingerprint, &it, t).await {
                Ok(a) => break a,
                // The link dropped meanwhile (however it ended: cut mid-exchange too), or
                // the program is still at it: the same command again (the machine's claim
                // gives the first run's answer, waiting for it while it runs), until the
                // deadline.
                Err(e) => match held_again(&e) {
                    Some(pause) => {
                        let left = Duration::from_millis(left.max(0) as u64);
                        tokio::time::sleep(pause.min(left)).await;
                        continue;
                    }
                    None => break (wire::ST_ERROR, e.to_string().into_bytes()),
                },
            }
        };
        let correlation = h.correlation.as_deref().and_then(unb64);
        // The Site Manager's own (an update): its answer in the audit, with the way it
        // went (an update's delivery on the LAN has its own entry, `via` `lan`).
        if h.response_topic.is_none() && it.kind.starts_with("idn.") {
            let mut said = serde_json::json!({ "via": "link", "status": status });
            if status == wire::ST_OK {
                said["answer"] = String::from_utf8_lossy(&payload).into();
            } else {
                let no = crate::machine_ops::machine_refusal(&payload);
                said["answer"] = no.text.into();
                said["code"] = no.code.as_str().into();
            }
            self.audit(
                "site manager",
                &h.fingerprint,
                &format!("{}.answer", it.kind),
                said,
            );
        }
        self.answer_command(
            &h.machine,
            &h.response_topic,
            &correlation,
            (status, payload),
        )
        .await;
        let me = self.clone();
        let _ = tokio::task::spawn_blocking(move || me.release_command(&id)).await;
    }

    /// Publishes a command's answer to its response topic, when that is one its publisher may
    /// publish to itself. (Published as the Site Manager, an answer went to any topic a login
    /// named: the site's events, another machine's status.)
    async fn answer_command(
        &self,
        machine: &str,
        response_topic: &Option<String>,
        correlation: &Option<Vec<u8>>,
        (status, payload): (u8, Vec<u8>),
    ) {
        let mine = |t: &&String| self.0.broker.client_may_publish(t);
        let Some(rt) = response_topic.as_ref().filter(mine) else {
            return;
        };
        let mut answer = Msg::new(rt, payload, 1, false);
        answer.props.correlation = correlation.clone();
        let tags = self
            .machine_by_topic_off(machine)
            .await
            .map(|m| tags_text(&m.tags))
            .unwrap_or_default();
        answer.props.user = vec![
            ("status".into(), status.to_string()),
            ("machine".into(), machine.to_owned()),
            ("tags".into(), tags),
        ];
        let _ = self.0.broker.publish(&answer);
    }
}

/// A command held on the volume until it is answered or expires (idn-site-manager.md §SM.6.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::link::server) struct Held {
    /// The machine's topic name, as the application gave it.
    machine: String,
    fingerprint: String,
    /// The command's item (store::encode, base64): its id fixed once.
    item: String,
    response_topic: Option<String>,
    /// Base64.
    correlation: Option<String>,
    deadline_ms: i64,
}

impl Held {
    /// A command of the Site Manager's own for `m` (no response topic).
    pub(in crate::link::server) fn own(m: &Machine, it: &Item, deadline_ms: i64) -> Held {
        Held {
            machine: m.topic.clone(),
            fingerprint: m.fingerprint.clone(),
            item: b64(store::encode(it)),
            response_topic: None,
            correlation: None,
            deadline_ms,
        }
    }

    /// As the API lists it: its item's id and type, the machine's topic name, and when it
    /// is given up.
    pub(in crate::link::server) fn view(&self) -> serde_json::Value {
        let kind = self.item().map(|i| i.kind).unwrap_or_default();
        serde_json::json!({
            "id": self.id(), "machine": self.machine, "type": kind,
            "deadline_ms": self.deadline_ms,
        })
    }

    fn item(&self) -> Option<Item> {
        unb64(&self.item).and_then(|b| store::decode(&b))
    }

    fn id(&self) -> String {
        self.item().map(|i| i.id_hex()).unwrap_or_default()
    }
}

/// A held command's pause before it is sent again after its link failed at once (a link
/// that ended but isn't yet gone from the online machines): not tried in a tight loop.
const HELD_AGAIN_AFTER: Duration = Duration::from_secs(1);

/// Whether a held command whose exchange failed with `e` is kept and sent again, after
/// the pause given: always, but when the machine's answer, or the item itself, can't be
/// read (then answered as an error). Only "not connected" and "timed out" were: a link
/// cut mid-exchange (end of stream, reset, "link ended") answered the command with an
/// error and dropped it.
fn held_again(e: &io::Error) -> Option<Duration> {
    match e.kind() {
        io::ErrorKind::InvalidData => None,
        // (Not linked: the next look waits for its link; timed out: waited already.)
        io::ErrorKind::NotConnected | io::ErrorKind::TimedOut => Some(Duration::ZERO),
        _ => Some(HELD_AGAIN_AFTER),
    }
}

#[cfg(test)]
mod tests {
    use super::super::bridge_tests::quiet;
    use super::*;

    /// A command's answer goes to a topic its publisher may publish to, and to no other: the
    /// Site Manager's own, or one that is no topic.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_goes_only_where_the_asker_may_publish() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let d = idn_common::testing::TempDir::new("idn-sm-answer-topic");
        let sm = quiet(d.path()).await;
        // A client with a session that is kept, subscribed to both topics (MQTT 3.1.1).
        let text = |s: &str| [&(s.len() as u16).to_be_bytes()[..], s.as_bytes()].concat();
        let packet = |head: u8, body: Vec<u8>| [vec![head, body.len() as u8], body].concat();
        let connect = [text("MQTT"), vec![4, 0, 0, 60], text("app")].concat();
        let reserved = "idn/press-1/v/state";
        let subscribe = [
            vec![0, 1],
            text(reserved),
            vec![1],
            text("app/answers"),
            vec![1],
        ]
        .concat();
        let (mut io, server) = tokio::io::duplex(1 << 16);
        let b = sm.0.broker.clone();
        let served = tokio::spawn(async move { b.serve_open(server, "test".into()).await });
        io.write_all(&packet(0x10, connect)).await.unwrap();
        io.read_exact(&mut [0u8; 4]).await.unwrap();
        io.write_all(&packet(0x82, subscribe)).await.unwrap();
        let mut ack = [0u8; 6];
        io.read_exact(&mut ack).await.unwrap();
        assert_eq!(ack, [0x90, 4, 0, 1, 1, 1]);
        drop(io);
        served.await.unwrap();
        let waiting = || sm.0.broker.waiting().get("app").copied();
        let answer = |topic: &str| {
            let (sm, topic) = (sm.clone(), Some(topic.to_owned()));
            async move {
                sm.answer_command("press-1", &topic, &None, (wire::ST_OK, b"ok".to_vec()))
                    .await
            }
        };
        answer(reserved).await;
        answer("app/#").await;
        assert_eq!(waiting(), Some(0));
        answer("app/answers").await;
        assert_eq!(waiting(), Some(1));
        sm.shutdown().await;
    }

    /// A held command waiting for an offline machine ends with a stop: it held the Site
    /// Manager and its store until its deadline, a day for an update offer, though a
    /// removed tenant's database is to be let go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_ends_the_waits_of_held_commands() {
        let d = idn_common::testing::TempDir::new("idn-sm-stop-held");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let it = Item::new(wire::OP_REQUEST, "idn.test", Vec::new());
        let h = Held {
            machine: "booth".into(),
            fingerprint: "a".repeat(64),
            item: b64(store::encode(&it)),
            response_topic: None,
            correlation: None,
            deadline_ms: wire::now_ms() + 3_600_000,
        };
        sm.hold_command(&h).unwrap();
        let task = tokio::spawn(sm.clone().run_held(h));
        tokio::time::sleep(Duration::from_millis(200)).await;
        sm.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("ended by the stop, not the deadline")
            .unwrap();
    }

    /// A held command waits while the store can't be read, and ends once it reads that the
    /// command isn't held any more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_held_command_waits_while_the_store_cant_be_read() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let d = idn_common::testing::TempDir::new("idn-sm-held-unread");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let it = Item::new(wire::OP_REQUEST, "idn.test", Vec::new());
        let h = Held {
            machine: "booth".into(),
            fingerprint: "a".repeat(64),
            item: b64(store::encode(&it)),
            response_topic: None,
            correlation: None,
            deadline_ms: wire::now_ms() + 3_600_000,
        };
        // Unread twice, then read: let go.
        let looks = Arc::new(AtomicU32::new(0));
        let n = looks.clone();
        let task =
            sm.clone()
                .run_held_while(h, move |_, _| match n.fetch_add(1, Ordering::SeqCst) {
                    0 | 1 => Err(io::Error::from(io::ErrorKind::ConnectionReset)),
                    _ => Ok(false),
                });
        tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .expect("ended once read");
        assert_eq!(looks.load(Ordering::SeqCst), 3);
        sm.shutdown().await;
    }

    /// A held command whose link is cut mid-exchange stays held and is sent again (bug
    /// run 2026-12); only an answer or item that can't be read ends it as an error.
    #[test]
    fn a_held_command_cut_short_is_sent_again() {
        use io::ErrorKind as K;
        for kind in [
            K::UnexpectedEof,
            K::ConnectionReset,
            K::BrokenPipe,
            K::Other,
        ] {
            let e = io::Error::new(kind, "link ended");
            assert_eq!(held_again(&e), Some(HELD_AGAIN_AFTER), "{kind:?}");
        }
        for kind in [K::NotConnected, K::TimedOut] {
            assert_eq!(held_again(&io::Error::from(kind)), Some(Duration::ZERO));
        }
        assert_eq!(held_again(&io::Error::from(K::InvalidData)), None);
    }
}
