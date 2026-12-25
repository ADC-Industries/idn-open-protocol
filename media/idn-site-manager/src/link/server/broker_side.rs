//! The application server's side (the MQTT broker, idn-site-manager.md §SM.6): machines as topics, their
//! status and the site's events, what they sent as messages, commands and requests.

use super::*;
use idn_mqtt::topic;

impl SiteManager {
    /// A machine's own topic level: the one it has ([`crate::topics::Topics`]), else one
    /// given now for its name, told apart from every other machine's of the site.
    pub(super) fn unique_topic(&self, name: &str, fp: &str) -> io::Result<String> {
        self.0
            .topics
            .give_one(fp, name, &|o| self.0.authority.has_active_certificate(o))
    }

    /// The machine with the topic level `level`, but for a revoked one. Its record is read
    /// from the store: not on the runtime's workers
    /// ([`machine_by_topic_off`](Self::machine_by_topic_off) there).
    pub(super) fn machine_by_topic(&self, level: &str) -> Option<Machine> {
        self.0
            .topics
            .holders(level)
            .iter()
            .filter_map(|fp| self.machine(fp))
            .find(|m| !m.revoked)
    }

    /// [`machine_by_topic`](Self::machine_by_topic), its read off the runtime's workers.
    async fn machine_by_topic_off(&self, level: &str) -> Option<Machine> {
        let (me, level) = (self.clone(), level.to_owned());
        tokio::task::spawn_blocking(move || me.machine_by_topic(&level))
            .await
            .ok()
            .flatten()
    }

    /// `idn/<machine>/status`, retained.
    pub(super) fn publish_status(&self, fp: &str) {
        let Some(m) = self.machine_now(fp) else {
            return;
        };
        if m.topic.is_empty() {
            return;
        }
        let body = serde_json::json!({
            "online": m.online.is_some(),
            "name": m.name,
            "fingerprint": m.fingerprint,
            "version": m.version,
            "tags": m.tags,
            "revoked": m.revoked,
            "transport": m.online.as_ref().map(|o| o.transport.clone()),
            "address": m.online.as_ref().map(|o| o.address.clone()),
            "since_ms": m.online.as_ref().map(|o| o.since_ms),
            "clock_offset_ms": m.online.as_ref().map(|o| o.clock_offset_ms),
            "last_seen_ms": m.last_seen_ms,
        });
        let msg = Msg::new(
            &topic::status(&m.topic),
            serde_json::to_vec(&body).unwrap_or_default(),
            1,
            true,
        );
        let _ = self.0.broker.publish(&msg);
    }

    /// `idn/<machine>/status` as things happen (the events themselves go through the
    /// journal onto `idn/site/events`, [`journal`](Self::journal)).
    pub(super) async fn announce(self) {
        let mut ev = self.events();
        loop {
            let e = match ev.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return,
            };
            let fp = match &e {
                Event::Online(fp) | Event::Offline(fp) | Event::Revoked(fp) => fp.clone(),
                Event::Enrolled(m, _) => m.fingerprint.clone(),
                Event::Stored(_) => continue,
            };
            self.publish_status(&fp);
        }
    }

    /// The values of `vals` that the machine list shows ([`super::LISTED_VALUES`]) kept
    /// as the newest of machine `fp`: retained on the broker, where the list reads them.
    /// For an application's endpoint, whose inbox never goes to the broker.
    pub(super) fn keep_listed_values(&self, fp: &str, vals: &[idn_link::Value]) {
        let Some(level) = self.topic_of(fp) else {
            return;
        };
        for v in vals {
            if !super::LISTED_VALUES.iter().any(|p| v.name.starts_with(p)) {
                continue;
            }
            let Some(point) = point_topic(&v.name) else {
                continue;
            };
            let body = serde_json::json!({
                "value": v.value, "time_ms": v.time_ms, "quality": v.quality,
            });
            let msg = Msg::new(
                &topic::value(&level, &point),
                serde_json::to_vec(&body).unwrap_or_default(),
                1,
                true,
            );
            let _ = self.0.broker.publish(&msg);
        }
    }

    /// What a machine sent, as MQTT messages (idn-site-manager.md §SM.6.2).
    /// `tags`: the machine's tags when the item arrived (the Site Manager's record, never
    /// the machine's word), as the `tags` property.
    pub(super) fn to_mqtt(m: &Machine, arrived_ms: i64, it: &Item, tags: &str) -> Vec<Msg> {
        let props = |msg: &mut Msg| {
            msg.props.user = vec![
                ("id".into(), it.id_hex()),
                ("time_ms".into(), it.time_ms.to_string()),
                ("arrived_ms".into(), arrived_ms.to_string()),
                ("machine".into(), m.topic.clone()),
                ("fingerprint".into(), m.fingerprint.clone()),
                ("tags".into(), tags.to_owned()),
            ];
        };
        match it.op {
            wire::OP_VALUES => {
                let Ok(vals) = serde_json::from_slice::<Vec<idn_link::Value>>(&it.payload) else {
                    return Vec::new();
                };
                vals.into_iter()
                    .filter_map(|v| {
                        let point = point_topic(&v.name)?;
                        let body = serde_json::json!({
                            "value": v.value, "time_ms": v.time_ms, "quality": v.quality,
                        });
                        let mut msg = Msg::new(
                            &topic::value(&m.topic, &point),
                            serde_json::to_vec(&body).unwrap_or_default(),
                            1,
                            true,
                        );
                        props(&mut msg);
                        Some(msg)
                    })
                    .collect()
            }
            // A Node's local MQTT, bridged up (idn-site-manager.md §SM.6.4): `idn/<machine>/local/<topic>`.
            wire::OP_MESSAGE if it.kind == KIND_MQTT => {
                let Some(mut msg) = idn_mqtt::bridge_decode(&it.payload) else {
                    return Vec::new();
                };
                if !rumqttc::v5::mqttbytes::valid_topic(&msg.topic) {
                    return Vec::new();
                }
                msg.topic = topic::local(&m.topic, &msg.topic);
                msg.qos = 1;
                // The item's id and times added to the message's own user properties; the
                // machine's own of those names dropped first (they are the Site Manager's
                // word), and its response topic and correlation data with them (a reply
                // would go wherever the machine said on the site's broker).
                let mut tmp = Msg::new("", Vec::new(), 0, false);
                props(&mut tmp);
                msg.props
                    .user
                    .retain(|(k, _)| !tmp.props.user.iter().any(|(t, _)| t == k));
                msg.props.user.extend(tmp.props.user);
                msg.props.response_topic = None;
                msg.props.correlation = None;
                vec![msg]
            }
            wire::OP_MESSAGE | wire::OP_FILE => {
                let made = if it.op == wire::OP_FILE {
                    topic::file
                } else {
                    topic::message
                };
                let mut msg = Msg::new(&made(&m.topic, &it.kind), it.payload.clone(), 1, false);
                props(&mut msg);
                vec![msg]
            }
            _ => Vec::new(),
        }
    }

    /// Hands the inbox to the broker, in order. A message (or file) no persistent
    /// session took stays (the site's hold, 7 days unless set; 0: until taken) and goes to
    /// the first that subscribes; values are retained, so they go at once.
    pub(super) async fn deliver(self) {
        let mut ev = self.events();
        let mut cursor = 0u64;
        // Items at or below this were published to everyone once already.
        let mut published_upto = 0u64;
        // Items at or below this are published again in the reading under way, to the
        // persistent sessions: set when a session subscribed (one that may take what is
        // held), cleared once that reading is through. Only then is a held item published
        // again: a fallback reading lets go of the items past the hold and publishes
        // nothing again.
        let mut again_upto = 0u64;
        // The held items are read again from the start when a session subscribes; and, as
        // a fallback, every [`RESCAN_EVERY`] while a persistent session exists, else every
        // [`RESCAN_IDLE`] (items past the hold let go). The fallback's deadline is kept
        // across passes, so traffic doesn't push it back.
        let mut fallback = Fallback::new(std::time::Instant::now());
        // The store couldn't be read at the last pass, and it was said.
        let mut unread = false;
        loop {
            // A session that subscribed while every pass found new items: its reading
            // starts now, not once the inbox runs dry.
            let subscribed = tokio::select! {
                biased;
                _ = self.0.rescan.notified() => true,
                _ = std::future::ready(()) => false,
            };
            if subscribed {
                cursor = 0;
                again_upto = published_upto;
                fallback.read_all(std::time::Instant::now());
            }
            if fallback.due(std::time::Instant::now()) {
                // Reached here too, not only while waiting, so a site that never runs
                // out of new items still lets go of the held ones past the hold.
                if self.fallback_fires(&mut fallback) {
                    cursor = 0;
                }
            }
            let me = self.clone();
            let read = tokio::task::spawn_blocking(move || me.inbox(cursor, 256)).await;
            let batch = match read {
                Ok(Ok(batch)) => batch,
                // (Not an empty inbox: read again soon, from the same place.)
                Ok(Err(e)) => {
                    self.delivery_waits(&mut unread, &e);
                    tokio::time::sleep(READ_AGAIN_AFTER).await;
                    continue;
                }
                Err(_) => Vec::new(),
            };
            if batch.is_empty() {
                unread = false;
                // Every held item read: the reading for a subscription is through.
                again_upto = 0;
                let deadline = tokio::time::Instant::from_std(fallback.next);
                tokio::select! {
                    _ = ev.recv() => {}
                    _ = self.0.rescan.notified() => {
                        cursor = 0;
                        again_upto = published_upto;
                        fallback.read_all(std::time::Instant::now());
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        if self.fallback_fires(&mut fallback) {
                            cursor = 0;
                        }
                    }
                }
                continue;
            }
            // The batch handed over off the runtime's threads: its reads, the broker's
            // commits for what persistent sessions keep, and the one commit of those done
            let me = self.clone();
            let handed = tokio::task::spawn_blocking(move || {
                me.deliver_batch(batch, cursor, published_upto, again_upto, &|fp| {
                    me.find_machine(fp)
                })
            })
            .await;
            match handed {
                Ok(h) => {
                    cursor = h.cursor;
                    published_upto = h.published_upto;
                    match h.stopped {
                        None => unread = false,
                        Some(e) => {
                            self.delivery_waits(&mut unread, &e);
                            tokio::time::sleep(READ_AGAIN_AFTER).await;
                        }
                    }
                }
                Err(e) => {
                    // (As a panic here in the task itself would: delivery ends.)
                    self.log(&format!("site manager: inbox delivery: {e}"));
                    return;
                }
            }
        }
    }

    /// The inbox's delivery waits for the store, which can't be read (`e`): said once until
    /// it can be again (`said`).
    fn delivery_waits(&self, said: &mut bool, e: &io::Error) {
        if !std::mem::replace(said, true) {
            self.log(&format!(
                "site manager: inbox delivery waits: the store can't be read: {e}"
            ));
        }
    }

    /// One batch of the inbox ([`deliver`](Self::deliver)'s) handed to the broker, in
    /// order: each item published unless it was already and no session subscribed since
    /// ([`publish_now`]); those delivered, past the hold, or whose machine is gone marked
    /// done together in one commit after the batch. Each machine's record comes from
    /// `find`: one that can't be read now ends the batch before that item (it and those
    /// after it are read again), a damaged one leaves its item in the inbox, as one held,
    /// and the others go on.
    fn deliver_batch(
        &self,
        batch: Vec<(u64, String, i64, Item)>,
        mut cursor: u64,
        mut published_upto: u64,
        again_upto: u64,
        find: &dyn Fn(&str) -> io::Result<Option<Machine>>,
    ) -> HandedOver {
        let mut done = Vec::new();
        let mut stopped = None;
        let hold = self.hold_days() as i64;
        let young = |at: i64| hold == 0 || wire::now_ms() - at < hold * 24 * 3600 * 1000;
        // Each machine's record read once a batch, not for each of its items;
        // one not found is looked for again at its next item, as before.
        let mut machines: HashMap<String, Machine> = HashMap::new();
        for (seq, fp, at, it) in batch {
            if !machines.contains_key(&fp) {
                match find(&fp) {
                    Ok(Some(m)) => {
                        machines.insert(fp.clone(), m);
                    }
                    Ok(None) => {
                        cursor = seq;
                        done.push(seq);
                        continue;
                    }
                    Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                        cursor = seq;
                        if !young(at) {
                            done.push(seq);
                        }
                        static SAID: std::sync::Mutex<idn_open_protocol::log::Throttle> =
                            std::sync::Mutex::new(idn_open_protocol::log::Throttle::new(
                                Duration::from_secs(60),
                            ));
                        SAID.lock_ok().log(
                            &named_line(
                                self.0.cfg.log_name.as_deref(),
                                &format!("site manager: inbox item {seq} not delivered: {e}"),
                            ),
                            "inbox items not delivered",
                        );
                        continue;
                    }
                    Err(e) => {
                        stopped = Some(e);
                        break;
                    }
                }
            }
            cursor = seq;
            let m = &machines[&fp];
            let again = seq <= published_upto;
            let mut stored = 0;
            if publish_now(seq, published_upto, again_upto) {
                let tags = self.inbox_tags(seq).unwrap_or_else(|| tags_text(&m.tags));
                for msg in Self::to_mqtt(m, at, &it, &tags) {
                    stored += if again {
                        self.0.broker.publish_persistent(&msg).unwrap_or(0)
                    } else {
                        self.0.broker.publish(&msg).map_or(0, |r| r.0)
                    };
                }
            }
            published_upto = published_upto.max(seq);
            let keep = it.op != wire::OP_VALUES && stored == 0 && young(at);
            if !keep {
                done.push(seq);
            }
        }
        let _ = self.inbox_done_all(&done);
        HandedOver {
            cursor,
            published_upto,
            stopped,
        }
    }

    /// Runs the due fallback: whether the held items are read again from the start now
    /// (the deadline moves on either way). Asking the broker is cheap: it reads no queue.
    fn fallback_fires(&self, fallback: &mut Fallback) -> bool {
        let persistent = self.0.broker.has_persistent_session();
        fallback.fire(std::time::Instant::now(), persistent)
    }

    pub(super) async fn hooks(self, mut hooks: tokio::sync::mpsc::UnboundedReceiver<Hook>) {
        while let Some(h) = hooks.recv().await {
            match h {
                Hook::Subscribed => self.0.rescan.notify_one(),
                Hook::Answer { machine, id, msg } => {
                    let status = user_prop(&msg, "status")
                        .and_then(|s| s.parse::<u8>().ok())
                        .unwrap_or(wire::ST_OK);
                    // Only on the asking machine's own `res/`: another's topic with the
                    // same id answers nothing.
                    let waiting = {
                        let mut w = self.0.answers.lock_ok();
                        if w.get(&id).is_some_and(|a| a.topic == machine) {
                            w.remove(&id)
                        } else {
                            None
                        }
                    };
                    if let Some(a) = waiting {
                        let _ = a.tx.send((status, msg.payload.to_vec()));
                    }
                }
                Hook::Down {
                    machine,
                    topic,
                    msg,
                } => {
                    // (Its reads and its commit off the runtime's workers, one after
                    // another as they came.)
                    let me = self.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || me.bridge_down(&machine, topic, msg))
                            .await;
                }
                Hook::Nack { machine, id, msg } => {
                    let body: serde_json::Value = serde_json::from_slice(&msg.payload)
                        .unwrap_or_else(|_| {
                            serde_json::json!({ "reason": String::from_utf8_lossy(&msg.payload) })
                        });
                    let me = self.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        // (The item is that machine's, whoever else's has its id.)
                        let fp = me.machine_by_topic(&machine).map(|m| m.fingerprint);
                        let by = format!("mqtt ({machine})");
                        if let Err(e) = me.refuse_from(&id, fp.as_deref(), &body, &by) {
                            me.log(&format!("site manager: a refusal of {id}: {e}"));
                        }
                    })
                    .await;
                }
                // (A Node's local broker's; not this one's.)
                Hook::Local { .. } => {}
                Hook::Command {
                    machine,
                    kind,
                    msg,
                    saved,
                } => {
                    tokio::spawn(self.clone().run_command(machine, kind, msg, saved));
                }
            }
        }
    }

    /// A message an application published to `idn/<machine>/to/<topic>`, queued to go
    /// down to the machine's own broker (idn-site-manager.md §SM.6.4) after the API's
    /// checks for its `to` (not revoked, its queue not full); one that can't go is dropped
    /// and said in the log.
    fn bridge_down(&self, machine: &str, topic: String, mut msg: Msg) {
        let Some(m) = self.machine_by_topic(machine) else {
            return;
        };
        if !rumqttc::v5::mqttbytes::valid_topic(&topic) {
            return;
        }
        if let Err(e) = self.down_open(&m.fingerprint) {
            static SAID: std::sync::Mutex<idn_open_protocol::log::Throttle> = std::sync::Mutex::new(
                idn_open_protocol::log::Throttle::new(Duration::from_secs(60)),
            );
            SAID.lock_ok().log(
                &named_line(
                    self.0.cfg.log_name.as_deref(),
                    &format!("site manager: down to {machine}: {e} (dropped)"),
                ),
                "down messages dropped",
            );
            return;
        }
        msg.topic = topic;
        let it = Item::new(wire::OP_MESSAGE, KIND_MQTT, idn_mqtt::bridge_encode(&msg));
        if let Err(e) = self.send_down(&m.fingerprint, &it) {
            self.log(&format!("site manager: down to {machine}: {e}"));
        }
    }

    /// A command an application published to `idn/<machine>/cmd/<type>`: held on the
    /// volume (idn-site-manager.md §SM.6.3) and sent to the machine (waiting for it to connect until the
    /// message expires, 5 minutes by default), its answer published to the command's
    /// response topic. The command's item id is fixed when it arrives, so a machine that
    /// gets it twice (a Site Manager restart) runs it once.
    pub(super) async fn run_command(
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
    pub(super) fn resume_commands(&self) {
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

    pub(super) fn hold_command_pub(&self, h: &Held) -> io::Result<()> {
        self.hold_command(h)
    }

    pub(super) async fn run_held_pub(self, h: Held) {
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
    pub(super) fn cancel_updates_for(&self, fp: &str, by: &str) {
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
        self.held_all()
            .into_iter()
            .map(|h| {
                let kind = h.item().map(|i| i.kind).unwrap_or_default();
                serde_json::json!({
                    "id": h.id(), "machine": h.machine, "type": kind,
                    "deadline_ms": h.deadline_ms,
                })
            })
            .collect()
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

    async fn answer_command(
        &self,
        machine: &str,
        response_topic: &Option<String>,
        correlation: &Option<Vec<u8>>,
        (status, payload): (u8, Vec<u8>),
    ) {
        let Some(rt) = response_topic.clone() else {
            return;
        };
        let mut answer = Msg::new(&rt, payload, 1, false);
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

    /// A machine's request (§SM.11): published to `idn/<machine>/req/<type>` with the
    /// response topic `idn/<machine>/res/<id>`, and journalled as a `request` event (the
    /// API's event stream, `idn/site/events`); the first answer, on MQTT or through
    /// [`answer_request`](Self::answer_request), goes back. Waits 60 seconds for one.
    pub(super) async fn machine_request(&self, fp: &str, it: Item) -> (u8, Vec<u8>) {
        let Some(m) = self.machine(fp) else {
            return (wire::ST_UNKNOWN, Vec::new());
        };
        let id = it.id_hex();
        let (tx, rx) = tokio::sync::oneshot::channel();
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut w = self.0.answers.lock_ok();
            // Another machine's request waits under this id: it keeps it (the id is what
            // the application answers by).
            if w.get(&id).is_some_and(|a| a.fp != fp) {
                return (
                    wire::ST_REFUSED,
                    b"a request with this id is waiting already".to_vec(),
                );
            }
            // The same machine asking again (sent anew after its link came back): the
            // newer waits, the older's stream being gone.
            w.insert(
                id.clone(),
                Waiting {
                    fp: fp.to_owned(),
                    topic: m.topic.clone(),
                    serial,
                    tx,
                },
            );
        }
        let mut msg = Msg::new(
            &topic::request(&m.topic, &it.kind),
            it.payload.clone(),
            1,
            false,
        );
        msg.props.response_topic = Some(topic::response(&m.topic, &id));
        msg.props.correlation = Some(it.id.to_vec());
        msg.props.user = vec![
            ("id".into(), id.clone()),
            ("machine".into(), m.topic.clone()),
            ("time_ms".into(), it.time_ms.to_string()),
            ("tags".into(), tags_text(&m.tags)),
        ];
        let expires_ms = wire::now_ms() + 60_000;
        msg.props.expires_ms = Some(expires_ms);
        let _ = self.0.broker.publish(&msg);
        // The payload as JSON when it is JSON, else base64.
        let mut ev = serde_json::json!({
            "event": "request",
            "request": id,
            "machine": m.topic,
            "fingerprint": m.fingerprint,
            "name": m.name,
            "item_type": it.kind,
            "expires_ms": expires_ms,
        });
        match serde_json::from_slice::<serde_json::Value>(&it.payload) {
            Ok(j) => ev["payload"] = j,
            Err(_) => ev["payload_b64"] = b64(&it.payload).into(),
        }
        let me = self.clone();
        let _ = tokio::task::spawn_blocking(move || me.journal(ev)).await;
        match tokio::time::timeout(Duration::from_secs(60), rx).await {
            Ok(Ok(a)) => a,
            _ => {
                // Only this wait's own: the machine may have asked again meanwhile.
                let mut w = self.0.answers.lock_ok();
                if w.get(&id).is_some_and(|a| a.serial == serial) {
                    w.remove(&id);
                }
                drop(w);
                (
                    wire::ST_TIMEOUT,
                    b"the application didn't answer in time".to_vec(),
                )
            }
        }
    }
}

impl SiteManager {
    /// Answers machine request `id` (§SM.11: `POST /api/requests/{id}/answer`) with
    /// `status` (a link status: 0 is OK) and `payload`; false if it isn't waiting (answered
    /// already, timed out, or never asked).
    pub fn answer_request(&self, id: &str, status: u8, payload: Vec<u8>) -> bool {
        // (Taken out of the lock before it is sent.)
        let waiting = self.0.answers.lock_ok().remove(id);
        match waiting {
            Some(a) => a.tx.send((status, payload)).is_ok(),
            None => false,
        }
    }
}

/// A command held on the volume until it is answered or expires (idn-site-manager.md §SM.6.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Held {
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
    pub(super) fn own(m: &Machine, it: &Item, deadline_ms: i64) -> Held {
        Held {
            machine: m.topic.clone(),
            fingerprint: m.fingerprint.clone(),
            item: b64(store::encode(it)),
            response_topic: None,
            correlation: None,
            deadline_ms,
        }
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

/// What a batch of the inbox handed over came to ([`SiteManager::deliver_batch`]).
struct HandedOver {
    /// The last sequence dealt with, and the newest published.
    cursor: u64,
    published_upto: u64,
    /// Why it ended before its last item: the store can't be read now.
    stopped: Option<io::Error>,
}

/// The inbox is read again this long after the store couldn't be.
const READ_AGAIN_AFTER: Duration = Duration::from_secs(1);

/// The held items' fallback reading while a persistent session exists (a session
/// subscribing reads them at once).
const RESCAN_EVERY: Duration = Duration::from_secs(300);
/// With no persistent session (nothing would take what is held), the fallback reading
/// only for letting go of items past the hold.
const RESCAN_IDLE: Duration = Duration::from_secs(3600);

/// Whether the fallback reads the held items again, [`RESCAN_EVERY`] after the last
/// fallback: with a persistent session, yes; with none, once [`RESCAN_IDLE`] passed since
/// the last reading.
fn fallback_rescan(persistent: bool, since_last: Duration) -> bool {
    persistent || since_last >= RESCAN_IDLE
}

/// Whether inbox item `seq` is published as it is read: not published yet (to everyone),
/// or published already (`published_upto`) and a session subscribed since, when
/// `again_upto` was the newest published (to the persistent sessions, again). A held item
/// a fallback reading comes to is only looked at for the hold.
fn publish_now(seq: u64, published_upto: u64, again_upto: u64) -> bool {
    seq > published_upto || seq <= again_upto
}

/// The inbox fallback's timing: when it next comes due and when the held items were last
/// read from the start. Kept outside the deliver loop, so new items arriving don't restart
/// the wait.
struct Fallback {
    next: std::time::Instant,
    read: std::time::Instant,
}

impl Fallback {
    fn new(now: std::time::Instant) -> Self {
        Self {
            next: now + RESCAN_EVERY,
            read: now,
        }
    }

    fn due(&self, now: std::time::Instant) -> bool {
        now >= self.next
    }

    /// The held items are read from the start now (a session subscribed, or the fallback).
    fn read_all(&mut self, now: std::time::Instant) {
        self.read = now;
        self.next = now + RESCAN_EVERY;
    }

    /// The fallback came due: whether to read from the start. The next one is
    /// [`RESCAN_EVERY`] on either way.
    fn fire(&mut self, now: std::time::Instant, persistent: bool) -> bool {
        if fallback_rescan(persistent, now.saturating_duration_since(self.read)) {
            self.read_all(now);
            true
        } else {
            self.next = now + RESCAN_EVERY;
            false
        }
    }
}

#[cfg(test)]
mod rescan_tests {
    use super::*;

    /// With no persistent session the held items aren't read again at each fallback
    /// wait, only once the idle period passed; with one, they are.
    #[test]
    fn the_inbox_isnt_read_again_at_each_wait_with_no_session() {
        assert!(!fallback_rescan(false, RESCAN_EVERY));
        assert!(!fallback_rescan(
            false,
            RESCAN_IDLE - Duration::from_secs(1)
        ));
        assert!(fallback_rescan(false, RESCAN_IDLE));
        assert!(fallback_rescan(true, RESCAN_EVERY));
    }

    /// A machine's record that can't be read is not a machine that is gone: its item, and
    /// those after it, stay in the inbox and are handed over at the next try. One damaged
    /// leaves its own item only.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_item_stays_when_its_machines_record_cant_be_read() {
        let d = idn_common::testing::TempDir::new("idn-sm-inbox-unread");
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
        // (The delivery of its own ended: the batches here are handed over by hand.)
        sm.end_tasks();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let me = sm.clone();
        tokio::task::spawn_blocking(move || {
            let sm = me;
            let machine = |fp: &str, name: &str| Machine {
                fingerprint: fp.to_owned(),
                name: name.into(),
                topic: name.into(),
                tags: BTreeMap::new(),
                enrolled_ms: 0,
                last_seen_ms: 0,
                version: String::new(),
                carrier: String::new(),
                revoked: false,
                left: false,
                online: None,
            };
            let (a, b, gone) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
            for (fp, name) in [(&a, "booth"), (&b, "stage")] {
                let rec = serde_json::to_vec(&machine(fp, name)).unwrap();
                sm.0.store
                    .write(|w| w.insert(MACHINES, fp.as_str(), rec.as_slice()))
                    .unwrap();
            }
            // (Values: done once handed over, whoever listens.)
            let value = || {
                let v = r#"[{"name": "line/speed", "value": 1, "time_ms": 1, "quality": "good"}]"#;
                Item::new(wire::OP_VALUES, "values", v.as_bytes().to_vec())
            };
            for fp in [&a, &gone, &b, &a] {
                sm.store_all(fp, vec![value()]).unwrap();
            }
            let inbox = || sm.inbox(0, 256).unwrap();
            let left = || inbox().iter().map(|i| i.1.clone()).collect::<Vec<_>>();
            let first = inbox()[0].0;
            // The connection is lost between the inbox's read and the second machine's.
            let lost = |fp: &str| {
                if fp == b {
                    Err(io::Error::new(io::ErrorKind::ConnectionReset, "lost"))
                } else {
                    sm.find_machine(fp)
                }
            };
            let h = sm.deliver_batch(inbox(), 0, 0, 0, &lost);
            assert!(h.stopped.is_some());
            assert_eq!((h.cursor, h.published_upto), (first + 1, first));
            // (The first handed over, the one of a machine that is gone let go.)
            assert_eq!(left(), [b.clone(), a.clone()]);
            // Damaged: its item stays, the one after it goes.
            sm.0.store
                .write(|w| w.insert(MACHINES, b.as_str(), &b"{"[..]))
                .unwrap();
            assert_eq!(
                sm.find_machine(&b).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(sm.find_machine(&gone).unwrap().is_none());
            let find = |fp: &str| sm.find_machine(fp);
            let h2 = sm.deliver_batch(inbox(), h.cursor, h.published_upto, 0, &find);
            assert!(h2.stopped.is_none());
            assert_eq!(h2.cursor, first + 3);
            assert_eq!(left(), std::slice::from_ref(&b));
            // Read again: handed over.
            let rec = serde_json::to_vec(&machine(&b, "stage")).unwrap();
            sm.0.store
                .write(|w| w.insert(MACHINES, b.as_str(), rec.as_slice()))
                .unwrap();
            let h = sm.deliver_batch(inbox(), h.cursor, h.published_upto, 0, &find);
            assert!(h.stopped.is_none());
            assert!(left().is_empty());
        })
        .await
        .unwrap();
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

    /// A held item is published again only in the reading after a session subscribed,
    /// never at each fallback reading.
    #[test]
    fn a_held_item_is_published_again_only_after_a_subscription() {
        // Not published yet: published.
        assert!(publish_now(11, 10, 0));
        // Published already, no session subscribed since (a fallback reading): not again.
        assert!(!publish_now(5, 10, 0));
        assert!(!publish_now(10, 10, 0));
        // A session subscribed when 8 was the newest published: up to 8 again; 9 and 10,
        // published to everyone after it subscribed, not.
        assert!(publish_now(1, 10, 8));
        assert!(publish_now(8, 10, 8));
        assert!(!publish_now(9, 10, 8));
    }

    /// New items every second (each a pass of the deliver loop) don't hold the fallback
    /// off: with a persistent session it fires every [`RESCAN_EVERY`], with none (the
    /// idle reading that lets expired items go) once [`RESCAN_IDLE`] passed.
    #[test]
    fn the_fallback_fires_however_busy_the_site_is() {
        for (persistent, limit) in [(true, RESCAN_EVERY), (false, RESCAN_IDLE)] {
            let t0 = std::time::Instant::now();
            let mut fb = Fallback::new(t0);
            let mut fired = None;
            for s in 1..=2 * RESCAN_IDLE.as_secs() {
                let now = t0 + Duration::from_secs(s);
                if fb.due(now) && fb.fire(now, persistent) {
                    fired = Some(now - t0);
                    break;
                }
            }
            assert_eq!(fired, Some(limit), "persistent: {persistent}");
        }
    }
}

#[cfg(test)]
mod bridge_tests {
    use super::*;

    fn press() -> Machine {
        Machine {
            fingerprint: "ab".repeat(32),
            name: "Press 1".into(),
            topic: "press-1".into(),
            tags: BTreeMap::new(),
            enrolled_ms: 0,
            last_seen_ms: 0,
            version: String::new(),
            carrier: String::new(),
            revoked: false,
            left: false,
            online: None,
        }
    }

    /// The topic of each kind of item a machine sends, letter for letter: programs
    /// subscribe to them.
    #[test]
    fn each_kind_of_item_has_its_topic() {
        let m = press();
        let topics = |op: u8, kind: &str, payload: &[u8]| -> Vec<String> {
            SiteManager::to_mqtt(&m, 5, &Item::new(op, kind, payload.to_vec()), "")
                .into_iter()
                .map(|msg| msg.topic)
                .collect()
        };
        let vals = br#"[{"name": "line//speed", "value": 1, "time_ms": 1, "quality": "good"},
            {"name": "health/file/a+b #1/bytes", "value": 1, "time_ms": 1, "quality": "good"}]"#;
        assert_eq!(
            topics(wire::OP_VALUES, "values", vals),
            [
                "idn/press-1/v/line/speed",
                "idn/press-1/v/health/file/a%2Bb %231/bytes"
            ]
        );
        assert_eq!(
            topics(wire::OP_MESSAGE, "batch.ticket", b"{}"),
            ["idn/press-1/m/batch.ticket"]
        );
        assert_eq!(topics(wire::OP_FILE, "scan", b"x"), ["idn/press-1/f/scan"]);
    }

    /// A machine's bridged message can't speak for the Site Manager: its own `machine`,
    /// `fingerprint`, `tags`, `id` and times are replaced, its other user properties kept,
    /// and its response topic and correlation data dropped.
    #[test]
    fn a_bridged_message_carries_only_the_site_managers_word() {
        let m = press();
        let mut local = Msg::new("line/speed", b"12".to_vec(), 1, false);
        local.props.user = vec![
            ("machine".into(), "other".into()),
            ("fingerprint".into(), "00".repeat(32)),
            ("tags".into(), "plant=XX".into()),
            ("id".into(), "made-up".into()),
            ("time_ms".into(), "1".into()),
            ("arrived_ms".into(), "1".into()),
            ("unit".into(), "m/s".into()),
        ];
        local.props.response_topic = Some(idn_mqtt::topic::SITE_EVENTS.into());
        local.props.correlation = Some(b"x".to_vec());
        let it = Item::new(wire::OP_MESSAGE, KIND_MQTT, idn_mqtt::bridge_encode(&local));
        let out = SiteManager::to_mqtt(&m, 5, &it, "plant=PD");
        assert_eq!(out.len(), 1);
        let msg = &out[0];
        assert_eq!(msg.topic, "idn/press-1/local/line/speed");
        assert!(msg.props.response_topic.is_none());
        assert!(msg.props.correlation.is_none());
        let user = &msg.props.user;
        let one = |k: &str| {
            let v: Vec<&String> = user
                .iter()
                .filter(|(n, _)| n == k)
                .map(|(_, v)| v)
                .collect();
            assert_eq!(v.len(), 1, "{k}: {user:?}");
            v[0].clone()
        };
        assert_eq!(one("machine"), "press-1");
        assert_eq!(one("fingerprint"), m.fingerprint);
        assert_eq!(one("tags"), "plant=PD");
        assert_eq!(one("id"), it.id_hex());
        assert_eq!(one("arrived_ms"), "5");
        assert_eq!(one("unit"), "m/s");
    }
}
