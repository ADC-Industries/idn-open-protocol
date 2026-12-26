//! What waits for one session's connection besides its sound (JSON and replay frames),
//! counted in bytes: a client that asks and never reads is let go once too much waits for
//! it. (Counted in messages alone, a few thousand long answers held gigabytes.)

use super::Out;
use idn_voice_audio::reason;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, error::TryRecvError};

/// Bytes that may wait for a signed-in client's connection (its sound apart, which has its
/// own bound); past them it is closed as too far behind.
pub(crate) const WAITING_MOST: usize = 8_000_000;
/// The same for a guest's: two of the longest answers.
pub(crate) const WAITING_MOST_GUEST: usize = 2_000_000;
/// JSON messages waiting for one connection past which it is closed rather than any
/// dropped (a client that stopped reading; a handset then resumes, §V.13.6).
const MESSAGES_MOST: usize = 10_000;
/// What a value costs beyond its text (its place in the message).
const EACH: usize = 8;

/// The connection is gone: what was sent went nowhere.
#[derive(Debug)]
pub(crate) struct Gone;

#[derive(Debug)]
struct Waiting {
    bytes: AtomicUsize,
    most: usize,
    /// Passed `most`: nothing more is taken but the closing word.
    behind: AtomicBool,
}

/// A connection's sending end: whoever sends holds one.
#[derive(Debug, Clone)]
pub(crate) struct OutTx {
    tx: UnboundedSender<Out>,
    waiting: Arc<Waiting>,
}

/// A connection's end that is written out.
pub(crate) struct OutRx {
    rx: UnboundedReceiver<Out>,
    waiting: Arc<Waiting>,
}

/// A connection's queue, for `most` bytes at a time.
pub(crate) fn queue(most: usize) -> (OutTx, OutRx) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let tx = OutTx::over(tx, most);
    let waiting = tx.waiting.clone();
    (tx, OutRx { rx, waiting })
}

/// About as many bytes as `v` is long as text.
fn json_cost(v: &Value) -> usize {
    EACH + match v {
        Value::String(s) => s.len(),
        Value::Array(a) => a.iter().map(json_cost).sum(),
        Value::Object(o) => o.iter().map(|(k, v)| k.len() + json_cost(v)).sum(),
        _ => 0,
    }
}

fn cost(o: &Out) -> usize {
    match o {
        Out::Json(v) => json_cost(v),
        Out::Frame(b) => EACH + b.len(),
        Out::Close(why) => EACH + why.len(),
    }
}

impl OutTx {
    /// A plain channel's end, whose reader doesn't say what it took: not bounded in bytes.
    pub(crate) fn plain(tx: UnboundedSender<Out>) -> OutTx {
        OutTx::over(tx, usize::MAX)
    }

    fn over(tx: UnboundedSender<Out>, most: usize) -> OutTx {
        let waiting = Arc::new(Waiting {
            bytes: AtomicUsize::new(0),
            most,
            behind: AtomicBool::new(false),
        });
        OutTx { tx, waiting }
    }

    /// Queues `o`, never waiting. With more than the connection's bytes waiting it is
    /// dropped and the connection is behind from now on: its writer closes it. (A message
    /// alone in the queue always goes, however long: the client may be reading well.)
    pub(crate) fn send(&self, o: Out) -> Result<(), Gone> {
        let w = &self.waiting;
        let n = cost(&o);
        let before = w.bytes.fetch_add(n, Ordering::Relaxed);
        if !matches!(o, Out::Close(_)) {
            if before > 0 && before.saturating_add(n) > w.most {
                // (Said to the writer too, which may be waiting for a message by now: with
                // everything dropped from here on, nothing else would wake it.)
                if !w.behind.swap(true, Ordering::Relaxed) {
                    let bye = Out::Close(reason::bye::BEHIND.into());
                    w.bytes.fetch_add(cost(&bye), Ordering::Relaxed);
                    let _ = self.tx.send(bye);
                }
            }
            if w.behind.load(Ordering::Relaxed) {
                w.bytes.fetch_sub(n, Ordering::Relaxed);
                return if self.tx.is_closed() {
                    Err(Gone)
                } else {
                    Ok(())
                };
            }
        }
        self.tx.send(o).map_err(|_| {
            w.bytes.fetch_sub(n, Ordering::Relaxed);
            Gone
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

impl OutRx {
    fn took(&self, o: &Out) {
        self.waiting.bytes.fetch_sub(cost(o), Ordering::Relaxed);
    }

    pub(crate) async fn recv(&mut self) -> Option<Out> {
        let o = self.rx.recv().await?;
        self.took(&o);
        Some(o)
    }

    pub(crate) fn try_recv(&mut self) -> Result<Out, TryRecvError> {
        let o = self.rx.try_recv()?;
        self.took(&o);
        Ok(o)
    }

    /// Whether more waits than a client that reads would leave: its connection is closed.
    pub(crate) fn behind(&self) -> bool {
        self.waiting.behind.load(Ordering::Relaxed) || self.rx.len() > MESSAGES_MOST
    }

    /// Bytes waiting now.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.bytes.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A history's answer at its longest, near enough.
    fn long() -> Out {
        Out::Json(json!({"t": "history", "messages": vec!["x".repeat(8000); 100]}))
    }

    /// Answers nobody reads stop at the connection's bytes: it is behind, takes nothing
    /// more but the closing word, and holds no more than it did.
    #[test]
    fn answers_nobody_reads_are_bounded() {
        let (tx, mut rx) = queue(WAITING_MOST_GUEST);
        for _ in 0..100 {
            tx.send(long()).unwrap();
            assert!(rx.waiting() <= WAITING_MOST_GUEST);
        }
        assert!(rx.behind());
        tx.send(Out::Frame(vec![0; 10])).unwrap();
        tx.send(Out::Close("ended".into())).unwrap();
        let mut got = Vec::new();
        while let Ok(o) = rx.try_recv() {
            got.push(o);
        }
        assert_eq!(got.len(), 4, "two answers and the closing words");
        assert!(got[2..].iter().all(|o| matches!(o, Out::Close(_))));
        assert_eq!(rx.waiting(), 0);
        drop(rx);
        assert!(tx.is_closed());
        assert!(tx.send(long()).is_err());
    }

    /// A client that reads is never behind, however much it is sent, nor for one message
    /// longer than its bytes.
    #[test]
    fn a_client_that_reads_is_not_behind() {
        let (tx, mut rx) = queue(1000);
        for _ in 0..20 {
            tx.send(long()).unwrap();
            assert!(rx.try_recv().is_ok());
        }
        assert!(!rx.behind());
        assert_eq!(rx.waiting(), 0);
    }
}
