//! The panel's longer changes, for `State::change`: a request approved, a machine's
//! settings, a receiver's latency, audio routes.

use super::*;
use crate::machine_ops::node_refusal;

/// What `approve` and `deny` name.
enum RequestId {
    /// A machine asking on the LAN.
    Lan(u64),
    /// The enrolment token a machine waits on.
    Token(String),
}

/// The waiting request `id` names in the body `b`: a number is one on the LAN, anything else
/// an enrolment token's.
fn request_id(b: &Value) -> Result<RequestId, SiteError> {
    let id = text_in(b, "id").unwrap_or_default();
    let id = id.trim();
    match id.parse() {
        // (A token's id is 16 hex digits, now and then all of them 0 to 9.)
        Ok(n) if id.len() < 16 => Ok(RequestId::Lan(n)),
        Ok(_) => Ok(RequestId::Token(id.to_owned())),
        Err(_) if id.is_empty() => Err("no request".into()),
        Err(_) => Ok(RequestId::Token(id.to_owned())),
    }
}

impl State {
    /// `approve`: a waiting request approved, the machine named as asked (its Node
    /// named too, once it is in).
    /// (`id` that of a waiting enrolment token: the machine that asked with it admitted, by
    /// the name its token or itself gave.)
    pub(super) fn change_approve(&self, b: &Value) -> Result<(), SiteError> {
        let a = &self.authority;
        let id = match request_id(b)? {
            RequestId::Lan(id) => id,
            RequestId::Token(id) => return self.token_decided(&id, true),
        };
        // Named as it is approved (a client's Site page): the name sent to the machine
        // once it is in.
        // (Cleaned as the certificate's: the Node gets the same name.)
        let named = text_in(b, "name")
            .map(|n| idn_authority::Authority::clean_name(&n))
            .filter(|n| !n.is_empty());
        let fp = a
            .pending()
            .into_iter()
            .find(|p| p.id == id)
            .map(|p| p.fingerprint);
        // The certificate carries the name (the site's records and the machine's
        // own); its Node, if it has one, is named too.
        a.approve(id, named.as_deref())?;
        self.lists_changed();
        if let (Some(name), Some(fp)) = (named, fp) {
            // (Not keeping the site open meanwhile: holding the authority, the
            // thread kept the site's database open for 10 s after a stop when
            // the machine has no Node to name, and a start right after failed.)
            let a2 = a.downgrade();
            let log_name = self.log_name.clone();
            let naming = move || {
                // (It joins first: a few tries while it connects.)
                let mut no_node = 0;
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_secs(1));
                    let Some(a2) = a2.upgrade() else { return };
                    // A machine with no Node (a program joined by itself) has
                    // none to name: connected for three tries with no Node's
                    // report, it is left (a Node reports as it connects).
                    if !a2.node_online(&fp)
                        && a2.devices().iter().any(|d| d.fingerprint == fp && d.online)
                    {
                        no_node += 1;
                        if no_node >= 3 {
                            return;
                        }
                        continue;
                    }
                    if let Ok(r) =
                        a2.set_node(&fp, &[("name", name.as_str())], Duration::from_secs(5))
                        && r.attr("ok") == Some("true")
                    {
                        crate::link::server::log_as(
                            log_name.as_deref(),
                            &format!(
                                "site manager: {} named {name:?}",
                                fp.get(..16).unwrap_or(&fp)
                            ),
                        );
                        return;
                    }
                }
            };
            let _ = std::thread::Builder::new()
                .name("idn-site-naming".into())
                .spawn(naming);
        }
        Ok(())
    }

    /// `deny`: a waiting request denied, or the machine waiting on an enrolment token
    /// refused.
    pub(super) fn change_deny(&self, b: &Value) -> Result<(), SiteError> {
        match request_id(b)? {
            RequestId::Lan(id) => self.authority.deny(id)?,
            RequestId::Token(id) => return self.token_decided(&id, false),
        }
        self.lists_changed();
        Ok(())
    }

    /// The machine waiting on enrolment token `id` admitted or refused, over the link.
    fn token_decided(&self, id: &str, admit: bool) -> Result<(), SiteError> {
        let link = self.link_side.lock_ok().clone();
        // (Without the link there are no tokens, so none so named either.)
        match link.map(|l| l.decide_waiting(id, admit)).transpose()? {
            Some(true) => Ok(()),
            _ => Err(Code::NotFound.why("no request")),
        }
    }

    /// `node`: a machine's settings checked and sent to it.
    pub(super) fn change_node(&self, b: &Value) -> Result<(), SiteError> {
        let a = &self.authority;
        let s = |k: &str| text_in(b, k).unwrap_or_default();
        let fp = s("fingerprint");
        // A key that is no setting of this command is refused (it was dropped,
        // and the answer said done).
        if let Some(o) = b.as_object()
            && let Some(k) = o.keys().find(|k| !node_key(k))
        {
            return Err(
                format!("{k}: not a machine setting here ({})", NODE_KEYS.join(", ")).into(),
            );
        }
        let mut attrs: Vec<(String, String)> = Vec::new();
        for k in ["name", "interface"] {
            if let Some(v) = text_in(b, k) {
                attrs.push((k.to_owned(), v.trim().to_owned()));
            }
        }
        if let Some(v) = flag_in(b, "require") {
            attrs.push(("require".into(), v.to_string()));
        }
        // Locked to the site (N4, idn-site-manager.md §SM.3): settings and routes from here only.
        if let Some(v) = flag_in(b, "site_lock") {
            attrs.push(("site_lock".into(), v.to_string()));
        }
        // The machine's video settings (idn-node.md §N.13); "" unsets one.
        for k in idn_open_protocol::node::video::KEYS {
            if let Some(v) = text_in(b, &format!("video_{k}")) {
                let mut check = idn_open_protocol::node::video::VideoSettings::default();
                check.set(k, &v).map_err(|e| e.to_string())?;
                attrs.push((format!("video.{k}"), v.trim().to_owned()));
            }
        }
        // The site clock (idn-clock.md §C.5): on/off, domain, priority1 ("" automatic).
        if let Some(v) = flag_in(b, "clock") {
            attrs.push(("clock".into(), if v { "on" } else { "off" }.into()));
        }
        if let Some(v) = text_in(b, "clock_protocol") {
            let v = v.trim().to_owned();
            if !v.is_empty() && idn_open_protocol::ptp::Protocol::parse(&v).is_none() {
                return Err("clock_protocol: auto, v2, v1 or both".into());
            }
            attrs.push(("clock_protocol".into(), v));
        }
        for k in ["clock_domain", "clock_priority"] {
            if let Some(v) = text_in(b, k) {
                let v = v.trim().to_owned();
                if !v.is_empty() && v.parse::<u8>().is_err() {
                    return Err(format!("{k}: a number from 0 to 255").into());
                }
                attrs.push((k.into(), v));
            }
        }
        // The clocks it may follow; empty: any.
        if let Some(v) = text_in(b, "clock_leader") {
            let v = v.trim().to_owned();
            idn_open_protocol::ptp::parse_leaders(&v).map_err(|e| format!("clock_leader: {e}"))?;
            attrs.push(("clock_leader".into(), v));
        }
        // The machine's own sample rate (idn-node.md §N.40); empty: the site's.
        if let Some(v) = text_in(b, "audio_rate") {
            let v = v.trim().to_owned();
            if !v.is_empty() && idn_open_protocol::node::rate::parse(&v).is_none() {
                return Err("audio_rate: 44100, 48000 or 96000 (empty: the site's)".into());
            }
            attrs.push(("audio_rate".into(), v));
        }
        // The panels' simple-mode PIN (idn-node.md §N.20): set, wiped, the site's.
        // "none" is no PIN, as apply, copy and templates take it; empty
        // is unchanged.
        let pin = text_in(b, "pin")
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());
        let pin_none = pin
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("none"));
        if flag_in(b, "pin_off") == Some(true) || pin_none {
            attrs.push(("panel_pin".into(), String::new()));
        } else if let Some(p) = pin {
            if !(4..=32).contains(&p.chars().count()) {
                return Err("the PIN: 4 to 32 characters".into());
            }
            attrs.push((
                "panel_pin".into(),
                web::hash_password(&p).map_err(|e| e.to_string())?,
            ));
        }
        if let Some(v) = flag_in(b, "pin_site_only") {
            attrs.push(("panel_site_only".into(), v.to_string()));
        }
        if flag_in(b, "lan_off") == Some(true) {
            attrs.push(("lan_password".into(), String::new()));
        } else if let Some(p) = text_in(b, "lan_password").filter(|p| !p.is_empty()) {
            // The one minimum for a new password.
            web::PasswordGate::check_password_rules(&p)?;
            attrs.push((
                "lan_password".into(),
                web::hash_password(&p).map_err(|e| e.to_string())?,
            ));
        }
        let refs: Vec<(&str, &str)> = attrs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        match a.set_node(&fp, &refs, Duration::from_secs(5)) {
            Ok(reply) if reply.attr("ok") == Some("true") => {
                self.log(&format!(
                    "panel: settings sent to {}",
                    fp.get(..16).unwrap_or(&fp)
                ));
                Ok(())
            }
            Ok(reply) => Err(node_refusal(&reply, "the machine refused")),
            Err(e) => Err(self.ways().not_reached(&fp, e).into()),
        }
    }

    /// `receiver_latency`: a receiver's latency on one machine, sent to it.
    pub(super) fn change_receiver_latency(&self, v: &Value) -> Result<(), SiteError> {
        let a = &self.authority;
        let s = |k: &str| text_in(v, k).unwrap_or_default();
        let ms = latency_of(v)?;
        let (fp, receiver) = (s("fingerprint"), s("receiver"));
        match a.latency_node(&fp, &receiver, ms, Duration::from_secs(5)) {
            Ok(reply) if reply.attr("ok") == Some("true") => {
                self.log(&format!(
                    "panel: latency of {receiver} on {}: {}",
                    fp.get(..16).unwrap_or(&fp),
                    ms.map_or("the program's own".into(), |m| format!("{m} ms"))
                ));
                Ok(())
            }
            Ok(reply) => Err(node_refusal(&reply, "the machine refused")),
            Err(e) => Err(self.ways().not_reached(&fp, e).into()),
        }
    }

    /// `route`: audio route changes for one receiver, sent to its machine.
    pub(super) fn change_route(&self, v: &Value) -> Result<(), SiteError> {
        let a = &self.authority;
        let s = |k: &str| text_in(v, k).unwrap_or_default();
        let fp = s("fingerprint");
        let receiver = v
            .get("receiver")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned();
        let mut changes = Vec::new();
        for c in v
            .get("changes")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
        {
            let num = |k: &str| {
                c.get(k)
                    .and_then(|x| x.as_u64())
                    .filter(|&n| n < 256)
                    .map(|n| n as u16)
            };
            let ch = num("ch").ok_or("each change needs ch, 0 to 255")?;
            let tx = c
                .get("tx")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_owned();
            let to = if tx.is_empty() {
                None
            } else {
                Some((tx, num("tx_ch").ok_or("each route needs tx_ch, 0 to 255")?))
            };
            changes.push(idn_open_protocol::node::routing::RouteChange {
                receiver: receiver.clone(),
                ch,
                to,
            });
        }
        if receiver.is_empty() || changes.is_empty() {
            return Err("give a receiver and at least one change".into());
        }
        match a.route_node(&fp, &changes, Duration::from_secs(5)) {
            Ok(reply) if reply.attr("ok") == Some("true") => {
                self.log(&format!(
                    "panel: {} route change(s) for {receiver} on {}",
                    changes.len(),
                    fp.get(..16).unwrap_or(&fp)
                ));
                Ok(())
            }
            Ok(reply) => Err(node_refusal(&reply, "the machine refused")),
            Err(e) => Err(self.ways().not_reached(&fp, e).into()),
        }
    }
}
