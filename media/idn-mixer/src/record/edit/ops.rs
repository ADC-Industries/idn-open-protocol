//! An edit list's operations (§M.37), and the overlap rule: two regions of a lane
//! overlap only as a crossfade; a region placed or moved over another trims what is
//! underneath (one covered whole is removed, one covered in the middle is split round
//! it). A crossfade an operation cuts into is dissolved: the earlier region then stops
//! where the later one starts.
//!
//! [`apply`] does a step's ops on a list in order; the caller works on a copy, so a
//! refusal leaves nothing done.

use super::{Curve, Fade, Lane};
use serde_json::{Map, Value, json};

mod check;
mod parse;
mod work;

pub use check::{check, crossfaded};
pub use work::apply;

/// Zero crossings are looked for this far from the place asked (milliseconds), when the
/// op doesn't say, and at most.
pub const SNAP_MS: u64 = 5;
pub const SNAP_MS_MAX: u64 = 50;

/// Why a step was not done.
#[derive(Debug, Clone, PartialEq)]
pub enum Refused {
    /// The list's `rev` is another than the caller's: this one.
    Stale(u64),
    /// More than a list holds: the limit's name.
    Limit(&'static str),
    Other(String),
}

impl Refused {
    /// As a command answers it.
    pub fn json(&self) -> Value {
        match self {
            Refused::Stale(rev) => json!({"error": "stale", "rev": rev}),
            Refused::Limit(what) => {
                json!({"error": format!("limit: {what}"), "limit": what})
            }
            Refused::Other(e) => json!({"error": e}),
        }
    }

    pub(super) fn io(e: std::io::Error) -> Refused {
        Refused::Other(format!("the list could not be written: {e}"))
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Stale(rev) => write!(f, "stale (the list's rev is {rev})"),
            Refused::Limit(what) => write!(f, "limit: {what}"),
            Refused::Other(e) => f.write_str(e),
        }
    }
}

type R<T> = Result<T, Refused>;

fn no<T>(why: impl Into<String>) -> R<T> {
    Err(Refused::Other(why.into()))
}

/// The lanes an op is done on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lanes {
    /// Every track's lane and the cut lane.
    All,
    Tracks(Vec<u32>),
}

/// What an op does to what lies later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RippleMode {
    /// Nothing else moves.
    #[default]
    Off,
    /// Everything later on the op's own lanes moves.
    Lanes,
    /// Everything later on every lane moves, the timeline's markers too.
    All,
}

/// A place moved to the nearest zero crossing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snap {
    /// How far to look (samples).
    pub within: u64,
    /// The track whose crossing every lane takes (none: each lane its own).
    pub lane: Option<u32>,
}

/// Where a region is moved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To {
    At(u64),
    By(i64),
}

/// What a stretch is set by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StretchTo {
    Speed(f64),
    /// A length on the timeline.
    Length(u64),
    /// An end place on the timeline.
    End(u64),
}

/// A region's own values as `set` gives them: `None` leaves one as it is; an inner
/// `None` clears it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Values {
    pub gain_db: Option<f64>,
    pub mute: Option<bool>,
    pub name: Option<Option<String>>,
    pub colour: Option<Option<String>>,
    pub fade_in: Option<Option<Fade>>,
    pub fade_out: Option<Option<Fade>>,
}

/// One operation.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Split {
        at: u64,
        lanes: Lanes,
        snap: Option<Snap>,
    },
    Trim {
        region: String,
        start: Option<u64>,
        end: Option<u64>,
        ripple: RippleMode,
        snap: Option<Snap>,
    },
    Slip {
        region: String,
        by: i64,
    },
    Stretch {
        region: String,
        to: StretchTo,
        ripple: RippleMode,
    },
    Move {
        region: String,
        to: To,
        ripple: RippleMode,
    },
    Delete {
        region: String,
        ripple: RippleMode,
    },
    DeleteRange {
        from: u64,
        to: u64,
        lanes: Lanes,
        ripple: RippleMode,
    },
    Duplicate {
        region: String,
        at: u64,
        ripple: RippleMode,
    },
    Insert {
        lane: Lane,
        start: u64,
        out: u64,
        at: u64,
        ripple: RippleMode,
    },
    Set {
        region: String,
        values: Values,
    },
    Crossfade {
        left: String,
        right: String,
        len: u64,
        curve: Curve,
    },
    MarkerAdd {
        at: u64,
        name: String,
        color: Option<String>,
    },
    MarkerSet {
        marker: String,
        at: Option<u64>,
        name: Option<String>,
        color: Option<Option<String>>,
    },
    MarkerDelete {
        marker: String,
    },
    RegionMarkerAdd {
        region: String,
        at: u64,
        name: String,
    },
    RegionMarkerSet {
        region: String,
        marker: String,
        at: Option<u64>,
        name: Option<String>,
    },
    RegionMarkerDelete {
        region: String,
        marker: String,
    },
}

/// A place as a clock reads it: `h:mm:ss`.
fn clock(at: u64, rate: u32) -> String {
    let s = at / u64::from(rate.max(1));
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn lanes_words(l: &Lanes) -> String {
    match l {
        Lanes::All => "all tracks".to_owned(),
        Lanes::Tracks(t) if t.len() == 1 => format!("track {}", t[0]),
        Lanes::Tracks(t) => format!("{} tracks", t.len()),
    }
}

/// A step's description when the client gives none, from its ops.
pub fn describe(ops: &[Op], rate: u32) -> String {
    let Some(first) = ops.first() else {
        return "Nothing".to_owned();
    };
    let mut d = match first {
        Op::Split { at, lanes, .. } => {
            format!("Split at {} on {}", clock(*at, rate), lanes_words(lanes))
        }
        Op::Trim { .. } => "Trim a region".to_owned(),
        Op::Slip { .. } => "Slip a region".to_owned(),
        Op::Stretch { .. } => "Stretch a region".to_owned(),
        Op::Move { to: To::At(at), .. } => format!("Move a region to {}", clock(*at, rate)),
        Op::Move { .. } => "Move a region".to_owned(),
        Op::Delete { .. } => "Delete a region".to_owned(),
        Op::DeleteRange {
            from, to, lanes, ..
        } => format!(
            "Delete {} to {} on {}",
            clock(*from, rate),
            clock(*to, rate),
            lanes_words(lanes)
        ),
        Op::Duplicate { at, .. } => format!("Duplicate a region to {}", clock(*at, rate)),
        Op::Insert { at, .. } => format!("Insert a region at {}", clock(*at, rate)),
        Op::Set { .. } => "Change a region".to_owned(),
        Op::Crossfade { .. } => "Crossfade".to_owned(),
        Op::MarkerAdd { at, .. } => format!("Add a marker at {}", clock(*at, rate)),
        Op::MarkerSet { .. } => "Change a marker".to_owned(),
        Op::MarkerDelete { .. } => "Delete a marker".to_owned(),
        Op::RegionMarkerAdd { .. } => "Add a marker in a region".to_owned(),
        Op::RegionMarkerSet { .. } => "Change a marker in a region".to_owned(),
        Op::RegionMarkerDelete { .. } => "Delete a marker in a region".to_owned(),
    };
    if ops.len() > 1 {
        d.push_str(&format!(" and {} more", ops.len() - 1));
    }
    d
}

/// Later sound moved along the timeline: on `lanes`, everything from `from` on, by `by`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Ripple {
    pub lanes: Vec<Lane>,
    pub from: u64,
    pub by: i64,
}

impl Ripple {
    /// What moves it all back.
    pub fn back(&self) -> Ripple {
        Ripple {
            lanes: self.lanes.clone(),
            from: self.from.saturating_add_signed(self.by),
            by: -self.by,
        }
    }

    /// These turned back: each moved back, the last first.
    pub fn all_back(ripples: &[Ripple]) -> Vec<Ripple> {
        ripples.iter().rev().map(Ripple::back).collect()
    }
}

/// What a step's ops say beside the list's change.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Outcome {
    /// The places used, where an op chose them (a snap): by lane, or `start`/`end`;
    /// `alone: true` after a stretch of one track by itself.
    pub places: Map<String, Value>,
    pub ripples: Vec<Ripple>,
}
