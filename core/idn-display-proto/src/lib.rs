//! The display service's screen protocol (idn-display.md §D.8): a screen's settings and
//! view, its status and figures, and the messages between the service and a screen. The
//! desktop display (`idn-display`, one process a screen) and the Android display
//! (`idn-android`, one screen in the app) share them, and the fallback's timing
//! ([`fallback`], §D.8.4).

pub mod fallback;
pub mod proto;
pub mod view;
