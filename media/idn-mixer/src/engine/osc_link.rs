//! Who is on the desk's OSC port (§M.38): the senders it listens to and the subscribers,
//! as the OSC port serving the desk keeps them ([`crate::osc::Port`]), for `osc_clients`
//! and the state's `osc`.

use super::*;

impl Console {
    /// Who is on the desk's OSC port (§M.38, `osc_clients`): `{"port", "clients": [{"address",
    /// "port", "first_heard", "last_heard", "ago_s", "messages", "last", "subscriber",
    /// "meters", "subscribed_for_s", "held"}], "refused": [{"address", "last_heard",
    /// "ago_s", "messages"}]}`, times in Unix ms. With OSC off: `{"port": null, "clients":
    /// [], "refused": []}`.
    pub fn osc_clients(&self) -> Value {
        self.shared.osc.clients()
    }

    /// The desk's handle on the OSC port serving it ([`crate::osc::Osc`] sets it).
    pub(crate) fn osc_port(&self) -> &crate::osc::Port {
        &self.shared.osc
    }

    /// How long the OSC port remembers a sender after its last message, unless it
    /// subscribes (the desk's `osc_client_keep_s`).
    pub(crate) fn osc_client_keep(&self) -> Duration {
        Duration::from_secs(self.shared.desk.lock_ok().settings().osc_client_keep_s)
    }

    /// The state's `osc`: `{"port", "clients", "subscribers"}` (counts; the port null with
    /// OSC off).
    pub(super) fn osc_state(&self) -> Value {
        self.shared.osc.counts()
    }
}
