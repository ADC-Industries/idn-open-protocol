//! Each program's web guard in one table: the token audience a `TokenCheck` is made for
//! (one of `trust::token::ENGINES`), the header a change over HTTP must carry and the
//! session cookie. Programs take their names from here; a test
//! (`trust/token/guards.rs`) holds what is still written out in sources to it.

/// One program's guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guard {
    /// The token audience (`None`: not an engine tokens are made for).
    pub engine: Option<&'static str>,
    /// The header a change over HTTP must carry.
    pub header: &'static str,
    /// Its session cookie (`None`: none).
    pub cookie: Option<&'static str>,
}

impl Guard {
    /// The token audience. Only for a guard that has one (a const below says so).
    pub const fn token(&self) -> &'static str {
        match self.engine {
            Some(e) => e,
            None => panic!("this program takes no engine tokens"),
        }
    }

    /// The session cookie. Only for a guard that has one.
    pub const fn session(&self) -> &'static str {
        match self.cookie {
            Some(c) => c,
            None => panic!("this program has no session cookie"),
        }
    }
}

/// The desk (its engine is `desk`; its header and cookie still say mixer).
pub const DESK: Guard = Guard {
    engine: Some("desk"),
    header: "X-IDN-Mixer",
    cookie: Some("idn_mixer"),
};
/// The switcher.
pub const SWITCHER: Guard = Guard {
    engine: Some("switcher"),
    header: "X-IDN-Switcher",
    cookie: Some("idn_switcher"),
};
/// The display service.
pub const DISPLAY: Guard = Guard {
    engine: Some("display"),
    header: "X-IDN-Display",
    cookie: Some("idn_display"),
};
/// IDN Data.
pub const DATA: Guard = Guard {
    engine: Some("data"),
    header: "X-IDN-Data",
    cookie: Some("idn_data"),
};
/// The Node's LAN panel.
pub const NODE: Guard = Guard {
    engine: Some("node"),
    header: "X-IDN-Node",
    cookie: Some("idn_node_lan"),
};
/// The Site Manager (it checks the Node's header).
pub const SITE: Guard = Guard {
    engine: None,
    header: "X-IDN-Node",
    cookie: Some("idn_site"),
};
/// The WHEP viewer.
pub const VIEW: Guard = Guard {
    engine: None,
    header: "X-IDN-View",
    cookie: Some("idn_view"),
};
/// IDN Voice.
pub const VOICE: Guard = Guard {
    engine: None,
    header: "X-IDN-Voice",
    cookie: Some("idn_voice"),
};
/// The OBS plugin's local API (its outputs' settings).
pub const OBS: Guard = Guard {
    engine: None,
    header: "X-IDN-OBS",
    cookie: None,
};

/// Every guard.
pub const ALL: &[Guard] = &[DESK, SWITCHER, DISPLAY, DATA, NODE, SITE, VIEW, VOICE, OBS];
