//! Messages on their way to a connection's media streams: queued, then written.

use super::backlog::{Backlog, Kind, message_len};
use bytes::Bytes;
use idn_common::sync::LockOk as _;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::sync::mpsc;

/// The most of a picture written at a time: between two pieces, sound that came meanwhile
/// goes first. At 6 Mbit/s a piece takes about 40 ms.
const PIECE: usize = 32 << 10;

/// Picture messages waiting for their stream at most, beside the limit in bytes.
const PICTURES_QUEUED: usize = 8;

/// Writes one message as it is: its length, then the frame (§2.3.2).
pub(crate) async fn write_framed(
    s: &mut quinn::SendStream,
    m: Bytes,
) -> Result<(), quinn::WriteError> {
    s.write_all_chunks(&mut [length_of(&m), m]).await
}

fn length_of(m: &Bytes) -> Bytes {
    Bytes::copy_from_slice(&(m.len() as u32).to_le_bytes())
}

/// Writes one message of `kind`. The frame's own buffer is handed to quinn, not copied; a
/// picture goes in pieces, each only once no sound waits.
pub(crate) async fn write_message(
    s: &mut quinn::SendStream,
    kind: Kind,
    mut m: Bytes,
    backlog: &Backlog,
) -> Result<(), quinn::WriteError> {
    if kind == Kind::Sound {
        return write_framed(s, m).await;
    }
    let length = length_of(&m);
    backlog.sound_first().await;
    let first = m.split_to(m.len().min(PIECE));
    s.write_all_chunks(&mut [length, first]).await?;
    while !m.is_empty() {
        backlog.sound_first().await;
        let piece = m.split_to(m.len().min(PIECE));
        s.write_chunk(piece).await?;
    }
    Ok(())
}

/// The writer of one media stream. Made before the stream's task starts and kept for the
/// task's life: when the sound's ends, however it ends, pictures wait for sound no more.
pub(crate) struct Writer {
    kind: Kind,
    backlog: Arc<Backlog>,
}

impl Writer {
    pub(crate) fn new(kind: Kind, backlog: &Arc<Backlog>) -> Writer {
        Writer {
            kind,
            backlog: backlog.clone(),
        }
    }

    /// Writes the messages `next` gives (a channel's `poll_recv`) until there are no more,
    /// then finishes the stream. Each was counted in the backlog as it was queued.
    pub(crate) async fn run(
        &self,
        s: &mut quinn::SendStream,
        mut next: impl FnMut(&mut Context<'_>) -> Poll<Option<Bytes>>,
    ) -> Result<(), quinn::WriteError> {
        while let Some(m) = std::future::poll_fn(|cx| next(cx)).await {
            let len = message_len(&m);
            let r = write_message(s, self.kind, m, &self.backlog).await;
            self.backlog.done(self.kind, len);
            r?;
        }
        let _ = s.finish();
        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if self.kind == Kind::Sound {
            self.backlog.end_sound();
        }
    }
}

/// A connection's pictures and sound, queued for the tasks that write them.
pub(crate) struct MediaQueue {
    pictures: mpsc::Sender<Bytes>,
    /// Bounded by the backlog alone. A bound of a few messages dropped sound after some tens
    /// of ms, with small sound packets, where only sound far behind is to go.
    sound: mpsc::UnboundedSender<Bytes>,
    backlog: Arc<Backlog>,
    failed: Arc<Mutex<Option<String>>>,
}

impl MediaQueue {
    /// The queue, and the ends its pictures and its sound are taken from.
    pub(crate) fn new(
        sound_limit: u64,
    ) -> (
        MediaQueue,
        mpsc::Receiver<Bytes>,
        mpsc::UnboundedReceiver<Bytes>,
    ) {
        let (pictures, pictures_rx) = mpsc::channel(PICTURES_QUEUED);
        let (sound, sound_rx) = mpsc::unbounded_channel();
        let q = MediaQueue {
            pictures,
            sound,
            backlog: Arc::new(Backlog::new(sound_limit)),
            failed: Arc::default(),
        };
        (q, pictures_rx, sound_rx)
    }

    pub(crate) fn backlog(&self) -> &Arc<Backlog> {
        &self.backlog
    }

    /// Queues one frame's bytes; false if it was skipped ([`Backlog::takes`]) or its stream
    /// has ended.
    pub(crate) fn send(&self, kind: Kind, frame: impl Into<Bytes>) -> bool {
        let frame = frame.into();
        let len = message_len(&frame);
        if !self.backlog.takes(kind, len) {
            return false;
        }
        self.backlog.add(kind, len);
        let queued = match kind {
            Kind::Pictures => self.pictures.try_send(frame).is_ok(),
            Kind::Sound => self.sound.send(frame).is_ok(),
        };
        if !queued {
            self.backlog.done(kind, len);
        }
        queued
    }

    /// Why a stream failed, once one has.
    pub(crate) fn failed(&self) -> Option<String> {
        self.failed.lock_ok().clone()
    }

    /// Opens a stream for `kind` on `conn`, writes `head`, then the messages `next` gives.
    /// (On the runtime.)
    pub(crate) fn stream(
        &self,
        conn: &quinn::Connection,
        kind: Kind,
        head: Vec<u8>,
        next: impl FnMut(&mut Context<'_>) -> Poll<Option<Bytes>> + Send + 'static,
    ) {
        // Sound goes ahead of pictures.
        let priority = match kind {
            Kind::Pictures => crate::mux::priority::VIDEO,
            Kind::Sound => crate::mux::priority::AUDIO,
        };
        let writer = Writer::new(kind, &self.backlog);
        let (conn, failed) = (conn.clone(), self.failed.clone());
        tokio::spawn(async move {
            let r: Result<(), String> = async {
                let mut s = conn.open_uni().await.map_err(|e| e.to_string())?;
                let _ = s.set_priority(priority);
                s.write_all(&head).await.map_err(|e| e.to_string())?;
                writer.run(&mut s, next).await.map_err(|e| e.to_string())
            }
            .await;
            if let Err(e) = r {
                failed.lock_ok().get_or_insert(e);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skipped_message_leaves_nothing_counted() {
        let (q, pictures, mut sound) = MediaQueue::new(1000);
        assert!(q.send(Kind::Sound, vec![1; 996]));
        assert!(!q.send(Kind::Sound, vec![2; 10]), "at its limit");
        assert_eq!(q.backlog().waiting(Kind::Sound), 1000);
        assert_eq!(sound.try_recv().unwrap(), vec![1; 996]);
        // Many small pictures: the count of messages bounds them.
        let taken = (0..20)
            .filter(|_| q.send(Kind::Pictures, vec![3; 6]))
            .count();
        assert_eq!(taken, PICTURES_QUEUED);
        assert_eq!(q.backlog().waiting(Kind::Pictures), 10 * taken as u64);
        // A stream that ended takes no more.
        drop(sound);
        q.backlog().done(Kind::Sound, 1000);
        assert!(!q.send(Kind::Sound, vec![4; 10]));
        assert_eq!(q.backlog().waiting(Kind::Sound), 0);
        drop(pictures);
        assert!(!q.send(Kind::Pictures, vec![5; 6]));
    }

    /// Small sound packets are held to their bytes, not to their number.
    #[test]
    fn many_small_sound_messages_may_wait() {
        let (q, _pictures, _sound) = MediaQueue::new(2 << 20);
        assert!((0..200).all(|_| q.send(Kind::Sound, vec![0; 1000])));
    }
}
