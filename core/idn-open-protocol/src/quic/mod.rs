//! QUIC media transport (spec chapters 2 and 4), on quinn with the NDI stub crypto
//! (`ndi_crypto.rs`), and the shared runtime quinn runs on.

pub mod client;
mod ndi_crypto;
pub mod server;
pub mod stub;
pub mod wire;

/// What a receiver lets one media stream have on the way to it and not yet read (its
/// flow-control window): the most of the pictures the sender's QUIC holds at a time.
pub(crate) const STREAM_WINDOW: u32 = 2 << 20;

/// The small private tokio runtime quinn runs on, for both the NDI QUIC profile and
/// secure QUIC (`squic`). The rest of the crate is thread-based and uses blocking and
/// channel interfaces on top. (Public for the setup checker, `idn-doctor`.)
#[doc(hidden)]
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("idn-quic")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}
