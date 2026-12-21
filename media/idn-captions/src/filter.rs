//! What is left out of whisper's text: what it makes up from noise and music, stock
//! phrases, a video's sign-off, the same line again; and music told from speech.

use crate::RATE;
use crate::whisper::Segment;
use std::time::Duration;

/// What whisper makes up from faint noise (it learned them from video endings).
pub(crate) const MADE_UP: [&str; 8] = [
    "thank you",
    "thank you.",
    "thanks for watching!",
    "thank you for watching.",
    "thank you for watching!",
    "bye.",
    "you",
    "so",
];

/// What whisper says over music or noise however loud, left out (a film's last words).
const ALWAYS_MADE_UP: [&str; 2] = ["the end", "the end."];

/// A video's sign-off, what whisper makes of music however sure of it (
/// "Please subscribe and like! Thanks for watching!"): a segment of these alone, with
/// "watching" or "subscribe" in it, is left out. Longest first.
const SIGN_OFF: [&str; 12] = [
    "thank you for watching",
    "thanks for watching",
    "please subscribe",
    "subscribe",
    "and like",
    "like",
    "thank you",
    "thanks",
    "bye",
    "please",
    "you",
    "so",
];

/// A line the same as the last one within this long is left out: whisper over music says
/// the same thing again and again ("Thank you." four times). Short: a
/// service says lines again too ("Amen." after each prayer; 30 s left those out); music
/// itself is told apart by [`Music`].
pub(crate) const REPEAT_WITHIN: Duration = Duration::from_secs(8);

/// Music or speech, from the last 3 s of sound: the share of its 20 ms
/// slices quieter than half its average. Speech stops between syllables and words
/// (`jfk.wav`: 0.43–0.75 a 3 s window, still 0.43–0.70 with a piano under it at a
/// quarter of its level); music hardly does (a band, a piano, a fade: 0.00–0.05, a fade's
/// last seconds 0.31). Music below [`Music::MUSIC`], speech again above
/// [`Music::SPEECH`]; very quiet sound changes nothing.
#[derive(Debug, Default)]
pub struct Music {
    /// The last [`Music::SPAN`]'s 20 ms slices' levels (RMS), oldest first, and the
    /// slice being filled (sum of squares, samples): kept as sound comes, not measured
    /// again from the samples each block.
    slices: std::collections::VecDeque<f32>,
    filling: (f32, usize),
    /// Music now.
    pub on: bool,
}

impl Music {
    /// The span judged, in 20 ms slices at 16 kHz.
    pub(crate) const SLICE: usize = RATE as usize / 50;
    pub(crate) const SPAN: usize = 150;
    const MUSIC: f32 = 0.15;
    const SPEECH: f32 = 0.25;

    /// More sound at 16 kHz; whether music is playing now.
    pub fn hear(&mut self, samples: &[f32], quiet: f32) -> bool {
        let mut changed = false;
        for &x in samples {
            self.filling.0 += x * x;
            self.filling.1 += 1;
            if self.filling.1 == Self::SLICE {
                self.slices
                    .push_back((self.filling.0 / Self::SLICE as f32).sqrt());
                if self.slices.len() > Self::SPAN {
                    self.slices.pop_front();
                }
                self.filling = (0.0, 0);
                changed = true;
            }
        }
        if !changed || self.slices.len() < Self::SPAN {
            return self.on;
        }
        let mean = self.slices.iter().sum::<f32>() / Self::SPAN as f32;
        if mean < quiet {
            return self.on;
        }
        let share =
            self.slices.iter().filter(|&&r| r < 0.5 * mean).count() as f32 / Self::SPAN as f32;
        if self.on && share > Self::SPEECH {
            self.on = false;
        } else if !self.on && share < Self::MUSIC {
            self.on = true;
        }
        self.on
    }
}

/// A text's words, lower case, without punctuation, one space apart.
pub(crate) fn plain(text: &str) -> String {
    text.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a segment is a video's sign-off and nothing else ([`SIGN_OFF`]).
fn sign_off(text: &str) -> bool {
    let words = plain(text);
    if !(words.contains("watching") || words.contains("subscribe")) {
        return false;
    }
    let mut rest = format!(" {words} ");
    for p in SIGN_OFF {
        rest = rest.replace(&format!(" {p} "), " ");
        // Twice: " like like " leaves one between its spaces.
        rest = rest.replace(&format!(" {p} "), " ");
    }
    rest.trim().is_empty()
}

/// A segment of three words or fewer whose words whisper is on average less sure of than
/// this is left out: speech scored 0.77–0.91 (`jfk.wav`, base.en), and what it makes of
/// music is short and unsure.
const UNSURE: f32 = 0.5;

/// What whisper says when there was no speech, left out.
pub(crate) fn noise(text: &str) -> bool {
    let t = text.trim();
    t.is_empty()
        || (t.starts_with('[') && t.ends_with(']'))
        || (t.starts_with('(') && t.ends_with(')'))
        || t.starts_with('♪')
        || t == "."
}

/// Why a segment is left out (whisper itself thinks it is not speech, a short one it is
/// unsure of, a stock phrase, a video's sign-off), or none; and how sure whisper is of its
/// words, on average.
pub(crate) fn left_out(s: &Segment) -> (Option<&'static str>, f32) {
    let t = &s.text;
    let sure = s.probs.iter().sum::<f32>() / s.probs.len().max(1) as f32;
    let short = t.split_whitespace().count() <= 3;
    let why = if s.no_speech >= 0.6 {
        Some("not speech")
    } else if short && sure < UNSURE {
        Some("unsure")
    } else if ALWAYS_MADE_UP.contains(&t.trim().to_lowercase().as_str()) {
        Some("a stock phrase")
    } else if sign_off(t) {
        Some("a video's sign-off")
    } else {
        None
    };
    (why, sure)
}

/// A pass's segments as one line of text: segments whisper itself thinks are not speech
/// ("Thank you." in the quiet), short ones it is unsure of (what it makes of music: "The
/// End"), stock phrases and a video's sign-off left out, each logged with why (with
/// `log_sent`, those kept too, with whisper's scores).
pub(crate) fn kept_text(segments: Vec<Segment>, log_sent: bool) -> String {
    segments
        .into_iter()
        .filter_map(|s| {
            let (why, sure) = left_out(&s);
            let (t, no_speech) = (s.text, s.no_speech);
            if why.is_none() && log_sent && !noise(&t) {
                idn_open_protocol::log::log(&format!(
                    "captions: kept (no speech {no_speech:.2}, sure {sure:.2}): {:?}",
                    t.trim()
                ));
            }
            match why {
                Some(why) if !noise(&t) => {
                    idn_open_protocol::log::log(&format!(
                        "captions: left out ({why}: no speech {no_speech:.2}, sure {sure:.2}): {:?}",
                        t.trim()
                    ));
                    None
                }
                Some(_) => None,
                None => Some(t),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model_file, to_16k};

    #[test]
    fn music_is_told_from_speech_by_its_pauses() {
        let rate = RATE as usize;
        // Syllables: 150 ms of a voice-like tone, 120 ms of near silence, for 4 s.
        let speech: Vec<f32> = (0..rate * 4)
            .map(|i| {
                let on = (i % (rate * 27 / 100)) < rate * 15 / 100;
                let v = (i as f32 * 2.0 * std::f32::consts::PI * 220.0 / RATE as f32).sin();
                if on { 0.3 * v } else { 0.002 * v }
            })
            .collect();
        // A held chord with a 4 Hz tremolo.
        let music: Vec<f32> = (0..rate * 4)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                let w = |f: f32| (t * 2.0 * std::f32::consts::PI * f).sin();
                0.2 * (1.0 + 0.3 * w(4.0)) * (w(262.0) + w(330.0) + w(392.0)) / 3.0
            })
            .collect();
        let mut m = Music::default();
        assert!(!m.hear(&speech, 0.01), "speech");
        assert!(m.hear(&music, 0.01), "music");
        assert!(m.hear(&vec![0.0; rate * 4], 0.01), "quiet changes nothing");
        assert!(!m.hear(&speech, 0.01), "speech again");
    }

    #[test]
    fn sound_is_made_16k_and_noise_left_out() {
        let s: Vec<f32> = (0..4800).map(|i| (i % 3) as f32).collect();
        let r = to_16k(&s, 48000);
        assert_eq!(r.len(), 1600);
        assert!((r[0] - 1.0).abs() < 1e-6);
        assert_eq!(to_16k(&s[..10], 16000).len(), 10);
        for n in ["[BLANK_AUDIO]", "(music)", " ", "♪ ♪", "."] {
            assert!(noise(n), "{n}");
        }
        assert!(!noise("Welcome, everyone."));
        for t in [
            "Thanks for watching!",
            "Please subscribe and like! Thanks for watching!",
            " Subscribe and like! Thanks for watching!",
            "Thank you for watching.",
        ] {
            assert!(sign_off(t), "{t}");
        }
        for t in [
            "Thank you.",
            "Thank you all for watching over the children today.",
            "You can subscribe to the newsletter at the door.",
        ] {
            assert!(!sign_off(t), "{t}");
        }
        assert_eq!(
            plain(" ...And then, you can't GO!"),
            "and then you can't go"
        );
        assert_eq!(model_file("small.en").as_deref(), Some("ggml-small.en.bin"));
        assert!(model_file("gpt").is_none());
    }
}
