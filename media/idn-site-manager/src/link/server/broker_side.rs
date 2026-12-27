//! The application server's side (the MQTT broker, idn-site-manager.md §SM.6): machines as topics, their
//! status and the site's events, what they sent as messages, commands and requests.

use super::*;
use idn_mqtt::topic;

mod commands;
mod delivery;
mod requests;

pub(super) use commands::Held;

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
        let mut msgs = Vec::new();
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
            if self.retained_fits(fp, &level, &msg) {
                msgs.push(msg);
            }
        }
        if !msgs.is_empty() {
            self.0.broker.publish_all(&msgs);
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
                    saved,
                } => {
                    // (Its reads and its commit off the runtime's workers, one after
                    // another as they came.)
                    let me = self.clone();
                    let held =
                        tokio::task::spawn_blocking(move || me.bridge_down(&machine, topic, msg))
                            .await
                            .unwrap_or(false);
                    saved.done(held);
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
    /// and said in the log. False when it couldn't be kept and may be sent again (one dropped on
    /// purpose is taken: sending it again would end the same way).
    fn bridge_down(&self, machine: &str, topic: String, mut msg: Msg) -> bool {
        let Some(m) = self.machine_by_topic(machine) else {
            return true;
        };
        if !rumqttc::v5::mqttbytes::valid_topic(&topic) {
            return true;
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
            return true;
        }
        msg.topic = topic;
        let it = Item::new(wire::OP_MESSAGE, KIND_MQTT, idn_mqtt::bridge_encode(&msg));
        if let Err(e) = self.send_down(&m.fingerprint, &it) {
            self.log(&format!("site manager: down to {machine}: {e}"));
            return false;
        }
        true
    }
}

/// The inbox is read again this long after the store couldn't be.
const READ_AGAIN_AFTER: Duration = Duration::from_secs(1);

#[cfg(test)]
mod bridge_tests {
    use super::*;

    /// A Site Manager with nothing running that hands the inbox over by itself.
    pub(super) async fn quiet(dir: &std::path::Path) -> SiteManager {
        let sm = SiteManager::start(Config {
            data_dir: dir.to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        sm.end_tasks();
        tokio::time::sleep(Duration::from_millis(200)).await;
        sm
    }

    pub(super) fn press() -> Machine {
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

    /// A held command is listed as the Node.js binding's types say.
    #[test]
    fn a_held_command_is_listed_as_the_binding_says() {
        let it = Item::new(wire::OP_MESSAGE, "press.stop", b"{}".to_vec());
        let v = Held::own(&press(), &it, 9).view();
        assert_eq!(crate::dts::interface("HeldCommand"), crate::dts::keys(&v));
        assert_eq!(v["id"], it.id_hex());
        assert_eq!(v["type"], "press.stop");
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
