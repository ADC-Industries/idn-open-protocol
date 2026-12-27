//! Whether a list keeps the rules ([`check`]), and when two regions are a crossfade.

use super::{R, Refused, no};
use crate::record::edit::{
    EditList, Ground, Lane, MARKERS_MAX, REGIONS_MAX, Region, STRETCH_MIN_MS,
};
use crate::stretch::{SPEED_MAX, SPEED_MIN};
use std::collections::HashSet;

/// Whether two regions of a lane (holding `n` samples) overlap as a crossfade: the
/// earlier one's fade-out and the later one's fade-in over exactly the overlap.
pub fn crossfaded(a: &Region, b: &Region, n: u64) -> bool {
    let (e, l) = if a.at <= b.at { (a, b) } else { (b, a) };
    let (e_end, l_end) = (e.end(n), l.end(n));
    e.at < l.at
        && e_end > l.at
        && e_end <= l_end
        && e.fade_out.is_some_and(|f| f.len == e_end - l.at)
        && l.fade_in.is_some_and(|f| f.len == e_end - l.at)
}

/// Whether a list keeps the rules: its limits, each region inside its lane's
/// recording, and no overlap but a crossfade.
pub fn check(l: &EditList, g: &dyn Ground) -> R<()> {
    if l.regions.len() > REGIONS_MAX {
        return Err(Refused::Limit("regions"));
    }
    let marks = l.markers.len() + l.regions.iter().map(|r| r.markers.len()).sum::<usize>();
    if marks > MARKERS_MAX {
        return Err(Refused::Limit("markers"));
    }
    let stretch_min = u64::from(l.rate) * STRETCH_MIN_MS / 1000;
    for r in &l.regions {
        let Some(n) = g.len(r.lane) else {
            return no(format!("no {} in the recording", r.lane.words()));
        };
        let Some(out) = r.out else {
            if g.growing() {
                continue;
            }
            return no(format!(
                "region {}: open-ended in a finished recording",
                r.id
            ));
        };
        if r.start >= out || out > n {
            return no(format!(
                "that lies outside what is recorded on {}",
                r.lane.words()
            ));
        }
        let len = r.len_now(n);
        if len == 0 {
            return no("that would leave a region under 1 sample");
        }
        if r.stretched() {
            let ratio = r.ratio(n);
            if len < stretch_min {
                return no(format!(
                    "a stretched region must stay {STRETCH_MIN_MS} ms long at least"
                ));
            }
            if !(SPEED_MIN * 0.98..=SPEED_MAX * 1.02).contains(&ratio) {
                return no(format!("speed: {SPEED_MIN} to {SPEED_MAX}"));
            }
        }
        if [r.fade_in, r.fade_out]
            .iter()
            .flatten()
            .any(|f| f.len > len)
        {
            return no(format!("region {}: a fade longer than the region", r.id));
        }
    }
    let lanes: HashSet<Lane> = l.regions.iter().map(|r| r.lane).collect();
    for lane in lanes {
        let n = g.len(lane).unwrap_or(0);
        let on = l.lane(lane);
        for (i, a) in on.iter().enumerate() {
            let Some(b) = on.get(i + 1) else { break };
            let a_end = a.end(n);
            if a_end <= b.at {
                continue;
            }
            let third = on.get(i + 2).is_some_and(|c| a_end > c.at);
            if !crossfaded(a, b, n) || third {
                return no(format!(
                    "that would put a region over another on {}",
                    lane.words()
                ));
            }
        }
    }
    Ok(())
}
