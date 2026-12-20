//! Makes the pointer faster or slower on the computer it has crossed to.

/// Multiplies pointer movement by a factor. The result consists of whole numbers, because some
/// receivers drop the fraction of every single movement: a Mac with an older version does, and
/// slow movement would get lost there. What is left over is added to the next movement.
#[derive(Debug, Default)]
pub(crate) struct MotionScale {
    rest: (f64, f64),
}

impl MotionScale {
    /// Forget the fraction of the last movement. It belongs to the computer that the pointer was on.
    pub(crate) fn reset(&mut self) {
        self.rest = (0.0, 0.0);
    }

    /// The movement to send for a movement of this mouse. It can be zero in both directions. With
    /// a factor of 1, nothing is changed, not even fractions.
    pub(crate) fn apply(&mut self, factor: f64, dx: f64, dy: f64) -> (f64, f64) {
        if factor == 1.0 {
            self.reset();
            return (dx, dy);
        }
        (
            scale(factor, dx, &mut self.rest.0),
            scale(factor, dy, &mut self.rest.1),
        )
    }
}

fn scale(factor: f64, delta: f64, rest: &mut f64) -> f64 {
    let exact = delta * factor + *rest;
    // Rounding to the nearest number instead would turn a rest of one half into a step back and
    // forth while the mouse only moves along the other axis.
    let whole = exact.trunc();
    *rest = exact - whole;
    whole
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total(factor: f64, moves: impl IntoIterator<Item = (f64, f64)>) -> (f64, f64) {
        let mut scale = MotionScale::default();
        moves.into_iter().fold((0.0, 0.0), |(x, y), (dx, dy)| {
            let (dx, dy) = scale.apply(factor, dx, dy);
            assert_eq!((dx.fract(), dy.fract()), (0.0, 0.0));
            (x + dx, y + dy)
        })
    }

    #[test]
    fn equal_speeds_leave_movement_untouched() {
        let mut scale = MotionScale::default();
        assert_eq!(scale.apply(1.0, 0.3, -2.7), (0.3, -2.7));
        assert_eq!(scale.apply(1.0, 0.3, -2.7), (0.3, -2.7));
    }

    #[test]
    fn slow_movement_is_not_lost() {
        assert_eq!(total(0.25, [(1.0, -1.0); 100]), (25.0, -25.0));
        assert_eq!(total(1.5, [(1.0, -1.0); 100]), (150.0, -150.0));
        assert_eq!(total(0.5, [(0.25, 0.0); 80]), (10.0, 0.0));
    }

    #[test]
    fn an_axis_that_does_not_move_stays_still() {
        let mut scale = MotionScale::default();
        scale.apply(0.5, 1.0, 0.0);
        for _ in 0..4 {
            assert_eq!(scale.apply(0.5, 0.0, 2.0), (0.0, 1.0));
        }
    }

    #[test]
    fn the_way_back_undoes_the_way_there() {
        let (a, b) = (100.0, 156.0);
        let moves = (0..300).map(|i| (f64::from(i % 7), -1.0));
        let sent = moves
            .clone()
            .fold((0.0, 0.0), |s, m| (s.0 + m.0, s.1 + m.1));
        let there = total(b / a, moves);
        let back = total(a / b, [there]);
        assert!((back.0 - sent.0).abs() <= 2.0, "{back:?} {sent:?}");
        assert!((back.1 - sent.1).abs() <= 2.0, "{back:?} {sent:?}");
    }

    #[test]
    fn the_fraction_does_not_follow_the_pointer_to_another_computer() {
        let mut scale = MotionScale::default();
        assert_eq!(scale.apply(0.5, 1.0, 1.0), (0.0, 0.0));
        scale.reset();
        assert_eq!(scale.apply(0.5, 1.0, 1.0), (0.0, 0.0));
        assert_eq!(scale.apply(0.5, 1.0, 1.0), (1.0, 1.0));
    }
}
