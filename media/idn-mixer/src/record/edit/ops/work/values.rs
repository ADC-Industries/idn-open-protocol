//! A region's own values set, two regions crossfaded, and the list's markers found.

use super::Work;
use crate::record::edit::ops::{R, Refused, Values, no};
use crate::record::edit::{Curve, FADE_MAX_SECS, Fade, Lane, Marker};

impl Work<'_> {
    pub(super) fn set(&mut self, id: &str, v: &Values) -> R<()> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        let rate = u64::from(self.l.rate);
        let r = &mut self.l.regions[i];
        let sound =
            v.gain_db.is_some() || v.mute.is_some() || v.fade_in.is_some() || v.fade_out.is_some();
        if r.lane == Lane::All && sound {
            return no("the cut lane's regions take a name and a colour only");
        }
        let len = r.len_now(n);
        for f in [v.fade_in, v.fade_out].into_iter().flatten().flatten() {
            if f.len > len || f.len > FADE_MAX_SECS * rate {
                return no(format!("a fade: inside its region, to {FADE_MAX_SECS} s"));
            }
        }
        if let Some(g) = v.gain_db {
            r.gain_db = g;
        }
        if let Some(m) = v.mute {
            r.mute = m;
        }
        if let Some(x) = &v.name {
            r.name.clone_from(x);
        }
        if let Some(x) = &v.colour {
            r.colour.clone_from(x);
        }
        if let Some(f) = v.fade_in {
            r.fade_in = f;
        }
        if let Some(f) = v.fade_out {
            r.fade_out = f;
        }
        Ok(())
    }

    pub(super) fn crossfade(&mut self, left: &str, right: &str, len: u64, curve: Curve) -> R<()> {
        let (l, r) = (
            self.l.regions[self.idx(left)?].clone(),
            self.l.regions[self.idx(right)?].clone(),
        );
        if l.lane != r.lane || l.lane == Lane::All || l.id == r.id {
            return no("crossfade: two regions of one track");
        }
        if len == 0 {
            return no("crossfade: len above 0");
        }
        let n = self.n(l.lane);
        let (l_end, r_at) = (l.end(n), r.at);
        if l.at >= r.at || l_end < r_at {
            return no("crossfade: the two regions must touch, left before right");
        }
        // (One there already is taken back to its join first.)
        let join = r_at + (l_end - r_at) / 2;
        let before = len / 2;
        let Some(new_start) = join.checked_sub(before) else {
            return no("crossfade: no room before the join");
        };
        let uncover = |e: Refused| match e {
            Refused::Other(e) => Refused::Other(format!("crossfade: {e}")),
            e => e,
        };
        self.set_end(left, join + (len - before)).map_err(uncover)?;
        self.set_start(right, new_start).map_err(uncover)?;
        let fade = Some(Fade { len, curve });
        let i = self.idx(left)?;
        self.l.regions[i].fade_out = fade;
        let i = self.idx(right)?;
        self.l.regions[i].fade_in = fade;
        let (a, b) = (
            &self.l.regions[self.idx(left)?],
            &self.l.regions[self.idx(right)?],
        );
        if !self.crossfaded(a, b) {
            return no("crossfade: longer than one of the regions");
        }
        Ok(())
    }

    pub(super) fn marker_count(&self) -> usize {
        self.l.markers.len()
            + self
                .l
                .regions
                .iter()
                .map(|r| r.markers.len())
                .sum::<usize>()
    }

    pub(super) fn marker(&mut self, id: &str) -> R<&mut Marker> {
        match self.l.markers.iter_mut().find(|m| m.id == id) {
            Some(m) => Ok(m),
            None => no(format!("no marker {id}")),
        }
    }
}
