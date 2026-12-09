//! The link's media messages (`V`, `A`, `O`, `C`, `M`): shared with the Android display's
//! viewer, so they live in `idn_open_protocol::link::site_media` (idn-link.md §L.4.7).

pub(super) use idn_open_protocol::link::site_media::{
    aac_message, audio_message, meta_message, opus_message, parse_aac, parse_audio, parse_video,
    video_message,
};
