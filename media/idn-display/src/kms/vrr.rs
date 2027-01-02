//! Variable refresh on a leased screen: the screen waits for its next picture, up to the
//! longest its range allows, and refreshes when it is there. So whoever hands the pictures
//! over times the refreshes (`crate::genlock`).
//!
//! The kernel's two properties for it: the connector says `vrr_capable` (the display and the
//! driver can), and `VRR_ENABLED` on the CRTC switches it. The Vulkan driver, which sets the
//! mode and flips the pictures on the same lease, is not asked and knows nothing of it.

use super::Card;
use drm::control::{Device as _, PropertyValueSet, connector, crtc, property};

/// A screen with variable refresh, and whether it is switched on.
pub(super) struct Adaptive {
    crtc: crtc::Handle,
    enabled: property::Handle,
    on: bool,
}

/// The property of `props` called `name`, and its value.
fn named(card: &Card, props: &PropertyValueSet, name: &[u8]) -> Option<(property::Handle, u64)> {
    props.iter().find_map(|(h, v)| {
        let it = card
            .get_property(*h)
            .is_ok_and(|i| i.name().to_bytes() == name);
        it.then_some((*h, *v))
    })
}

impl Adaptive {
    /// The lease's screen on `connector`; `None` where it has no variable refresh.
    pub(super) fn of(card: &Card, connector: connector::Handle) -> Option<Adaptive> {
        let can = named(card, &card.get_properties(connector).ok()?, b"vrr_capable")?;
        if can.1 != 1 {
            return None;
        }
        let crtc = card.resource_handles().ok()?.crtcs().first().copied()?;
        let (enabled, on) = named(card, &card.get_properties(crtc).ok()?, b"VRR_ENABLED")?;
        Some(Adaptive {
            crtc,
            enabled,
            on: on == 1,
        })
    }

    pub(super) fn is_on(&self) -> bool {
        self.on
    }

    /// Switches it. (Waits for the screen to have taken it: a refresh or two.)
    pub(super) fn switch(&mut self, card: &Card, on: bool) -> std::io::Result<()> {
        card.set_property(self.crtc, self.enabled, u64::from(on))?;
        self.on = on;
        Ok(())
    }
}
