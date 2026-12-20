//! Estimates which pointer speed makes the pointer move equally far on two screens.
//!
//! Each computer tells the others how large its units of movement are. The computer whose mouse is
//! used compares this with its own screen. The result is only shown to the user, who decides
//! whether to use it.

use super::Service;
use input_emulation::pointer_scale;
use mousehole_ipc::POINTER_SPEED_RANGE;
use mousehole_share::PointerScale;
use std::collections::HashMap;

/// A speed that differs from the exact result by at most this factor is good enough to keep. Rounding
/// a suggestion changes it by a factor of 1.05 at most, so the computer that is told to use it finds
/// the speed of the other one good enough. The rest is for inaccurate arithmetic.
const TOLERANCE: f64 = 1.05 + 1e-9;

/// How this computer and its peers measure pointer movement.
pub(super) struct PointerScales {
    local: PointerScale,
    /// by certificate fingerprint
    peers: HashMap<String, PointerScale>,
}

impl PointerScales {
    pub(super) fn new() -> Self {
        Self {
            local: local_scale(),
            peers: Default::default(),
        }
    }
}

fn local_scale() -> PointerScale {
    PointerScale {
        units_per_metre: pointer_scale::units_per_metre().map_or(0, |units| units.round() as u32),
    }
}

/// The pointer speed of a peer with which the movement of our mouse goes equally far on both
/// screens. Movement sent to the peer is multiplied by its speed and divided by ours.
fn suggested_speed(
    our_speed: u16,
    ours: PointerScale,
    peer_speed: u16,
    peer: PointerScale,
) -> Option<u16> {
    if ours.units_per_metre == 0 || peer.units_per_metre == 0 {
        return None;
    }
    let exact =
        f64::from(our_speed) * f64::from(peer.units_per_metre) / f64::from(ours.units_per_metre);
    // Up and down have to count the same, because a speed that is too high for the way there is too
    // low for the way back.
    let off_by = (exact / f64::from(peer_speed)).max(f64::from(peer_speed) / exact);
    if off_by <= TOLERANCE {
        return Some(peer_speed);
    }
    // the estimate is not exact enough for single percents
    let step = if exact < 50.0 { 1.0 } else { 5.0 };
    let rounded = ((exact / step).round() * step) as u16;
    Some(rounded.clamp(*POINTER_SPEED_RANGE.start(), *POINTER_SPEED_RANGE.end()))
}

impl Service {
    /// A peer said how it measures pointer movement.
    pub(super) fn apply_pointer_scale(&mut self, fingerprint: &str, scale: PointerScale) {
        log::debug!("pointer scale of {fingerprint}: {scale:?}");
        self.pointer_scales
            .peers
            .insert(fingerprint.to_owned(), scale);
        self.update_pointer_suggestions();
    }

    /// Tell a peer that has just connected how this computer measures pointer movement.
    pub(super) fn send_pointer_scale(&mut self, fingerprint: &str) {
        self.share
            .send_pointer_scale(fingerprint.to_owned(), self.pointer_scales.local);
    }

    /// Calculate the suggestions again. Called after a pointer speed, a scale or the connected
    /// computers have changed. There is no suggestion for a computer that is not connected.
    pub(super) fn update_pointer_suggestions(&mut self) {
        let our_speed = self.config.pointer_speed();
        let ours = self.pointer_scales.local;
        for (handle, config, _) in self.client_manager.get_client_states() {
            let scale = self
                .share_peer(handle)
                .and_then(|fp| self.pointer_scales.peers.get(&fp).copied());
            let suggestion = scale
                .and_then(|scale| suggested_speed(our_speed, ours, config.pointer_speed, scale));
            if self
                .client_manager
                .set_suggested_pointer_speed(handle, suggestion)
            {
                self.broadcast_client(handle);
            }
        }
    }

    /// Notice if the user has changed the screen of this computer. The systems could report that,
    /// but each in its own way, and nothing depends on knowing it at once.
    pub(super) fn refresh_pointer_scale(&mut self) {
        let scale = local_scale();
        if self.pointer_scales.local == scale {
            return;
        }
        log::debug!("pointer scale of this computer: {scale:?}");
        self.pointer_scales.local = scale;
        let peers: Vec<String> = self.share_peers.keys().cloned().collect();
        for fingerprint in peers {
            self.send_pointer_scale(&fingerprint);
        }
        self.update_pointer_suggestions();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn scale(units_per_metre: u32) -> PointerScale {
        PointerScale { units_per_metre }
    }
    /// 1920x1080 pixels on 598 mm
    const PC: PointerScale = scale(3212);
    /// 1512x982 points on 302 mm
    const MACBOOK: PointerScale = scale(5007);

    #[test]
    fn suggestion_makes_distances_equal() {
        assert_eq!(suggested_speed(100, PC, 100, MACBOOK), Some(155));
        assert_eq!(suggested_speed(100, MACBOOK, 100, PC), Some(65));
        // follows the speed of this computer
        assert_eq!(suggested_speed(200, PC, 100, MACBOOK), Some(310));
        assert_eq!(suggested_speed(20, PC, 100, MACBOOK), Some(31));
    }

    #[test]
    fn a_speed_that_fits_is_kept() {
        assert_eq!(suggested_speed(100, MACBOOK, 100, MACBOOK), Some(100));
        assert_eq!(suggested_speed(100, PC, 160, MACBOOK), Some(160));
        assert_eq!(suggested_speed(100, PC, 170, MACBOOK), Some(155));
    }

    #[test]
    fn suggestion_stays_in_range_and_needs_both_screens() {
        assert_eq!(suggested_speed(800, PC, 100, MACBOOK), Some(1000));
        assert_eq!(suggested_speed(10, MACBOOK, 100, PC), Some(10));
        assert_eq!(suggested_speed(100, PC, 100, scale(0)), None);
        assert_eq!(suggested_speed(100, scale(0), 100, PC), None);
    }

    /// Otherwise accepting the suggestions on both computers in turn would never end.
    #[test]
    fn after_accepting_a_suggestion_the_other_computer_suggests_no_change() {
        let (low, high) = (*POINTER_SPEED_RANGE.start(), *POINTER_SPEED_RANGE.end());
        let a = scale(3000);
        // from 1000 units per metre (25 per inch) to 20000 (500 per inch)
        for b in (1000..=20000).step_by(37).map(scale) {
            for speed_a in low..=high {
                let speed_b = suggested_speed(speed_a, a, 100, b).unwrap();
                let back = suggested_speed(speed_b, b, speed_a, a).unwrap();
                if speed_b > low && speed_b < high {
                    assert_eq!(
                        back, speed_a,
                        "{speed_a}% with {a:?}, {speed_b}% with {b:?}"
                    );
                }
                // At the end of the range A may have to change too, but then both are content.
                let again = suggested_speed(back, a, speed_b, b).unwrap();
                assert_eq!(again, speed_b, "{back}% with {a:?}, {speed_b}% with {b:?}");
            }
        }
    }
}
