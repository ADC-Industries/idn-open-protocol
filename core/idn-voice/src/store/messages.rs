//! Text messages: written, read by conversation and by time, and their keys.

use super::*;

impl Message {
    /// As a guest is given it, who is told names alone: without the lasting ids of who sent
    /// it, and of whose conversation it is.
    pub fn for_guests(self) -> Message {
        Message {
            from_id: None,
            handset_id: None,
            conversation: None,
            ..self
        }
    }
}

/// The conversation key of two users' messages.
pub fn direct(a: &str, b: &str) -> String {
    let (x, y) = if a <= b { (a, b) } else { (b, a) };
    format!("d:{x}\n{y}")
}

/// The conversation key of a channel's messages.
pub fn in_channel(id: u32) -> String {
    format!("c:{id}")
}

/// A message's key in the store: its conversation, a NUL, its sequence.
pub(super) fn message_key(conv: &str, seq: u64) -> Vec<u8> {
    let mut k = conv.as_bytes().to_vec();
    k.push(0);
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

impl Store {
    // ---- messages

    /// A message, numbered at once and written down by the writer. `Err` when more waits
    /// for the store than is kept ([`WriteSettings::waiting_max`]).
    pub fn add_message(
        &self,
        conv: &str,
        from: &str,
        text: &str,
        time_ms: i64,
    ) -> io::Result<Message> {
        self.add_message_by(
            conv,
            &Sender {
                from,
                ..Default::default()
            },
            text,
            time_ms,
        )
    }

    /// [`add_message`](Self::add_message) from a handset ([`Sender`], §V.13).
    pub fn add_message_by(
        &self,
        conv: &str,
        by: &Sender<'_>,
        text: &str,
        time_ms: i64,
    ) -> io::Result<Message> {
        let Sender {
            from,
            from_id,
            handset,
            handset_id,
            conversation,
        } = *by;
        let mut m = Message {
            seq: 0,
            conv: conv.to_owned(),
            from: from.to_owned(),
            text: text.to_owned(),
            time_ms,
            handset: handset.map(str::to_owned),
            from_id: from_id.map(str::to_owned),
            handset_id: handset_id.map(str::to_owned),
            conversation: conversation.map(|c| c.key.clone()),
            conversation_name: conversation.map(|c| c.name.clone()),
        };
        let entry = Entry::Message(m.clone());
        let size = entry.size();
        if !self.shared.room(size, self.waiting_max) {
            return Err(db_err(
                "messages can't be kept now (the store takes no writes): try again later",
            ));
        }
        m.seq = self.next_message.fetch_add(1, Ordering::Relaxed);
        if !self.hand(Job::Entry(Entry::Message(m.clone()), size)) {
            return Err(db_err("the store is closing"));
        }
        Ok(m)
    }

    /// A conversation's last `n` messages, oldest first.
    pub fn history(&self, conv: &str, n: usize) -> io::Result<Vec<Message>> {
        let _ = self.flush();
        let mut lo = conv.as_bytes().to_vec();
        lo.push(0);
        let mut hi = conv.as_bytes().to_vec();
        hi.push(1);
        let rows = self
            .kv
            .read(|r| r.range_rev(MESSAGES, lo.as_slice()..hi.as_slice(), n))?;
        let mut out: Vec<Message> = rows
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect();
        out.reverse();
        Ok(out)
    }

    /// A conversation's last `n` messages that match `keep`, oldest first.
    pub fn history_where(
        &self,
        conv: &str,
        n: usize,
        keep: impl Fn(&Message) -> bool,
    ) -> io::Result<Vec<Message>> {
        let _ = self.flush();
        let mut lo = conv.as_bytes().to_vec();
        lo.push(0);
        let mut hi = conv.as_bytes().to_vec();
        hi.push(1);
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(MESSAGES, lo.as_slice()..hi.as_slice(), true, |_, v| {
                if let Ok(m) = serde_json::from_slice::<Message>(&v)
                    && keep(&m)
                {
                    out.push(m);
                }
                Ok(out.len() < n)
            })
        })?;
        out.reverse();
        Ok(out)
    }

    /// Messages sent from `since_ms` until before `until_ms`, oldest first: a channel's
    /// only, or every conversation's.
    pub fn messages_between(
        &self,
        since_ms: i64,
        until_ms: i64,
        channel: Option<u32>,
    ) -> io::Result<Vec<Message>> {
        let _ = self.flush();
        let (lo, hi) = match channel {
            Some(c) => {
                let conv = in_channel(c);
                let mut lo = conv.as_bytes().to_vec();
                lo.push(0);
                let mut hi = conv.into_bytes();
                hi.push(1);
                (Some(lo), Some(hi))
            }
            None => (None, None),
        };
        use std::ops::Bound;
        let range = (
            lo.as_deref().map_or(Bound::Unbounded, Bound::Included),
            hi.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
        );
        let mut out = Vec::new();
        self.kv.read(|r| {
            r.scan(MESSAGES, range, false, |_, v| {
                if let Ok(m) = serde_json::from_slice::<Message>(&v)
                    && m.time_ms >= since_ms
                    && m.time_ms < until_ms
                {
                    out.push(m);
                }
                Ok(true)
            })
        })?;
        out.sort_by_key(|m| (m.time_ms, m.seq));
        Ok(out)
    }
}
