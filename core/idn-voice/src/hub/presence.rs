//! Presence and status: who is on, the `hello` a session is sent, user settings, the hub's status.

use super::*;

impl Hub {
    /// The site users on (handsets are in [`Self::handsets_on`], people of the site's
    /// program in [`Self::people_on`], by their key).
    fn presence(st: &State) -> Vec<String> {
        let set: BTreeSet<&str> = st
            .sessions
            .values()
            .filter(|s| {
                s.who.user
                    && s.who.feed.is_none()
                    && s.who.handset.is_none()
                    && s.who.person.is_none()
            })
            .map(|s| s.who.name.as_str())
            .collect();
        set.into_iter().map(str::to_owned).collect()
    }

    /// The handsets on now, each with its driver (§V.13) and whether who it is now (its
    /// driver, else the handset itself) has the dispatch permission.
    fn handsets_on(st: &State) -> Vec<Value> {
        let mut seen = BTreeSet::new();
        st.sessions
            .values()
            .filter_map(|s| {
                let h = s.who.handset.as_ref()?;
                seen.insert(h.id.as_str()).then(|| {
                    json!({
                        "id": h.id, "name": h.name, "key": s.who.key(),
                        "driver": h.driver.as_ref().map(|d| json!({"id": d, "name": s.who.name})),
                        "dispatch": is_dispatch(&s.who, &st.settings),
                        "state": if s.away.is_some() { "reconnecting" } else { "on" },
                    })
                })
            })
            .collect()
    }

    /// Who is on changed: the presence list goes at the next tick ([`Self::send_presence`]).
    pub(super) fn presence_changed(st: &mut State) {
        st.presence_dirty = true;
    }

    /// The presence list to every signed-in session and the site's broker.
    pub(super) fn send_presence(&self, st: &State) {
        let p = Self::presence(st);
        let h = Self::handsets_on(st);
        let people = Self::people_on(st);
        // Signed-in sessions only: a guest (no account) learnt the site's account names
        // as they came and went (the HTTP lists are admins' already).
        for s in st.sessions.values().filter(|s| s.who.user) {
            send(
                s,
                json!({"t": "presence", "users": p, "handsets": h, "people": people}),
            );
        }
        self.host.publish(
            "presence",
            &json!({"users": p, "handsets": h, "people": people, "time_ms": now_ms()}),
            true,
        );
    }

    /// The `hello` a session is sent on connecting, and again when its identity changes
    /// (a handset's driver, §V.13).
    pub(super) fn hello(
        st: &State,
        id: Sid,
        who: &Who,
        settings: &UserSettings,
        dispatch: bool,
    ) -> Value {
        let joined: Vec<Value> = st
            .sessions
            .get(&id)
            .map(|s| {
                s.channels
                    .iter()
                    .map(|(c, talk)| json!({"channel": c, "may_talk": talk}))
                    .collect()
            })
            .unwrap_or_default();
        json!({
            "t": "hello", "sid": id,
            "me": {
                "name": who.name, "key": who.key(), "user": who.user, "admin": who.admin,
                "dispatch": dispatch, "roles": who.roles,
                "handset": who.handset.as_ref().map(|h| json!({"id": h.id, "name": h.name})),
                "driver": who.handset.as_ref().and_then(|h| h.driver.as_ref())
                    .map(|d| json!({"id": d, "name": who.name})),
                "person": who.person.as_ref().map(|p| json!({"id": p.id, "name": who.name})),
                "talk_default": people::talk_default_id(st, who),
            },
            "features": Self::features(st, who),
            "channels": Self::channel_list(st, who),
            "joined": joined,
            "users": if who.user { Self::presence(st) } else { Vec::new() },
            "settings": people::settings_json(who, settings),
            "link": Self::link_block(st),
            // How the site's sound travels (§V.8): the default mode and frame size (each
            // channel's own in its list entry; a talk's in `talking`).
            "latency": st.settings.latency.as_str(),
            "frame_ms": st.settings.latency.frame_ms(),
        })
    }

    /// `hello`'s `link` block as it is now: sent as a `link` message to the sessions on
    /// the WebSocket when the site's `link` setting changes (§V.14).
    pub(crate) fn link_now(&self) -> Value {
        Self::link_block(&self.st.lock_ok())
    }

    /// The `settings` message the sessions are sent when the site's sound settings
    /// change (§V.8): the site's latency mode and frame size (the default of channels
    /// without their own) and `hello`'s `link` block.
    pub(super) fn site_settings_message(st: &State) -> Value {
        json!({
            "t": "settings",
            "latency": st.settings.latency.as_str(),
            "frame_ms": st.settings.latency.frame_ms(),
            "link": Self::link_block(st),
        })
    }

    /// `hello`'s `link`: the site's timings, and where Voice's QUIC is (§V.14), `null`
    /// where it isn't offered.
    fn link_block(st: &State) -> Value {
        let mut l = st.settings.link();
        l["quic"] = match st.link_offer_now() {
            Some(o) if st.settings.link => json!(o),
            _ => Value::Null,
        };
        l
    }

    // ---- settings

    /// A user's own choice of who may talk to them straight away.
    pub fn set_instant_from(&self, id: Sid, from: InstantFrom) -> Result<(), Refusal> {
        let who = self.who(id).ok_or_else(gone)?;
        if !who.user {
            return Err(Code::NotAllowed.why("guests have no settings"));
        }
        // (Fixed by the site's program with the assignment.)
        if who.direct.instant_from.is_some() {
            return Err(Code::NotAllowed.why("set by your organisation"));
        }
        // (Their switches are in the same record: read and written as one change.)
        let _admin = self.admin.lock_ok();
        // (Not read: refused, or the write would erase the switches.)
        let kept = self.store.try_user_settings(who.key())?.switches;
        let own = UserSettings {
            instant_from: from,
            switches: Self::switches_now(&self.st.lock_ok(), who.key(), kept),
        };
        self.store.put_user_settings(who.key(), &own)?;
        Ok(())
    }

    pub fn status(&self) -> Value {
        // (Read before the lock: the recordings' sender has its own.)
        let recordings = self.recordings_status();
        let writes = self.store.write_status();
        let (settings_error, set_aside) = (self.settings_error(), self.set_aside());
        let site = self.host.site_state();
        let mut st = self.st.lock_ok();
        let guests_unrecorded = Self::guest_limits_reached(&mut st);
        let mut out = json!({
            "sessions": st.sessions.len(),
            "users": Self::presence(&st),
            "talking": st.sessions.values().filter(|s| s.talk.is_some()).count(),
            "calls": st.calls.len(),
            "channels": st.channels.len(),
            "handsets": Self::handsets_on(&st),
            "people": Self::people_on(&st),
            "frames_dropped": st.frames_dropped,
            "datagrams_dropped": self.datagrams_dropped(),
            "stream_sound_dropped": self.stream_sounds_dropped(),
            "data_dropped": self.data.dropped.load(Ordering::Relaxed),
            "frame_bytes": self.budget.used(),
            "budget_dropped": self.budget.dropped.load(std::sync::atomic::Ordering::Relaxed),
            "sos": st.alerts.values().map(sos::Alert::json).collect::<Vec<_>>(),
            "recordings": recordings,
            "recordings_cut_short": self.recordings_cut_short(),
            "guests_unrecorded": guests_unrecorded,
            "set_aside": set_aside,
            "store": writes,
            "records_unread": self.store.records_unread(),
            "settings_error": settings_error,
        });
        // (Only where Voice is a program of its own.)
        if let Some(site) = site {
            out["site"] = site;
        }
        out
    }
}
