//! Recognizes that the user holds something over the icon with the mouse button pressed, as
//! when dragging a file to it. Windows does not tell the owner of an icon about that, so
//! `windows.rs` looks at the mouse several times a second and asks [`DragWatcher`] what it means.

use std::time::Duration;

/// How long the pointer has to stay on the icon, so that a drag that only passes it opens nothing.
const HOLD: Duration = Duration::from_millis(300);

/// How long the area stays open after the pointer left it or the button was released. A drop is
/// reported by the program the file comes from, which can take longer than it takes to see here
/// that the button is up.
const CLOSE_DELAY: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    OnIcon,
    OnArea,
    Elsewhere,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Released,
    /// The button is down, but this press is not a drag to the icon, for example because it
    /// began on the icon.
    Ignored,
    Pressed {
        on_icon_since: Option<Duration>,
    },
    Open {
        away_since: Option<Duration>,
    },
    /// The button was released while the area was open.
    Closing {
        since: Duration,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct DragWatcher(State);

impl DragWatcher {
    pub const fn new() -> Self {
        // the button may be down already, and nobody knows where that press began
        Self(State::Ignored)
    }

    /// Ignore the mouse until the button is pressed the next time. The area counts as closed.
    pub fn reset(&mut self) {
        self.0 = State::Ignored;
    }

    /// `now` is the time since any fixed moment.
    pub fn poll(&mut self, now: Duration, pressed: bool, pointer: Pointer) -> Option<Action> {
        let mut action = None;
        self.0 = match self.0 {
            State::Released if !pressed => State::Released,
            State::Released if pointer == Pointer::OnIcon => State::Ignored,
            State::Released => State::Pressed {
                on_icon_since: None,
            },
            State::Ignored if pressed => State::Ignored,
            State::Ignored | State::Pressed { .. } if !pressed => State::Released,
            State::Ignored => State::Ignored,
            State::Pressed { .. } if pointer != Pointer::OnIcon => State::Pressed {
                on_icon_since: None,
            },
            State::Pressed { on_icon_since } => {
                let since = on_icon_since.unwrap_or(now);
                if now.saturating_sub(since) >= HOLD {
                    action = Some(Action::Open);
                    State::Open { away_since: None }
                } else {
                    State::Pressed {
                        on_icon_since: Some(since),
                    }
                }
            }
            State::Open { .. } if !pressed => State::Closing { since: now },
            State::Open { .. } if pointer != Pointer::Elsewhere => State::Open { away_since: None },
            State::Open { away_since } => {
                let since = away_since.unwrap_or(now);
                if now.saturating_sub(since) >= CLOSE_DELAY {
                    action = Some(Action::Close);
                    // the same drag can come back to the icon
                    State::Pressed {
                        on_icon_since: None,
                    }
                } else {
                    State::Open {
                        away_since: Some(since),
                    }
                }
            }
            State::Closing { since } if now.saturating_sub(since) >= CLOSE_DELAY => {
                action = Some(Action::Close);
                State::Ignored
            }
            State::Closing { since } => State::Closing { since },
        };
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Pointer::{Elsewhere, OnArea, OnIcon};

    /// Polls every 100 ms with the given mouse states, and returns when something happened.
    fn run(steps: &[(u64, bool, Pointer)]) -> Vec<(u64, Action)> {
        let mut watcher = DragWatcher::new();
        let mut time = 0;
        let mut actions = Vec::new();
        for &(until, pressed, pointer) in steps {
            while time < until {
                let now = Duration::from_millis(time);
                actions.extend(watcher.poll(now, pressed, pointer).map(|a| (time, a)));
                time += 100;
            }
        }
        actions
    }

    #[test]
    fn holding_a_drag_over_the_icon_opens_the_area() {
        let actions = run(&[
            (500, false, Elsewhere),
            (1000, true, Elsewhere),
            (2000, true, OnIcon),
        ]);
        assert_eq!(actions, [(1300, Action::Open)]);
    }

    #[test]
    fn passing_over_the_icon_does_nothing() {
        let actions = run(&[
            (500, false, Elsewhere),
            (1000, true, Elsewhere),
            (1300, true, OnIcon),
            (1400, true, Elsewhere),
            (1700, true, OnIcon),
            (3000, true, Elsewhere),
        ]);
        assert_eq!(actions, []);
    }

    #[test]
    fn a_press_that_begins_on_the_icon_is_not_a_drag() {
        let actions = run(&[
            (500, false, Elsewhere),
            (2000, true, OnIcon),
            (2500, true, Elsewhere),
            (4000, true, OnIcon),
            (5000, false, OnIcon),
        ]);
        assert_eq!(actions, []);
    }

    #[test]
    fn a_button_that_was_down_before_is_not_a_drag() {
        assert_eq!(run(&[(500, true, Elsewhere), (3000, true, OnIcon)]), []);
    }

    #[test]
    fn the_area_stays_open_on_the_way_from_the_icon() {
        let actions = run(&[
            (100, false, Elsewhere),
            (200, true, Elsewhere),
            (600, true, OnIcon),
            (1200, true, Elsewhere),
            (5000, true, OnArea),
        ]);
        assert_eq!(actions, [(500, Action::Open)]);
    }

    #[test]
    fn the_area_closes_after_the_drag_left_and_opens_again() {
        let actions = run(&[
            (100, false, Elsewhere),
            (200, true, Elsewhere),
            (1000, true, OnArea),
            (2000, true, OnIcon),
            (3000, true, Elsewhere),
            (4000, true, OnIcon),
        ]);
        assert_eq!(
            actions,
            [
                (1300, Action::Open),
                (2700, Action::Close),
                (3300, Action::Open)
            ]
        );
    }

    #[test]
    fn the_area_waits_for_a_drop_before_it_closes() {
        for pointer in [OnIcon, OnArea, Elsewhere] {
            let actions = run(&[
                (100, false, Elsewhere),
                (200, true, Elsewhere),
                (1000, true, OnIcon),
                (3000, false, pointer),
            ]);
            assert_eq!(actions, [(500, Action::Open), (1700, Action::Close)]);
        }
    }

    #[test]
    fn a_reset_ends_the_drag() {
        let mut watcher = DragWatcher::new();
        let at = Duration::from_millis;
        watcher.poll(at(0), false, Elsewhere);
        watcher.poll(at(100), true, Elsewhere);
        watcher.poll(at(200), true, OnIcon);
        assert_eq!(watcher.poll(at(500), true, OnIcon), Some(Action::Open));
        watcher.reset();
        for time in 6..50 {
            assert_eq!(watcher.poll(at(time * 100), true, OnIcon), None);
        }
    }
}
