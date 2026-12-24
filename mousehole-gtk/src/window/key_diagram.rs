//! A picture of a modifier key mapping: the keys beside the space bar of the keyboard that types,
//! those of the computer that receives, and a line from each key to what it acts as there.

use std::f64::consts::PI;

use gtk::{cairo, prelude::*};
use mousehole_ipc::keyboard::ModifierLayout;

/// The keys in the order they have on the keyboard.
fn keys(mac: bool) -> [&'static str; 3] {
    if mac {
        ["control", "option", "command"]
    } else {
        ["Ctrl", "Windows", "Alt"]
    }
}

/// Where each of the [`keys`] of the typing keyboard goes, as a position among those of the other.
fn targets(layout: ModifierLayout, mac: bool) -> [usize; 3] {
    match (layout, mac) {
        (ModifierLayout::LikeThisKeyboard, false) => [2, 0, 1],
        (ModifierLayout::LikeThisKeyboard, true) => [1, 2, 0],
        (ModifierLayout::SamePosition, _) => [0, 1, 2],
        (ModifierLayout::AsLabelled, _) => [0, 2, 1],
    }
}

/// One colour for each key of the typing keyboard, readable on light and dark.
const COLORS: [(f64, f64, f64); 3] = [(0.21, 0.52, 0.89), (0.18, 0.65, 0.35), (0.90, 0.45, 0.0)];

const HEIGHT: i32 = 116;
const KEY_HEIGHT: f64 = 28.0;
const TOP: f64 = 8.0;
const BOTTOM: f64 = HEIGHT as f64 - KEY_HEIGHT - 8.0;
const CAPTION_WIDTH: f64 = 82.0;
const GAP: f64 = 6.0;

/// A diagram for a keyboard of a Mac (`mac`) or a PC, which shows what `layout` returns.
pub(super) fn key_diagram(
    mac: bool,
    layout: impl Fn() -> ModifierLayout + 'static,
) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::builder()
        .content_height(HEIGHT)
        .hexpand(true)
        .margin_start(12)
        .margin_end(12)
        .build();
    area.set_draw_func(move |_, cr, width, _| {
        // cairo only fails here if the surface is gone, and then there is nothing to show
        let _ = draw(cr, width.into(), mac, layout());
    });
    area
}

fn draw(
    cr: &cairo::Context,
    width: f64,
    mac: bool,
    layout: ModifierLayout,
) -> Result<(), cairo::Error> {
    let ink = if adw::StyleManager::default().is_dark() {
        0.92
    } else {
        0.18
    };
    // three keys and a space bar that shows which side of the keyboard this is
    let key = ((width - CAPTION_WIDTH - 3.0 * GAP) / 4.6).min(78.0);
    let left = |i: usize| CAPTION_WIDTH + i as f64 * (key + GAP);
    let targets = targets(layout, mac);

    cr.select_font_face(
        "sans-serif",
        cairo::FontSlant::Normal,
        cairo::FontWeight::Normal,
    );
    cr.set_font_size(12.0);
    let pc_or_mac = |mac| if mac { "Mac" } else { "PC" };
    for (caption, y) in [
        (format!("{} keys", pc_or_mac(mac)), TOP),
        (format!("On the {}", pc_or_mac(!mac)), BOTTOM),
    ] {
        cr.set_source_rgb(ink, ink, ink);
        cr.move_to(0.0, y + KEY_HEIGHT / 2.0 + 4.0);
        cr.show_text(&caption)?;
    }

    for (row_mac, y) in [(mac, TOP), (!mac, BOTTOM)] {
        for (i, name) in keys(row_mac).into_iter().enumerate() {
            // on the receiving row a key has the colour of the key that becomes it
            let source = if y == TOP {
                i
            } else {
                targets.iter().position(|&t| t == i).unwrap_or(i)
            };
            let (r, g, b) = COLORS[source];
            outline(cr, left(i), y, key);
            cr.set_source_rgba(r, g, b, 0.18);
            cr.fill_preserve()?;
            cr.set_source_rgb(r, g, b);
            cr.set_line_width(1.5);
            cr.stroke()?;
            cr.set_source_rgb(ink, ink, ink);
            // smaller in a narrow window, so that a name stays inside its key
            cr.set_font_size((key / 5.0).min(12.0));
            let text = cr.text_extents(name)?;
            cr.move_to(
                left(i) + (key - text.width()) / 2.0,
                y + KEY_HEIGHT / 2.0 + 4.0,
            );
            cr.show_text(name)?;
        }
        outline(cr, left(3), y, key * 1.6);
        cr.set_source_rgba(ink, ink, ink, 0.3);
        cr.set_line_width(1.0);
        cr.stroke()?;
    }

    for (i, &target) in targets.iter().enumerate() {
        let (r, g, b) = COLORS[i];
        let (from, to) = (left(i) + key / 2.0, left(target) + key / 2.0);
        let (start, end) = (TOP + KEY_HEIGHT, BOTTOM);
        let middle = (start + end) / 2.0;
        cr.set_source_rgb(r, g, b);
        cr.set_line_width(2.0);
        cr.move_to(from, start);
        cr.curve_to(from, middle, to, middle, to, end - 6.0);
        cr.stroke()?;
        cr.move_to(to, end);
        cr.line_to(to - 4.5, end - 8.0);
        cr.line_to(to + 4.5, end - 8.0);
        cr.close_path();
        cr.fill()?;
    }
    Ok(())
}

/// The shape of a key, with round corners.
fn outline(cr: &cairo::Context, x: f64, y: f64, width: f64) {
    let radius = 5.0;
    cr.new_sub_path();
    for (cx, cy, from) in [
        (x + width - radius, y + radius, -0.5),
        (x + width - radius, y + KEY_HEIGHT - radius, 0.0),
        (x + radius, y + KEY_HEIGHT - radius, 0.5),
        (x + radius, y + radius, 1.0),
    ] {
        cr.arc(cx, cy, radius, from * PI, (from + 0.5) * PI);
    }
    cr.close_path();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_say_what_the_choices_say() {
        for mac in [false, true] {
            for layout in ModifierLayout::ALL {
                for line in super::super::keyboard::layout_name(layout, mac).lines() {
                    let (from, to) = line.split_once(" → ").unwrap();
                    let position = |keys: [&str; 3], name: &str| {
                        keys.iter()
                            .position(|k| k.eq_ignore_ascii_case(name))
                            .unwrap()
                    };
                    assert_eq!(
                        targets(layout, mac)[position(keys(mac), from)],
                        position(keys(!mac), to),
                        "{line}"
                    );
                }
            }
        }
    }
}
