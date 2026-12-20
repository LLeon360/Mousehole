//! Where a small window goes that belongs to the icon in the taskbar of Windows.

/// A rectangle in pixels of the screen. `right` and `bottom` are the first pixels outside it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        (self.left..self.right).contains(&x) && (self.top..self.bottom).contains(&y)
    }
}

/// The top left corner for a window of the given size, beside `icon` and `gap` away from it.
/// `work_area` is the part of the icon's screen that the taskbar does not cover. Without an
/// icon, the window goes to the bottom right corner, where Windows shows its own messages.
pub fn place(
    icon: Option<Rect>,
    work_area: Rect,
    (width, height): (i32, i32),
    gap: i32,
) -> (i32, i32) {
    let area = work_area;
    let Some(icon) = icon else {
        let corner = (area.right - gap - width, area.bottom - gap - height);
        return keep_inside(corner, area, (width, height), gap);
    };
    let center_x = icon.left + (icon.right - icon.left) / 2;
    let center_y = icon.top + (icon.bottom - icon.top) / 2;
    let beside_x = center_x - width / 2;
    let beside_y = center_y - height / 2;
    let above = (beside_x, icon.top.min(area.bottom) - gap - height);
    let below = (beside_x, icon.bottom.max(area.top) + gap);

    // The taskbar is on the side where the icon is outside the work area.
    let position = if center_y >= area.bottom {
        above
    } else if center_y < area.top {
        below
    } else if center_x < area.left {
        (icon.right.max(area.left) + gap, beside_y)
    } else if center_x >= area.right {
        (icon.left.min(area.right) - gap - width, beside_y)
    } else if center_y >= area.top + (area.bottom - area.top) / 2 {
        // A taskbar that hides itself does not reduce the work area, and the icons behind the
        // arrow are shown inside it.
        above
    } else {
        below
    };
    keep_inside(position, area, (width, height), gap)
}

/// If the window is larger than the area, its top left corner stays visible.
fn keep_inside(
    (x, y): (i32, i32),
    area: Rect,
    (width, height): (i32, i32),
    gap: i32,
) -> (i32, i32) {
    (
        x.min(area.right - gap - width).max(area.left + gap),
        y.min(area.bottom - gap - height).max(area.top + gap),
    )
}

/// `value` is in the units of a screen that is not scaled, which has 96 dots per inch.
pub fn scale(value: i32, dpi: u32) -> i32 {
    (i64::from(value) * i64::from(dpi) / 96) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    const SIZE: (i32, i32) = (280, 120);
    const GAP: i32 = 8;

    #[test]
    fn the_right_and_bottom_edges_are_outside() {
        let icon = rect(10, 20, 30, 40);
        assert!(icon.contains(10, 20) && icon.contains(29, 39));
        assert!(!icon.contains(30, 20) && !icon.contains(10, 40));
        assert!(!icon.contains(9, 20));
    }

    #[test]
    fn taskbar_at_the_bottom() {
        let icon = rect(1400, 1032, 1432, 1080);
        let place = place(Some(icon), rect(0, 0, 1920, 1032), SIZE, GAP);
        assert_eq!(place, (1416 - 140, 1032 - 8 - 120));
    }

    #[test]
    fn taskbar_at_the_top() {
        let icon = rect(1400, 0, 1432, 48);
        let place = place(Some(icon), rect(0, 48, 1920, 1080), SIZE, GAP);
        assert_eq!(place, (1416 - 140, 48 + 8));
    }

    #[test]
    fn taskbar_at_the_left() {
        let icon = rect(10, 900, 42, 932);
        let place = place(Some(icon), rect(62, 0, 1920, 1080), SIZE, GAP);
        assert_eq!(place, (62 + 8, 916 - 60));
    }

    #[test]
    fn taskbar_at_the_right() {
        let icon = rect(1870, 1000, 1902, 1032);
        let place = place(Some(icon), rect(0, 0, 1858, 1080), SIZE, GAP);
        // moved up, because it would reach below the screen
        assert_eq!(place, (1858 - 8 - 280, 1080 - 8 - 120));
    }

    #[test]
    fn taskbar_that_hides_itself() {
        let screen = rect(0, 0, 1920, 1080);
        let bottom = place(Some(rect(1400, 1032, 1432, 1080)), screen, SIZE, GAP);
        assert_eq!(bottom, (1416 - 140, 1032 - 8 - 120));
        let top = place(Some(rect(1400, 0, 1432, 48)), screen, SIZE, GAP);
        assert_eq!(top, (1416 - 140, 48 + 8));
    }

    #[test]
    fn icon_near_the_edge_of_the_screen() {
        let icon = rect(1880, 1032, 1912, 1080);
        let (x, _) = place(Some(icon), rect(0, 0, 1920, 1032), SIZE, GAP);
        assert_eq!(x, 1920 - 8 - 280);
    }

    #[test]
    fn second_screen_with_negative_coordinates_and_scaling() {
        let dpi = 192;
        let size = (scale(SIZE.0, dpi), scale(SIZE.1, dpi));
        let icon = rect(-600, 1064, -536, 1160);
        let work_area = rect(-3840, -1000, 0, 1064);
        let place = place(Some(icon), work_area, size, scale(GAP, dpi));
        assert_eq!(place, (-568 - 280, 1064 - 16 - 240));
    }

    #[test]
    fn no_icon() {
        let place = place(None, rect(0, 0, 1920, 1032), SIZE, GAP);
        assert_eq!(place, (1920 - 8 - 280, 1032 - 8 - 120));
    }

    #[test]
    fn window_larger_than_the_screen() {
        let place = place(None, rect(100, 50, 300, 100), SIZE, GAP);
        assert_eq!(place, (108, 58));
    }

    #[test]
    fn scaling() {
        assert_eq!(scale(280, 96), 280);
        assert_eq!(scale(280, 144), 420);
    }
}
