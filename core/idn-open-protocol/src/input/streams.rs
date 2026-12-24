//! What an input asks a source to send it, and how: its `ndi_enabled_streams` (§1.5).

use super::*;

/// This input's own endpoints for media in the clear, with the identifiers of the current
/// session: `None` for a transport it doesn't take.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MediaPorts {
    /// UDP unicast (§6.3): (video port, id), (audio port, id).
    pub(super) udp: Option<((u16, u32), (u16, u32))>,
    /// Multi-TCP (§6.2): (video port, audio port).
    pub(super) tcp: Option<(u16, u16)>,
    /// QUIC (chapter 2): (UDP port, video id, audio id).
    pub(super) quic: Option<(u16, u32, u32)>,
}

/// How a session's media is to come.
pub(super) enum Way {
    /// In the clear, to this input's own endpoints or by multicast.
    Plain { ports: MediaPorts, multicast: bool },
    /// On the (encrypted) control connection (§E.8.4): no transports named.
    Inline,
    /// Over secure QUIC (§E.8.4): the offer's attributes, a fresh media token with them.
    SecureQuic(Vec<(String, String)>),
    /// On the link: no transports, except multicast if this input takes it (§E.11.5).
    Link { multicast: bool },
}

/// The streams `cfg` asks for, coming by `way`; `lossless`: float sound (`audio-f32`).
/// Without `shq_new` the source sends the legacy SpeedHQ format (§1.5).
pub(super) fn wanted(cfg: &InputConfig, lossless: bool, way: Way) -> control::EnabledStreams {
    let mut s = control::EnabledStreams {
        video: cfg.receive_video,
        audio: true,
        text: true,
        shq_new: !cfg.legacy,
        ..Default::default()
    };
    let mut ask = |k: &str, v: &str| s.x_idn.push((k.to_owned(), v.to_owned()));
    if lossless {
        ask("x_idn_audio", "f32");
    }
    match way {
        Way::Plain { ports, multicast } => {
            (s.udp, s.tcp, s.quic) = (ports.udp, ports.tcp, ports.quic);
            s.multicast = multicast;
        }
        Way::Inline => {}
        Way::SecureQuic(offer) => s.x_idn.extend(offer),
        Way::Link { multicast } => {
            // One stream per frame if asked for (§E.13.1).
            if cfg.frame_streams {
                ask("x_idn_frames", "1");
            }
            // Encrypted multicast is taken where offered (§E.17.2).
            if multicast {
                ask("x_idn_mc", "1");
            }
            s.multicast = multicast;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> InputConfig {
        InputConfig {
            receive_video: true,
            legacy: false,
            frame_streams: false,
            ..InputConfig::new("HOST (Test)")
        }
    }

    const PORTS: MediaPorts = MediaPorts {
        udp: Some(((1, 2), (3, 4))),
        tcp: Some((5, 6)),
        quic: Some((7, 8, 9)),
    };

    fn asked(s: &control::EnabledStreams) -> Vec<(&str, &str)> {
        s.x_idn
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    #[test]
    fn in_the_clear_every_endpoint_is_named() {
        let plain = |multicast| Way::Plain {
            ports: PORTS,
            multicast,
        };
        let s = wanted(&cfg(), true, plain(true));
        assert!(s.video && s.audio && s.text && s.shq_new && s.multicast);
        assert_eq!((s.udp, s.tcp, s.quic), (PORTS.udp, PORTS.tcp, PORTS.quic));
        assert_eq!(asked(&s), [("x_idn_audio", "f32")]);
        // While multicast is left out after a failed join: the rest stays.
        let s = wanted(&cfg(), false, plain(false));
        assert!(!s.multicast);
        assert_eq!((s.udp, s.tcp, s.quic), (PORTS.udp, PORTS.tcp, PORTS.quic));
        assert!(asked(&s).is_empty());
    }

    #[test]
    fn inline_names_no_transport() {
        let sound_only = InputConfig {
            receive_video: false,
            legacy: true,
            frame_streams: true,
            ..cfg()
        };
        let s = wanted(&sound_only, true, Way::Inline);
        assert!(!s.video && s.audio && s.text && !s.shq_new && !s.multicast);
        assert_eq!((s.udp, s.tcp, s.quic), (None, None, None));
        // (One stream per frame is the link's.)
        assert_eq!(asked(&s), [("x_idn_audio", "f32")]);
    }

    #[test]
    fn secure_quic_carries_its_offer_after_the_sound() {
        let offer = vec![("x_idn_squic_port".to_owned(), "29300".to_owned())];
        let s = wanted(&cfg(), true, Way::SecureQuic(offer.clone()));
        assert_eq!((s.udp, s.tcp, s.quic), (None, None, None));
        assert!(!s.multicast);
        assert_eq!(
            asked(&s),
            [("x_idn_audio", "f32"), ("x_idn_squic_port", "29300")]
        );
        let s = wanted(&cfg(), false, Way::SecureQuic(offer));
        assert_eq!(asked(&s), [("x_idn_squic_port", "29300")]);
    }

    #[test]
    fn a_link_asks_for_frame_streams_and_multicast_only() {
        let per_frame = InputConfig {
            frame_streams: true,
            ..cfg()
        };
        let s = wanted(&per_frame, true, Way::Link { multicast: true });
        assert!(s.multicast);
        assert_eq!((s.udp, s.tcp, s.quic), (None, None, None));
        assert_eq!(
            asked(&s),
            [
                ("x_idn_audio", "f32"),
                ("x_idn_frames", "1"),
                ("x_idn_mc", "1")
            ]
        );
        let s = wanted(&cfg(), false, Way::Link { multicast: false });
        assert!(!s.multicast && asked(&s).is_empty());
    }
}
