//! A Voice sound frame's bytes (VOICE-CLIENT.md §7): what the server sends (a WebSocket
//! binary message, or the link's kind-1 payload) is a 13-byte header (kind, talker,
//! channel, seq; little-endian) and the Opus packet; what a client sends is a `1` and the
//! packet.

/// The server's header, bytes.
pub const HEADER: usize = 13;

/// One sound frame from the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFrame<'a> {
    /// 1 talk, 2 replay, 3 IEM (stereo).
    pub kind: u8,
    /// The talking session (0 for a replay or an IEM channel's sound).
    pub talker: u32,
    /// The channel (0 for a call or instant talk).
    pub channel: u32,
    /// The talker's packet number.
    pub seq: u32,
    pub packet: &'a [u8],
}

impl<'a> AudioFrame<'a> {
    /// A frame read; `None` for one too short or of an unknown kind.
    pub fn parse(b: &'a [u8]) -> Option<AudioFrame<'a>> {
        if b.len() < HEADER || !(1..=3).contains(&b[0]) {
            return None;
        }
        let u = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Some(AudioFrame {
            kind: b[0],
            talker: u(1),
            channel: u(5),
            seq: u(9),
            packet: &b[HEADER..],
        })
    }

    /// As the server writes it.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(HEADER + self.packet.len());
        b.push(self.kind);
        b.extend_from_slice(&self.talker.to_le_bytes());
        b.extend_from_slice(&self.channel.to_le_bytes());
        b.extend_from_slice(&self.seq.to_le_bytes());
        b.extend_from_slice(self.packet);
        b
    }
}

/// A client's sound as the server takes it: a `1`, then the Opus packet.
pub fn uplink(packet: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(1 + packet.len());
    b.push(1);
    b.extend_from_slice(packet);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_frames_read_as_the_server_writes_them() {
        let f = AudioFrame {
            kind: 1,
            talker: 17,
            channel: 3,
            seq: 0x0102_0304,
            packet: &[9, 8, 7],
        };
        let b = f.to_bytes();
        assert_eq!(&b[..13], &[1, 17, 0, 0, 0, 3, 0, 0, 0, 4, 3, 2, 1]);
        assert_eq!(AudioFrame::parse(&b), Some(f));
        assert_eq!(AudioFrame::parse(&b[..12]), None);
        let mut other = b.clone();
        other[0] = 4;
        assert_eq!(AudioFrame::parse(&other), None);
        assert_eq!(uplink(&[5, 6]), [1, 5, 6]);
    }
}
