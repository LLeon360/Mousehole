//! How large the units are in which this computer measures pointer movement.
//!
//! Windows uses physical pixels and macOS points. Their size depends on the screen, so the same
//! number moves the pointer by a different distance on each computer.

/// How many units of movement fit into a metre of the main screen, or `None` if its size is not
/// known. Cheap enough to be repeated every few seconds to notice changes.
pub fn units_per_metre() -> Option<f64> {
    #[cfg(windows)]
    {
        windows::units_per_metre()
    }
    #[cfg(target_os = "macos")]
    {
        macos::units_per_metre()
    }
    // Wayland does not tell programs the size, and X11 often reports an invented one.
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// `size` is in units of movement. The result is `None` if the size in millimetres cannot be true.
#[cfg(any(windows, target_os = "macos", test))]
fn density(size: (f64, f64), millimetres: (f64, f64)) -> Option<f64> {
    /// Text on a real screen is readable at a normal distance. Projectors and virtual machines
    /// often report sizes that lead to values outside of this range.
    const PLAUSIBLE_UNITS_PER_INCH: std::ops::RangeInclusive<f64> = 25.0..=500.0;
    /// Some televisions report their aspect ratio in place of their size.
    const ASPECT_RATIOS: [(f64, f64); 4] =
        [(160.0, 90.0), (160.0, 100.0), (16.0, 9.0), (16.0, 10.0)];

    let positive = |(a, b): (f64, f64)| a > 0.0 && b > 0.0;
    if !positive(size) || !positive(millimetres) || ASPECT_RATIOS.contains(&millimetres) {
        return None;
    }
    // The diagonal stays correct if the screen is rotated and only one of the two sizes says so.
    let per_metre = size.0.hypot(size.1) / millimetres.0.hypot(millimetres.1) * 1000.0;
    PLAUSIBLE_UNITS_PER_INCH
        .contains(&(per_metre * 0.0254))
        .then_some(per_metre)
}

#[cfg(windows)]
mod windows {
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetDC, GetDeviceCaps, HORZSIZE,
        ReleaseDC, VERTSIZE,
    };
    use windows::core::PCWSTR;

    pub(super) fn units_per_metre() -> Option<f64> {
        super::density(screen_pixels()?, screen_millimetres())
    }

    /// The resolution of the main screen. `GetDeviceCaps` would return scaled pixels to a program
    /// that is not aware of the display scaling, while this always returns physical ones.
    fn screen_pixels() -> Option<(f64, f64)> {
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        unsafe { EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut mode) }
            .as_bool()
            .then(|| (f64::from(mode.dmPelsWidth), f64::from(mode.dmPelsHeight)))
    }

    /// Both are 0 if Windows does not answer.
    fn screen_millimetres() -> (f64, f64) {
        unsafe {
            let dc = GetDC(None);
            if dc.is_invalid() {
                return (0.0, 0.0);
            }
            let size = (
                f64::from(GetDeviceCaps(Some(dc), HORZSIZE)),
                f64::from(GetDeviceCaps(Some(dc), VERTSIZE)),
            );
            ReleaseDC(None, dc);
            size
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use core_graphics::display::CGDisplay;

    pub(super) fn units_per_metre() -> Option<f64> {
        let display = CGDisplay::main();
        let points = display.bounds().size;
        let millimetres = display.screen_size();
        super::density(
            (points.width, points.height),
            (millimetres.width, millimetres.height),
        )
        .filter(|&units| !is_assumed(units))
    }

    /// macOS calculates the size from 72 units per inch if the screen does not report any.
    fn is_assumed(units_per_metre: f64) -> bool {
        (units_per_metre * 0.0254 - 72.0).abs() < 0.05
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screens_of_ordinary_size_are_measured() {
        let monitor = density((1920.0, 1080.0), (598.0, 336.0)).unwrap();
        assert!((monitor - 3211.0).abs() < 5.0, "{monitor}");
        let rotated = density((1080.0, 1920.0), (598.0, 336.0)).unwrap();
        assert!((monitor - rotated).abs() < 1e-6);
        let macbook = density((1512.0, 982.0), (302.0, 196.0)).unwrap();
        assert!((macbook - 5007.0).abs() < 10.0, "{macbook}");
    }

    #[test]
    fn impossible_screen_sizes_are_unknown() {
        for millimetres in [
            (0.0, 0.0),
            (598.0, 0.0),
            (-1.0, -1.0),
            (160.0, 90.0),
            (40.0, 30.0),
            (4000.0, 2250.0),
        ] {
            assert_eq!(density((1920.0, 1080.0), millimetres), None);
        }
        assert_eq!(density((0.0, 0.0), (598.0, 336.0)), None);
    }

    /// Only reads, so it is safe to run on a computer that is in use. `--nocapture` shows the value.
    #[test]
    fn this_computer_can_be_measured() {
        println!("units per metre: {:?}", units_per_metre());
    }
}
