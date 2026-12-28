//! Reading what the commands are given: colours, views, timers, formats, the starters,
//! stream addresses and options, and how a stream is shown (its health, its label).

use super::*;

/// The starters' names and what each brings, for the API.
pub(super) fn starters_list(json: &str) -> Value {
    let all: Value = serde_json::from_str(json).unwrap_or_default();
    Value::Array(
        all.as_array()
            .into_iter()
            .flatten()
            .map(|s| json!({"name": s["name"], "about": s["about"]}))
            .collect(),
    )
}

/// The keys `stream_add` takes (§S.30), as the typed `Command::StreamAdd` has them (a test
/// holds the two together).
pub(super) const STREAM_ADD_FIELDS: &[&str] = &[
    "url",
    "file",
    "tracks",
    "via",
    "backup",
    "backup_via",
    "record",
    "name",
    "mix",
    "size",
    "codec",
    "video_mbps",
    "split_s",
    "split_mb",
    "adaptive",
    "floor_mbps",
];

/// Refuses a `stream_add` body with both a `url` and a `file`: the file was passed over, and
/// nothing was recorded, unsaid.
pub(super) fn one_target(v: &Value) -> Result<(), String> {
    let given = |k: &str| v[k].as_str().is_some_and(|s| !s.trim().is_empty());
    if given("url") && given("file") {
        return Err("give url or file, not both (to record what is streamed: record)".into());
    }
    Ok(())
}

/// The sizes a stream or recording may have, each way: smaller ones not every encoder
/// takes.
const STREAM_SIDE: std::ops::RangeInclusive<usize> = 64..=8192;

/// A destination's own `size` (`"1280x720"`), if it has one: each side within
/// [`STREAM_SIDE`] and even (4:2:0 pictures have no odd ones).
pub(super) fn stream_size(v: &Value) -> Result<Option<(usize, usize)>, String> {
    let Some(sz) = v["size"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    idn_common::text::parse_size(sz)
        .filter(|(w, h)| {
            [w, h]
                .into_iter()
                .all(|n| STREAM_SIDE.contains(n) && n.is_multiple_of(2))
        })
        .map(Some)
        .ok_or_else(|| {
            format!(
                "size: WxH, as 1280x720, each an even number from {} to {}",
                STREAM_SIDE.start(),
                STREAM_SIDE.end()
            )
        })
}

/// Keys people give `stream_add` that it takes under another name, and what to say.
pub(super) const STREAM_ADD_HINTS: &[(&str, &str)] = &[
    ("width", "give the picture size as \"size\": \"1280x720\""),
    ("height", "give the picture size as \"size\": \"1280x720\""),
    (
        "resolution",
        "give the picture size as \"size\": \"1280x720\"",
    ),
    ("format", "give the picture size as \"size\": \"1280x720\""),
    ("bitrate", "give the video rate as \"video_mbps\" (Mbit/s)"),
    (
        "video_kbps",
        "give the video rate as \"video_mbps\" (Mbit/s)",
    ),
    ("path", "give a recording's file as \"file\""),
    ("input", "a single input is recorded with iso_add"),
];

/// A body with a key the command doesn't take is refused, naming the key (and the right
/// one where a common other name was given): a key silently skipped made something other
/// than what was asked (lab: `width`/`height` on `stream_add` gave the program's size). A
/// body that isn't an object is left to the command's own checks.
pub(super) fn known_fields(
    cmd: &str,
    v: &Value,
    known: &[&str],
    hints: &[(&str, &str)],
) -> Result<(), String> {
    let Some(map) = v.as_object() else {
        return Ok(());
    };
    match map.keys().find(|k| !known.contains(&k.as_str())) {
        None => Ok(()),
        Some(k) => Err(match hints.iter().find(|h| h.0 == k) {
            Some((_, say)) => format!("unknown field `{k}`: {say}"),
            None => format!("unknown field `{k}`: {cmd} takes {}", known.join(", ")),
        }),
    }
}

/// A stream's URL as its destination: RTMP(S) or SRT.
#[cfg(feature = "ffmpeg")]
pub(super) fn stream_destination(u: &str) -> Option<idn_ffmpeg::gateway::Destination> {
    use idn_ffmpeg::gateway::Destination;
    if u.starts_with("srt://") {
        Some(Destination::Srt(u.into()))
    } else if u.starts_with("rtmp://") || u.starts_with("rtmps://") {
        Some(Destination::Rtmp(u.into()))
    } else {
        None
    }
}

/// A destination's options from `stream_add` (§S.30): a stream adapts its rate if
/// `adaptive` (off by default) down to `floor_mbps`, sent from the
/// address in `v[via]`.
#[cfg(feature = "ffmpeg")]
pub(super) fn stream_options(
    v: &Value,
    via: &str,
    dest: &idn_ffmpeg::gateway::Destination,
) -> Result<idn_ffmpeg::gateway::AddOptions, String> {
    use idn_ffmpeg::gateway::{AddOptions, Destination};
    if dest.is_file() {
        return Ok(AddOptions::default());
    }
    let addr = match v[via].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(a) => Some(
            a.parse::<std::net::IpAddr>()
                .map_err(|_| format!("{via}: an address of this machine, like 192.168.1.20"))?,
        ),
        None => None,
    };
    if addr.is_some() && matches!(dest, Destination::Srt(_)) {
        return Err(format!("{via}: for RTMP; SRT goes the system's way"));
    }
    let floor = v["floor_mbps"]
        .as_f64()
        .filter(|f| *f > 0.0)
        .unwrap_or(STREAM_FLOOR_MBPS);
    Ok(AddOptions {
        own_encoder: false,
        adaptive_floor_mbps: v["adaptive"].as_bool().unwrap_or(false).then_some(floor),
        via: addr,
    })
}

/// A destination's health (§S.30): `"ok"`, `"warning"` (slowed, or behind) or `"error"`
/// (down), and why.
#[cfg(feature = "ffmpeg")]
pub(super) fn health(d: &idn_ffmpeg::gateway::DestinationStatus) -> (&'static str, String) {
    use idn_ffmpeg::gateway::State;
    let mbps = |k: u32| k as f64 / 1000.0;
    match &d.state {
        State::Failed(e) => ("error", format!("stopped: {e}")),
        // (Not a connection's trouble: a recording has none.)
        State::Retrying(e) if e == "no encoder" => ("error", format!("Retrying ({e})")),
        State::Retrying(e) => ("error", format!("reconnecting ({e})")),
        State::Connecting if d.reconnects > 0 => ("error", "reconnecting".into()),
        State::Live if d.adaptive && d.video_kbps < d.target_kbps => (
            "warning",
            format!(
                "the upload can't keep up: video at {:.1} of {:.1} Mbit/s",
                mbps(d.video_kbps),
                mbps(d.target_kbps)
            ),
        ),
        // Pictures not encoded: a recording with gaps, a stream that stutters.
        State::Live if d.skipping => (
            "warning",
            format!(
                "the encoder can't keep up: {} pictures skipped",
                d.skipped_pictures
            ),
        ),
        // Nothing written for seconds while live: its mix or input was removed (a mix's
        // stream or an ISO recording then stopped with nothing said).
        State::Live if !d.paused && d.bytes > 0 && d.sent_kbps == 0 && d.lag_ms <= 1500 => {
            ("error", "nothing to send: its mix or input is gone".into())
        }
        State::Live if d.disk_cuts > 0 => (
            "warning",
            format!(
                "the disk can't keep up: {} time(s) the recording was cut: its file ends there, and a new one begins once the disk caught up, with a gap between them",
                d.disk_cuts
            ),
        ),
        State::Live if d.lag_ms > 1500 => (
            "warning",
            format!(
                "{:.1} s behind (the {} can't keep up)",
                d.lag_ms as f64 / 1000.0,
                // (A recording's target is a file's path, a stream's an address.)
                if d.target.contains("://") {
                    "connection"
                } else {
                    "disk"
                }
            ),
        ),
        _ => ("ok", String::new()),
    }
}

/// What feeds an input's own recording now.
#[cfg(feature = "ffmpeg")]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct IsoFeed {
    /// Its input is gone.
    pub(super) ended: bool,
    /// Its input has had no picture since it began, seconds ago.
    pub(super) no_picture: bool,
    /// It gives way with no pictures at all, or did a moment ago: nothing may be written.
    pub(super) takes_none: bool,
}

/// An input's own recording's health: [`health`], but that one that gives way with no pictures
/// isn't one with nothing to send while its input is there (one whose input was removed was
/// `ok` for as long as they gave way), and that one whose input never had a picture says that
/// nothing is recorded (an input with sound alone left an empty file, `ok` all along).
#[cfg(feature = "ffmpeg")]
pub(super) fn iso_health(
    d: &idn_ffmpeg::gateway::DestinationStatus,
    feed: &IsoFeed,
) -> (&'static str, String) {
    use idn_ffmpeg::gateway::State;
    let begins = matches!(d.state, State::Connecting) && d.reconnects == 0 && !d.paused;
    if begins && feed.ended {
        return ("error", "nothing is recorded: its input is gone".into());
    }
    if begins && feed.no_picture {
        let why = "nothing is recorded: its input has no picture yet (its sound is recorded only with pictures)";
        return ("warning", why.into());
    }
    if feed.takes_none && !feed.ended {
        let mut d = d.clone();
        d.paused = true;
        return health(&d);
    }
    health(d)
}

/// `#rrggbb` as Y'CbCr.
pub(super) fn parse_colour(s: &str) -> Option<Ycc> {
    crate::scene::parse_colour(s)
}

/// An input's label from its address: its host and last part, no login, no query and no
/// stream key (an RTMP address's last part: the one before it then).
pub(super) fn stream_label(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    // (The query goes first: an `@` in it isn't a login's.)
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let host = match host.split(':').next() {
        Some(h) if !h.is_empty() => h,
        _ => "stream",
    };
    // (Nor a login whose password has a `/` in it.)
    let last = path
        .rsplit('/')
        .filter(|p| !p.is_empty())
        .skip(usize::from(crate::address::is_rtmp(url)))
        .map(|p| p.rsplit_once('@').map_or(p, |(_, p)| p))
        .find(|p| !p.is_empty() && !p.contains(':'))
        .filter(|p| *p != host);
    match last {
        Some(l) => format!("{host} {l}"),
        None => host.to_owned(),
    }
}

/// A virtual shot's view from JSON: `{"x", "y", "zoom"}` (the whole picture where missing).
pub(super) fn view_from_json(v: &Value) -> crate::View {
    let f = |k: &str, d: f64| v[k].as_f64().unwrap_or(d) as f32;
    crate::View {
        x: f("x", 0.5),
        y: f("y", 0.5),
        zoom: f("zoom", 1.0),
    }
}

/// A timer's mode from the API's JSON: `"mode": "down"` with `"seconds"` (a number, or
/// `"m:ss"`), `"up"`, or
/// `"until"` with `"until": "HH:MM"`.
pub(super) fn timer_mode(v: &Value) -> Result<TimerMode, String> {
    Ok(match v["mode"].as_str().unwrap_or("down") {
        "down" => TimerMode::Down(
            Duration::try_from_secs_f64(
                rules::seconds_of(&v["seconds"])
                    .ok_or("seconds: how long (a number, or \"m:ss\")")?
                    .clamp(0.0, 360_000.0),
            )
            .map_err(|e| e.to_string())?,
        ),
        "up" => TimerMode::Up,
        "until" => {
            let at = v["until"].as_str().unwrap_or("");
            let (h, m) = at
                .split_once(':')
                .and_then(|(h, m)| {
                    Some((h.trim().parse::<u8>().ok()?, m.trim().parse::<u8>().ok()?))
                })
                .filter(|(h, m)| *h < 24 && *m < 60)
                .ok_or("until: HH:MM")?;
            TimerMode::Until { hour: h, minute: m }
        }
        _ => return Err("mode: down, up or until".into()),
    })
}

/// `1080p30`, `2160p30`, `1280x720@60`, `1080p59.94` → (width, height, (num, den)).
pub fn parse_format(s: &str) -> Option<(usize, usize, (u32, u32))> {
    let fps = |f: &str| -> Option<(u32, u32)> {
        Some(match f {
            "29.97" => (30000, 1001),
            "59.94" => (60000, 1001),
            n => (n.parse::<u32>().ok().filter(|n| (1..=120).contains(n))?, 1),
        })
    };
    if let Some((h, f)) = s.split_once('p') {
        let h: usize = h.parse().ok()?;
        let w = match h {
            720 => 1280,
            1080 => 1920,
            1440 => 2560,
            2160 => 3840,
            _ => return None,
        };
        return Some((w, h, fps(f)?));
    }
    let (size, f) = s.split_once('@')?;
    let (w, h) = idn_common::text::parse_size(size)?;
    (w >= 16 && h >= 16 && w <= 7680 && h <= 4320).then_some((w & !1, h, fps(f)?))
}
