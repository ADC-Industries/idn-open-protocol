//! The bytes on the wire.
//!
//! - **The link's stream** (QUIC, `idn-voice/1`): one bidirectional stream, each way a
//!   sequence of frames: a u32 little-endian length (of what follows), a kind byte (0 JSON,
//!   1 sound), the payload. To the server the length is at most [`MAX_FRAME`]; from it at
//!   most [`MAX_FROM_SERVER`] (a `history` or `presence` answer can be long). More, or a
//!   frame cut short, ends the connection. Kinds other than 0 and 1 are skipped.
//! - **Sound** (the WebSocket's binary messages, and the link's kind-1 payloads): from the
//!   client a `1` and the Opus packet; to it a 13-byte header (kind, talker, channel, seq;
//!   little-endian) and the packet (VOICE-CLIENT.md §7). Both in idn_voice_audio::frame
//!   ([`AudioFrame`], `uplink`), shared with the Voice programs.
//! - **Uplink datagrams** (a `datagram` site on QUIC): a `2`, the talk start's number `n`
//!   and the packet's `seq` in the talk (u32 little-endian each), then the Opus packet
//!   (VOICE-CLIENT.md §12). From the server a datagram is a sound message as above.

pub use idn_voice_audio::AudioFrame;
use std::io;
use tokio::io::AsyncWrite;

pub(crate) use idn_voice_audio::link::{KIND_JSON, KIND_SOUND, read_frame};
pub use idn_voice_audio::link::{MAX_FRAME, MAX_FROM_SERVER};
/// An Opus packet the server takes at most.
pub const MAX_PACKET: usize = 4_000;

/// Writes one link frame to the server.
pub(crate) async fn write_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    kind: u8,
    payload: &[u8],
) -> io::Result<()> {
    idn_voice_audio::link::write_frame(w, kind, payload, MAX_FRAME).await
}

/// The microphone's packet as a QUIC datagram: a `2`, the talk start's number `n`, the
/// packet's number in that talk `seq` (both u32 little-endian), then the packet.
pub(crate) fn datagram_message(n: u32, seq: u32, packet: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(9 + packet.len());
    b.push(2);
    b.extend_from_slice(&n.to_le_bytes());
    b.extend_from_slice(&seq.to_le_bytes());
    b.extend_from_slice(packet);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn link_frames_go_through_and_wrong_lengths_are_refused() {
        let mut wire = Vec::new();
        write_frame(&mut wire, KIND_JSON, br#"{"t":"ping"}"#)
            .await
            .unwrap();
        write_frame(&mut wire, KIND_SOUND, &[1, 2, 3])
            .await
            .unwrap();
        // Length 13 (kind + 12 bytes), little-endian, then the kind.
        assert_eq!(&wire[..5], &[13, 0, 0, 0, 0]);
        let mut r = &wire[..];
        assert_eq!(
            read_frame(&mut r, MAX_FRAME).await.unwrap(),
            Some((KIND_JSON, br#"{"t":"ping"}"#.to_vec()))
        );
        assert_eq!(
            read_frame(&mut r, MAX_FRAME).await.unwrap(),
            Some((KIND_SOUND, vec![1, 2, 3]))
        );
        assert_eq!(read_frame(&mut r, MAX_FRAME).await.unwrap(), None);
        // The largest frame passes; one byte more doesn't, either way.
        assert!(
            idn_voice_audio::link::frame(KIND_SOUND, &vec![0; MAX_FRAME - 1], MAX_FRAME).is_ok()
        );
        assert!(idn_voice_audio::link::frame(KIND_SOUND, &vec![0; MAX_FRAME], MAX_FRAME).is_err());
        let big = ((MAX_FRAME + 1) as u32).to_le_bytes();
        assert!(read_frame(&mut &big[..], MAX_FRAME).await.is_err());
        assert!(
            read_frame(&mut &[0u8, 0, 0, 0][..], MAX_FRAME)
                .await
                .is_err()
        );
        // Cut inside a frame: an error, not an end.
        assert!(read_frame(&mut &wire[..7], MAX_FRAME).await.is_err());
        assert!(read_frame(&mut &wire[..2], MAX_FRAME).await.is_err());
    }

    #[test]
    fn datagrams_carry_the_talk_start_and_the_packet_s_number() {
        assert_eq!(
            datagram_message(7, 0x0102_0304, &[5, 6]),
            [2, 7, 0, 0, 0, 4, 3, 2, 1, 5, 6]
        );
    }
}
