//! Sound-track recordings' sound on its way to their writers: the program's and each chosen
//! input's own, as one block with one account ([`super::timed_sides::Together`] brings them
//! together).

use super::*;
use idn_sound::time::Account;

impl TracksReg {
    /// The next stretch of every track, two channels each, stamped `at` (timecode, timestamp),
    /// its first sample the one `account` says: to the recording's writer, which places it by
    /// that. One that is behind (a disk's hiccup) misses none ([`Owed`]).
    pub(super) fn send(
        &mut self,
        tracks: Vec<Vec<f32>>,
        fps: (u32, u32),
        at: (i64, i64),
        account: Account,
    ) {
        use std::sync::mpsc::TrySendError;
        let (tracks, at, account) = self.owed.with(tracks, at, account);
        let tf = idn_open_protocol::api::TappedFrame::sound(tracks, account.rate, fps, at.0, at.1)
            .with_account(Some(account));
        if let Err(TrySendError::Full(tf)) = self.tx.try_send(tf) {
            // (Its own again without a copy: nothing else holds it.)
            let tracks = idn_open_protocol::api::Samples::into_vecs(tf.audio);
            self.owed.keep((tracks, at, account));
        }
    }
}
