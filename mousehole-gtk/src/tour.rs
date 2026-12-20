//! The logic of the guided tour that does not need a window: which steps exist on which
//! system, how to move between them when some cannot be shown, when a step is done by itself,
//! where the card goes, and whether the tour has been shown before. The overlay that draws it
//! is in `window/tour.rs`.
//!
//! The tour exists because the window alone did not tell a new user whether the setup worked:
//! the other computer could show a green icon, which only meant that the clipboard connection
//! was up, while that computer still refused mouse and keyboard input.

use std::{fs, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepId {
    /// The list of nearby computers, with the Pair button.
    Pair,
    /// Choosing the same code on both computers.
    ConfirmCode,
    /// The list of connections and the status line of each computer.
    Connections,
    /// Dragging the other computer to the screen edge where it sits.
    Arrangement,
    /// The macOS permission to control the mouse and keyboard.
    Accessibility,
    /// Moving the mouse to the other computer and back.
    Finish,
}

/// The steps in order on this system. Accessibility only exists on macOS, because no other
/// system asks for a permission before it lets a program control the input.
pub(crate) fn steps_for(macos: bool) -> Vec<StepId> {
    let mut steps = vec![
        StepId::Pair,
        StepId::ConfirmCode,
        StepId::Connections,
        StepId::Arrangement,
    ];
    if macos {
        steps.push(StepId::Accessibility);
    }
    steps.push(StepId::Finish);
    steps
}

/// The index of the nearest step after (or before) `from` that can be shown now, for example
/// not the arrangement while there is no computer to arrange. `None` means there is none left,
/// which ends the tour when going forward.
pub(crate) fn next_available(
    steps: &[StepId],
    from: usize,
    forward: bool,
    available: impl Fn(StepId) -> bool,
) -> Option<usize> {
    if forward {
        (from + 1..steps.len()).find(|&i| available(steps[i]))
    } else {
        (0..from).rev().find(|&i| available(steps[i]))
    }
}

/// What the window knows that a step can wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Snapshot {
    pub pairing_dialog_open: bool,
    pub authorized: usize,
    /// Computers that accept input, which is what the status line calls Ready.
    pub ready: usize,
    pub accessibility_granted: bool,
}

/// Whether the user has done what `step` asks, judged by what changed since the step was
/// shown. Comparing with the state at that moment keeps a replay of the tour on a computer
/// that is already set up from jumping over every step at once.
pub(crate) fn done_by_itself(step: StepId, at_start: &Snapshot, now: &Snapshot) -> bool {
    match step {
        StepId::Pair => now.pairing_dialog_open && !at_start.pairing_dialog_open,
        StepId::ConfirmCode => now.authorized > at_start.authorized,
        StepId::Connections => now.ready > at_start.ready,
        StepId::Accessibility => now.accessibility_granted && !at_start.accessibility_granted,
        StepId::Arrangement | StepId::Finish => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Area {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

const CARD_GAP: f64 = 16.0;
const EDGE_MARGIN: f64 = 12.0;

/// The top left corner of the card. It goes below the highlighted area if there is room, else
/// above, else beside it. With no area, or no room anywhere, it goes to the bottom of the window,
/// where it covers the least.
pub(crate) fn place_card(target: Option<Area>, card: (f64, f64), bounds: (f64, f64)) -> (f64, f64) {
    let (cw, ch) = card;
    let (bw, bh) = bounds;
    let clamp_x = |x: f64| x.min(bw - cw - EDGE_MARGIN).max(EDGE_MARGIN);
    let clamp_y = |y: f64| y.min(bh - ch - EDGE_MARGIN).max(EDGE_MARGIN);
    let bottom_centre = (clamp_x((bw - cw) / 2.0), clamp_y(bh - ch - 24.0));
    let Some(t) = target else {
        return bottom_centre;
    };
    let fits_x = |x: f64| x >= EDGE_MARGIN && x + cw <= bw - EDGE_MARGIN;
    let fits_y = |y: f64| y >= EDGE_MARGIN && y + ch <= bh - EDGE_MARGIN;

    let below = t.y + t.h + CARD_GAP;
    if fits_y(below) {
        return (clamp_x(t.x), below);
    }
    let above = t.y - CARD_GAP - ch;
    if fits_y(above) {
        return (clamp_x(t.x), above);
    }
    let right = t.x + t.w + CARD_GAP;
    if fits_x(right) {
        return (right, clamp_y(t.y));
    }
    let left = t.x - CARD_GAP - cw;
    if fits_x(left) {
        return (left, clamp_y(t.y));
    }
    bottom_centre
}

/// The file next to the theme that records that the tour has been shown. A file of its own,
/// like the theme, because the daemon reads `config.toml` and has no use for this.
fn seen_file() -> Option<PathBuf> {
    mousehole_ipc::config_dir()
        .ok()
        .map(|dir| dir.join("gtk-tour-seen"))
}

fn parse_seen(contents: &str) -> bool {
    contents.trim() == "1"
}

pub(crate) fn already_seen() -> bool {
    seen_file()
        .and_then(|path| fs::read_to_string(path).ok())
        .is_some_and(|contents| parse_seen(&contents))
}

/// Remember that the tour has been shown, however it ended, so that it does not start by itself
/// again. It can still be started from the main menu.
pub(crate) fn mark_seen() {
    let Some(path) = seen_file() else {
        return;
    };
    if let Some(dir) = path.parent() {
        if let Err(e) = fs::create_dir_all(dir) {
            log::warn!("could not create config dir for the tour flag: {e}");
            return;
        }
    }
    if let Err(e) = fs::write(&path, "1") {
        log::warn!("could not save that the tour was shown: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accessibility_step_is_macos_only() {
        assert!(steps_for(true).contains(&StepId::Accessibility));
        assert!(!steps_for(false).contains(&StepId::Accessibility));
        assert_eq!(steps_for(false).first(), Some(&StepId::Pair));
        assert_eq!(steps_for(true).last(), Some(&StepId::Finish));
    }

    #[test]
    fn skips_steps_that_cannot_be_shown() {
        let steps = steps_for(false);
        let no_arrangement = |s| s != StepId::Arrangement;
        // from Connections (2), forward skips Arrangement (3) and lands on Finish (4)
        assert_eq!(next_available(&steps, 2, true, no_arrangement), Some(4));
        // and back from Finish skips it the same way
        assert_eq!(next_available(&steps, 4, false, no_arrangement), Some(2));
    }

    #[test]
    fn running_out_of_steps_returns_none() {
        let steps = steps_for(true);
        assert_eq!(
            next_available(&steps, steps.len() - 1, true, |_| true),
            None
        );
        assert_eq!(next_available(&steps, 0, false, |_| true), None);
        assert_eq!(next_available(&steps, 0, true, |_| false), None);
    }

    #[test]
    fn steps_finish_when_the_state_changes_not_when_it_is_already_so() {
        let idle = Snapshot::default();
        let dialog = Snapshot {
            pairing_dialog_open: true,
            ..idle
        };
        assert!(done_by_itself(StepId::Pair, &idle, &dialog));
        assert!(!done_by_itself(StepId::Pair, &dialog, &dialog));

        let paired = Snapshot {
            authorized: 1,
            ..dialog
        };
        assert!(done_by_itself(StepId::ConfirmCode, &dialog, &paired));
        assert!(!done_by_itself(StepId::ConfirmCode, &paired, &paired));

        let ready = Snapshot { ready: 1, ..paired };
        assert!(done_by_itself(StepId::Connections, &paired, &ready));
        assert!(!done_by_itself(StepId::Connections, &ready, &ready));

        let granted = Snapshot {
            accessibility_granted: true,
            ..idle
        };
        assert!(done_by_itself(StepId::Accessibility, &idle, &granted));
    }

    #[test]
    fn steps_without_an_event_never_finish_by_themselves() {
        let busy = Snapshot {
            pairing_dialog_open: true,
            authorized: 3,
            ready: 2,
            accessibility_granted: true,
        };
        let idle = Snapshot::default();
        assert!(!done_by_itself(StepId::Arrangement, &idle, &busy));
        assert!(!done_by_itself(StepId::Finish, &idle, &busy));
    }

    const WINDOW: (f64, f64) = (900.0, 700.0);
    const CARD: (f64, f64) = (320.0, 180.0);

    fn area(x: f64, y: f64, w: f64, h: f64) -> Area {
        Area { x, y, w, h }
    }

    #[test]
    fn card_goes_below_the_target_when_there_is_room() {
        let (x, y) = place_card(Some(area(100.0, 100.0, 400.0, 80.0)), CARD, WINDOW);
        assert_eq!((x, y), (100.0, 196.0));
    }

    #[test]
    fn card_goes_above_when_the_target_is_at_the_bottom() {
        let (_, y) = place_card(Some(area(100.0, 560.0, 400.0, 100.0)), CARD, WINDOW);
        assert_eq!(y, 560.0 - 16.0 - 180.0);
    }

    #[test]
    fn card_goes_beside_a_target_that_fills_the_height() {
        let (x, _) = place_card(Some(area(20.0, 20.0, 400.0, 660.0)), CARD, WINDOW);
        assert_eq!(x, 436.0);
    }

    #[test]
    fn card_stays_inside_the_window() {
        let (x, y) = place_card(Some(area(800.0, 100.0, 80.0, 40.0)), CARD, WINDOW);
        assert_eq!(x, 900.0 - 320.0 - 12.0);
        assert!(y + CARD.1 <= WINDOW.1);
        let (x, y) = place_card(None, CARD, (200.0, 150.0));
        assert_eq!((x, y), (12.0, 12.0));
    }

    #[test]
    fn card_without_target_is_at_the_bottom_centre() {
        assert_eq!(place_card(None, CARD, WINDOW), (290.0, 496.0));
    }

    #[test]
    fn seen_flag_parses() {
        assert!(parse_seen("1"));
        assert!(parse_seen("1\n"));
        assert!(!parse_seen(""));
        assert!(!parse_seen("0"));
    }
}
