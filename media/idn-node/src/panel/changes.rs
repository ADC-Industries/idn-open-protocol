//! Changes from the panel: its settings.

use super::*;
use crate::refused::Refusal;

impl State {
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
