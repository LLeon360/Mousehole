//! Undoes the mouse speed that Windows applies to emulated movement.
//!
//! Windows multiplies relative movement from `SendInput` by the mouse speed from its settings, like
//! that of a real mouse. The movement has already been through the settings of the computer whose
//! mouse is used, so without this the pointer would move by another distance than it was told to.

#[cfg(windows)]
pub(crate) use system::MouseSpeed;

/// The factor for `slider`, the position in the mouse settings from 1 to 20. With acceleration, it
/// depends on how fast the mouse is moved, so there is no factor to undo and the result is `None`.
fn factor(slider: i32, acceleration: bool) -> Option<f64> {
    if acceleration {
        return None;
    }
    let n = f64::from(slider);
    match slider {
        1 => Some(1.0 / 32.0),
        2 => Some(1.0 / 16.0),
        3..=10 => Some((n - 2.0) / 8.0),
        11..=20 => Some(1.0 + (n - 10.0) / 4.0),
        _ => None,
    }
}

#[cfg(windows)]
mod system {
    use std::ffi::c_void;
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETMOUSE, SPI_GETMOUSESPEED, SYSTEM_PARAMETERS_INFO_ACTION, SystemParametersInfoW,
    };

    /// How often to look whether the user has changed the mouse settings.
    const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

    pub(crate) struct MouseSpeed {
        factor: f64,
        read_at: Instant,
    }

    impl MouseSpeed {
        pub(crate) fn new() -> Self {
            Self {
                factor: read_factor().unwrap_or(1.0),
                read_at: Instant::now(),
            }
        }

        /// The movement to pass to `SendInput` so that the pointer moves by `dx` and `dy`.
        pub(crate) fn undo(&mut self, dx: f64, dy: f64) -> (f64, f64) {
            if self.read_at.elapsed() >= REFRESH_INTERVAL {
                *self = Self::new();
            }
            (dx / self.factor, dy / self.factor)
        }
    }

    pub(super) fn read_factor() -> Option<f64> {
        let mut slider = 0i32;
        // two thresholds and whether the pointer is accelerated
        let mut mouse = [0i32; 3];
        let read = |action: SYSTEM_PARAMETERS_INFO_ACTION, value: *mut c_void| unsafe {
            SystemParametersInfoW(action, 0, Some(value), Default::default()).is_ok()
        };
        let known = read(SPI_GETMOUSESPEED, (&raw mut slider).cast())
            && read(SPI_GETMOUSE, (&raw mut mouse).cast());
        known
            .then(|| super::factor(slider, mouse[2] != 0))
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factor_of_each_slider_position() {
        let known = |slider| factor(slider, false);
        assert_eq!(known(1), Some(0.03125));
        assert_eq!(known(2), Some(0.0625));
        assert_eq!(known(5), Some(0.375));
        assert_eq!(known(10), Some(1.0));
        assert_eq!(known(11), Some(1.25));
        assert_eq!(known(20), Some(3.5));
        assert_eq!(known(0), None);
        assert_eq!(known(21), None);
        assert_eq!(factor(10, true), None);
    }

    /// Only reads the settings. `--nocapture` shows the factor, to compare it with them.
    #[cfg(windows)]
    #[test]
    fn movement_is_divided_by_the_factor_of_this_computer() {
        let factor = system::read_factor();
        println!("mouse speed factor: {factor:?}");
        let factor = factor.unwrap_or(1.0);
        assert_eq!(
            MouseSpeed::new().undo(3.0, -6.0),
            (3.0 / factor, -6.0 / factor)
        );
    }
}
