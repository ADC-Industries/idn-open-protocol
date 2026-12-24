//! The reasons in a `bye` and in a `talking` off (idn-voice.md §V.8, §V.13) that a client
//! acts on, in one place for the server (which sends them) and the handset library (which
//! reads them): resume or end for good, start a talk again or let it go. Other reasons
//! (a revoked handset, a removed account, a role changed) are only text to show.

/// The reasons of a `bye`, the server ending a session.
pub mod bye {
    /// A client that fell 10,000 messages behind: its session waits for its resume.
    pub const BEHIND: &str = "too far behind";
    /// The session was resumed on another connection of the same handset (a move to
    /// QUIC, an overlapping try).
    pub const RESUMED_ELSEWHERE: &str = "resumed on another connection";
    /// Another connection of the same handset made a fresh session, which took this one
    /// over.
    pub const TAKEN_OVER: &str = "this handset connected again";
    /// The site turned its `link` off: sessions on QUIC end and resume on the WebSocket.
    pub const QUIC_OFF: &str = "QUIC is off on this site";

    /// Every reason above.
    pub const ALL: [&str; 4] = [BEHIND, RESUMED_ELSEWHERE, TAKEN_OVER, QUIC_OFF];

    /// Whether a session ended with `why` is resumed rather than ended: a client too far
    /// behind, a resume onto another connection, QUIC turned off at the site.
    pub fn resumable(why: &str) -> bool {
        matches!(why, BEHIND | RESUMED_ELSEWHERE | QUIC_OFF)
    }
}

/// The reasons of a `talking` off, the server ending a session's talk.
pub mod talk {
    /// The client ended it (`talk` off).
    pub const RELEASED: &str = "released";
    /// The client started another talk in its place.
    pub const REPLACED: &str = "replaced";
    /// An IEM feed's endless talk ended to start its next recording (and goes on).
    pub const NEW_RECORDING: &str = "a new recording";
    /// The talker's link dropped (its session waits for a resume).
    pub const LINK_LOST: &str = "link lost";
    /// No sound came for the site's `talk_silence_s` (a dead zone the link survived).
    pub const NO_SOUND: &str = "no sound";
    /// The channel's time limit was reached.
    pub const TIME_LIMIT: &str = "time limit";
    /// The talk passed the longest a talk may be (10 minutes).
    pub const TOO_LONG: &str = "too long";
    /// Dispatch took the half-duplex floor.
    pub const TAKEN: &str = "taken";
    /// The talker left the channel.
    pub const LEFT: &str = "left";
    /// Who may be, or talk, in the channel changed; or the person's assignment did (a
    /// person the site's program signed in: a handset's says [`DRIVER_CHANGED`]).
    pub const ACCESS_CHANGED: &str = "access changed";
    /// The handset's driver, or their assignment, changed.
    pub const DRIVER_CHANGED: &str = "driver changed";
    /// The handset's talk in the channel was switched off.
    pub const TALK_OFF: &str = "talk switched off";
    /// The driver a dispatcher was talking to left the dispatch line (or is no driver in it
    /// any more).
    pub const DRIVER_LEFT: &str = "driver left";
    /// The call talked into ended.
    pub const CALL_ENDED: &str = "call ended";

    /// Every reason above.
    pub const ALL: [&str; 14] = [
        RELEASED,
        REPLACED,
        NEW_RECORDING,
        LINK_LOST,
        NO_SOUND,
        TIME_LIMIT,
        TOO_LONG,
        TAKEN,
        LEFT,
        ACCESS_CHANGED,
        DRIVER_CHANGED,
        TALK_OFF,
        DRIVER_LEFT,
        CALL_ENDED,
    ];

    /// Whether a talk ended with `why` was ended by the client's own doing (or goes on by
    /// itself): nothing for the client to do.
    pub fn own(why: &str) -> bool {
        matches!(why, RELEASED | REPLACED | NEW_RECORDING)
    }

    /// Whether a talk ended with `why` was cut off by the link, not ended: the client
    /// starts it again and sends what the server dropped.
    pub fn interrupted(why: &str) -> bool {
        matches!(why, LINK_LOST | NO_SOUND)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every reason is its own text, and each one a client acts on is listed.
    #[test]
    fn reasons_are_distinct_and_sorted_into_their_kinds() {
        for all in [&bye::ALL[..], &talk::ALL[..]] {
            for (i, a) in all.iter().enumerate() {
                assert!(!a.is_empty());
                assert!(!all[i + 1..].contains(a), "{a} twice");
            }
        }
        let resumable: Vec<&str> = bye::ALL.into_iter().filter(|w| bye::resumable(w)).collect();
        assert_eq!(
            resumable,
            [bye::BEHIND, bye::RESUMED_ELSEWHERE, bye::QUIC_OFF]
        );
        assert!(!bye::resumable("this handset was revoked"));
        for w in talk::ALL {
            assert!(!(talk::own(w) && talk::interrupted(w)), "{w}");
        }
        assert!(talk::interrupted(talk::NO_SOUND) && talk::own(talk::RELEASED));
        // (The client's microphone stops, and isn't started again.)
        assert!(!talk::own(talk::CALL_ENDED) && !talk::interrupted(talk::CALL_ENDED));
        assert!(!talk::own("your role changed") && !talk::interrupted("your role changed"));
    }
}
