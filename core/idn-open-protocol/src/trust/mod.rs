//! Site trust (`secure/2`, spec/extensions/idn-extensions.md §E.10): per-device
//! certificates from a site authority in the Discovery Server, with approve, deny and
//! revoke.

mod authority;
#[doc(hidden)]
pub mod options;
pub mod pki;
#[doc(hidden)]
pub mod proto;
pub mod token;
pub use authority::{
    ALERTS, AlertEntry, Authority, AuthorityConfig, AuthorityEvent, EnrolledDevice, JoinRequest,
    KeyGrant, KeyRequest, KeyStatus, NodeReport, NodeTraffic,
};
pub use proto::{
    MAX_REMOTE_PAYLOAD, MAX_REMOTE_TEXT, check_remote_text, remote_payload_size, remote_text_size,
    same_code, show_code,
};
pub mod codes;
pub use codes::normalize as normalize_join_code;
mod join_code;
pub use join_code::{IssuedCode, JOIN_MODE_KEY, JoinCodeInfo, JoinMode};
mod device;
pub mod pair;
pub use device::{
    DeviceRole, DirEntry, Enrollment, EnrollmentConfig, NodeMachine, PairLease, TrustState,
    install_issued,
};
pub use options::{OptionScope, OptionsFile, OptionsStore, Resolved, SiteOptions};
