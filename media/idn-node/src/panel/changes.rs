//! Changes from the panel: its settings and the routing matrix's routes.

use super::*;
use crate::refused::Refusal;

impl State {
    /// `{receiver, changes: [{ch, tx, tx_ch}]}`, applied together; `tx: ""` clears.
    pub(super) fn set_routes(&self, body: &[u8]) -> Result<(), Refusal> {
        use idn_open_protocol::node::routing::RouteChange;
        let v: Value = serde_json::from_slice(body).map_err(|e| format!("bad JSON: {e}"))?;
        let receiver = v
            .get("receiver")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let mut changes = Vec::new();
        for c in v
            .get("changes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let num = |k: &str| {
                c.get(k)
                    .and_then(Value::as_u64)
                    .filter(|&n| n < 256)
                    .map(|n| n as u16)
            };
            let ch = num("ch").ok_or("each change needs ch, 0 to 255")?;
            let tx = c
                .get("tx")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let to = if tx.is_empty() {
                None
            } else {
                Some((tx, num("tx_ch").ok_or("each route needs tx_ch, 0 to 255")?))
            };
            changes.push(RouteChange {
                receiver: receiver.clone(),
                ch,
                to,
            });
        }
        if receiver.is_empty() || changes.is_empty() {
            return Err("give a receiver and at least one change".into());
        }
        self.core
            .apply_routes(&changes, false)
            .map_err(Refusal::from)
    }

    /// The panel's settings (`POST settings`), read by the settings' table
    /// (`crate::server::change_from_panel`). `limited`: a session from a token a program
    /// asked for while programs need approval: who may use the Node, its LAN
    /// password, site, passphrase and Site Manager are refused.
    pub(super) fn settings(&self, body: &[u8], limited: bool) -> Result<(), Refusal> {
        let v: Value = serde_json::from_slice(body).map_err(|e| format!("bad JSON: {e}"))?;
        let c = crate::server::change_from_panel(&v, limited)?;
        self.core.set(c).map_err(Refusal::from)
    }
}
