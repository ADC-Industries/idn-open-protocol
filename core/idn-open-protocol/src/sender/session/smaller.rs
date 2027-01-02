//! A receiver on this machine that wants a smaller picture (§E.26): its use of that size's
//! rings, from their offer to the change to another size's, the full picture's, or the
//! connection.

use super::*;

/// One size's rings as a receiver uses them.
struct SmallUse {
    key: SmallKey,
    /// (Before `set`: dropped before it.)
    take: Option<Take<Arc<MachineRings>>>,
    set: RingUse<Arc<MachineRings>>,
    /// The generation offered, and the one its pictures were told to come from
    /// (`x_idn_machine_from`).
    offered: Option<u64>,
    told: Option<u64>,
}

impl SmallUse {
    /// Its pictures come from these rings.
    fn on(&self) -> bool {
        self.told.is_some() && self.told == self.offered
    }

    /// How its pictures are made, once the receiver took these rings.
    fn way(&self) -> Option<SmallWay> {
        let take = self.take.as_ref()?;
        Some(if take.gpu.is_some() && !self.set.machine.off_gpu() {
            SmallWay::Gpu
        } else {
            SmallWay::Samples
        })
    }
}

/// How a picture went to a receiver that wants it smaller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SmallSent {
    /// Through a smaller size's rings.
    Yes,
    /// Not for it: one of those left out for one in N, or older than one it had.
    LeftOut,
    /// Not from there (yet).
    No,
}

/// A receiver's use of the smaller sizes' rings: those its pictures come from, and while it
/// changes, those it is to have next. (It goes on with the first until it took the second:
/// nothing is encoded for it in between.)
#[derive(Default)]
pub(super) struct SmallRings {
    uses: Vec<SmallUse>,
}

impl SmallRings {
    /// The receiver's pictures come from a smaller size's rings.
    pub(super) fn on(&self) -> bool {
        self.uses.iter().any(SmallUse::on)
    }

    /// `f` for a receiver that wants it as `key` has it: put in those rings, which it is
    /// offered, and told of once it took them.
    pub(super) fn serve(
        &mut self,
        cx: &Ctx,
        f: &Arc<MediaFrame>,
        key: SmallKey,
    ) -> io::Result<SmallSent> {
        let client = cx.client;
        if self.uses.last().is_none_or(|u| u.key != key) {
            // (Asked for the last one again: that is the next now.)
            let there = self.uses.iter().position(|u| u.key == key);
            let next = match there {
                Some(i) => self.uses.remove(i),
                None => SmallUse {
                    key,
                    take: None,
                    set: RingUse::new(cx.cache.small.get(key), false),
                    offered: None,
                    told: None,
                },
            };
            self.uses.retain(SmallUse::on);
            self.uses.push(next);
        }
        let u = self.uses.last_mut().expect("just put there");
        let pic = cx.cache.small_picture(&u.set.machine, f, key);
        if !matches!(pic, InRing::Stale)
            && u.set.machine.has_pictures()
            && let Some((generation, offer)) = u
                .set
                .machine
                .offer_with(&format!(r#" size="{}x{}""#, key.size.0, key.size.1))
            && u.offered != Some(generation)
        {
            send_text(cx.w, kind::CONTROL, &offer)?;
            u.offered = Some(generation);
        }
        let taken = u
            .offered
            .is_some_and(|g| client.small_ok.lock_ok().as_deref() == Some(g.to_string().as_str()));
        // (On the GPU in 8 bits: all these rings have there.)
        let gpu = client.small_gpu.load(Ordering::Relaxed);
        let mode = taken.then(|| gpu.then_some(crate::picture::Depth::Eight));
        // (A new generation of the same rings: read as before until it is answered.)
        if (taken || u.told.is_none()) && u.take.as_ref().map(|t| t.gpu) != mode {
            u.take = mode.map(|gpu| Take::new(u.set.machine.clone(), gpu));
        }
        if taken
            && let InRing::At(seq) = pic
            && u.told != u.offered
        {
            let generation = u.offered.unwrap_or_default();
            send_text(
                cx.w,
                kind::CONTROL,
                &format!(r#"<x_idn_machine_from gen="{generation}" pic="{seq}"/>"#),
            )?;
            u.told = u.offered;
            // (The receiver let go of the others with this.)
            let u = self.uses.pop().expect("the last one");
            self.uses.clear();
            self.uses.push(u);
        }
        let u = self.uses.last().expect("still there");
        if u.on() && pic != InRing::No {
            u.way().unwrap_or(SmallWay::Samples).set(client);
            return Ok(match pic {
                InRing::At(_) => SmallSent::Yes,
                _ => SmallSent::LeftOut,
            });
        }
        // Until then, from the rings it has its pictures from.
        let next = u.way().filter(|w| *w == SmallWay::Samples);
        let sent = self.go_on(cx, f);
        // (The next rings are written from the samples: wanted before they can be told.)
        if let Some(w) = next {
            w.set(client);
        }
        Ok(sent)
    }

    /// `f` for a receiver whose pictures still come from a smaller size's rings, while it
    /// waits for others (another size's, the full picture's).
    pub(super) fn go_on(&self, cx: &Ctx, f: &Arc<MediaFrame>) -> SmallSent {
        let Some(u) = self.uses.iter().find(|u| u.on()) else {
            SmallWay::Connection.set(cx.client);
            return SmallSent::No;
        };
        u.way().unwrap_or(SmallWay::Samples).set(cx.client);
        match cx.cache.small_picture(&u.set.machine, f, u.key) {
            InRing::At(_) => SmallSent::Yes,
            InRing::Stale => SmallSent::LeftOut,
            InRing::No => SmallSent::No,
        }
    }

    /// The receiver's pictures come another way from now on; `say`: over the connection,
    /// which it is told (the full picture's rings say so themselves).
    pub(super) fn leave(&mut self, cx: &Ctx, say: bool) -> io::Result<()> {
        if self.uses.is_empty() {
            return Ok(());
        }
        let told = self.uses.iter().find_map(|u| u.told);
        self.uses.clear();
        *cx.client.small_ok.lock_ok() = None;
        SmallWay::Full.set(cx.client);
        match told.filter(|_| say) {
            Some(generation) => send_text(
                cx.w,
                kind::CONTROL,
                &format!(r#"<x_idn_machine_from gen="{generation}" pic="off"/>"#),
            ),
            None => Ok(()),
        }
    }
}
