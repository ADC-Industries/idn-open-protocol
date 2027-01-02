//! Which codec, and how many bits a sample, a source's video crosses in: the best the two ends
//! can do. The end that shows it says in its `want` which codecs it decodes and whether in 10
//! bits; the end that has it takes the best of those it encodes.

use super::*;
use idn_open_protocol::color::Transfer;
use idn_open_protocol::input::VideoIn;
use idn_open_protocol::picture::Depth;

/// What the far end takes of a source's video (`bits` and `codecs` of its `want`). One that
/// says nothing of it takes 8 bits, in H.264 or the codec set here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Takes {
    /// 10-bit video in each of `codecs` but H.264.
    pub ten: bool,
    pub codecs: Vec<Codec>,
}

/// A `want` as the session keeps it until the source's sending thread takes it up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Wanted {
    pub ask: Ask,
    pub takes: Takes,
    /// Still to be taken up.
    pub new: bool,
}

impl Takes {
    /// What a `want` says of it; codecs not known here are left out.
    pub fn of(v: &Value) -> Takes {
        let codecs = v["codecs"].as_array().map(|l| {
            l.iter()
                .filter_map(|c| c.as_str().and_then(Codec::from_name))
                .collect()
        });
        Takes {
            ten: v["bits"].as_u64().is_some_and(|b| b >= 10),
            codecs: codecs.unwrap_or_default(),
        }
    }

    /// What this end takes: the codecs `ff` decodes. Where it decodes some of them in 10 bits,
    /// those and H.264: `bits` holds for all that are named.
    pub fn here(ff: &dyn DecoderFactory) -> Takes {
        let all = ff.codecs();
        let deep = |c: &Codec| *c != Codec::H264 && ff.decodes_ten_bits(*c);
        let ten = all.iter().any(deep);
        Takes {
            ten,
            codecs: all
                .into_iter()
                .filter(|c| !ten || *c == Codec::H264 || deep(c))
                .collect(),
        }
    }

    /// The `want` that says so of `source`, with nothing asked of its size or rate.
    pub fn want(&self, source: &str) -> Value {
        let codecs: Vec<&str> = self.codecs.iter().map(|c| c.name()).collect();
        let mut v = json!({"t": "want", "source": source, "codecs": codecs});
        if self.ten {
            v["bits"] = json!(10);
        }
        v
    }

    /// The codecs to send in, each list in the order to try: of 8-bit video (never none), and
    /// of 10-bit video (none: 8 bits only). The one set here (`set`) where the far end takes
    /// it, else the best (`best`: the best this end encodes of some codecs at a depth). After
    /// it, HEVC in 10 bits and H.264 in 8, which every end decodes.
    pub fn codecs(
        &self,
        set: Option<Codec>,
        bits: Bits,
        best: impl Fn(&[Codec], Depth) -> Option<Codec>,
    ) -> (Vec<Codec>, Vec<Codec>) {
        if self.codecs.is_empty() {
            return (vec![set.unwrap_or(Codec::H264)], Vec::new());
        }
        let set = set.filter(|c| self.codecs.contains(c));
        let mut eight: Vec<Codec> = set
            .or_else(|| best(&self.codecs, Depth::Eight))
            .into_iter()
            .collect();
        if !eight.contains(&Codec::H264) {
            eight.push(Codec::H264);
        }
        if !self.ten || bits == Bits::Eight {
            return (eight, Vec::new());
        }
        // (Hardly anything decodes H.264 of 10 bits: set, it stands for HEVC there.)
        let not_h264 = |c: &Codec| *c != Codec::H264;
        let theirs: Vec<Codec> = self.codecs.iter().copied().filter(not_h264).collect();
        let first: &[Codec] = match &set {
            Some(Codec::H264) => &[],
            Some(c) => std::slice::from_ref(c),
            None => &theirs,
        };
        let mut ten: Vec<Codec> = best(first, Depth::Sixteen).into_iter().collect();
        if theirs.contains(&Codec::Hevc) && !ten.contains(&Codec::Hevc) {
            ten.extend(best(&[Codec::Hevc], Depth::Sixteen));
        }
        (eight, ten)
    }
}

/// Whether the source of picture `v` has more than 8 bits a sample, or is HDR, which 8 bits
/// show in steps. (Not in full range: what is told of a source's range is told once, as a
/// receiver connects, and is limited range here.)
pub(super) fn is_deep(v: &VideoIn) -> bool {
    v.rgb.limited && (v.color.bits > 8 || v.rgb.transfer != Transfer::Sdr)
}

/// The colours a picture above 8 bits is handed on with: its own, where they aren't what an
/// output says anyway.
pub(super) fn own_colours(c: ColorConfig) -> Option<ColorConfig> {
    Some(c).filter(|c| !crate::gateway::same_colours(c, &ColorConfig::default()))
}
