//! Where computers are relative to each other, as slots of a grid, and how the pointer gets from
//! one to the next. The daemon and the window both use these rules.

use std::{
    collections::{HashSet, VecDeque},
    fmt::{self, Display, Formatter},
    ops::{Add, Sub},
    str::FromStr,
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{Position, PositionParseError};

/// The largest distance from the middle, in slots, that a computer can be placed at.
pub const MAX_SLOT: i8 = 8;

/// A place in the arrangement of the computers, as a column and a row. `x` grows to the right and
/// `y` downwards, as on a screen. (0, 0) is the middle: this computer, or with a shared desk map
/// the computer that sits in the middle of the desk.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(try_from = "String", into = "String")]
pub struct Slot {
    pub x: i8,
    pub y: i8,
}

impl Slot {
    pub const MIDDLE: Self = Self::new(0, 0);
    pub const LEFT: Self = Self::new(-1, 0);
    pub const RIGHT: Self = Self::new(1, 0);
    pub const TOP: Self = Self::new(0, -1);
    pub const BOTTOM: Self = Self::new(0, 1);

    pub const fn new(x: i8, y: i8) -> Self {
        Self { x, y }
    }

    /// `left`, `right`, `top` or `bottom` next to the middle, and `x,y` further out.
    pub fn name(self) -> String {
        match self.edge() {
            Some(edge) => edge.to_string(),
            None => self.to_string(),
        }
    }

    /// The slot next to the middle behind the given edge.
    pub const fn adjacent(edge: Position) -> Self {
        match edge {
            Position::Left => Self::LEFT,
            Position::Right => Self::RIGHT,
            Position::Top => Self::TOP,
            Position::Bottom => Self::BOTTOM,
        }
    }

    /// The edge behind which this slot is, if it is next to the middle.
    pub fn edge(self) -> Option<Position> {
        EDGES.into_iter().find(|&e| Self::adjacent(e) == self)
    }

    /// The edge in whose direction this slot lies, preferring left and right. Used where only an
    /// edge can be expressed, such as by builds without slots.
    pub fn nearest_edge(self) -> Position {
        if self.x.unsigned_abs() >= self.y.unsigned_abs() && self.x != 0 {
            if self.x < 0 {
                Position::Left
            } else {
                Position::Right
            }
        } else if self.y < 0 {
            Position::Top
        } else if self.y > 0 {
            Position::Bottom
        } else {
            Position::Left
        }
    }

    pub fn is_valid(self) -> bool {
        self.x.unsigned_abs() <= MAX_SLOT as u8 && self.y.unsigned_abs() <= MAX_SLOT as u8
    }

    /// The neighboring slot behind the given edge.
    pub fn step(self, edge: Position) -> Option<Self> {
        Some(self + Self::adjacent(edge)).filter(|s| s.is_valid())
    }
}

impl Add for Slot {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self::new(
            self.x.saturating_add(other.x),
            self.y.saturating_add(other.y),
        )
    }
}

impl Sub for Slot {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self::new(
            self.x.saturating_sub(other.x),
            self.y.saturating_sub(other.y),
        )
    }
}

#[derive(Debug, Error)]
#[error("not a place: \"{0}\" (expected a column and a row, such as \"1,-1\")")]
pub struct SlotParseError(String);

impl FromStr for Slot {
    type Err = SlotParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parsed = s
            .split_once(',')
            .and_then(|(x, y)| Some(Self::new(x.trim().parse().ok()?, y.trim().parse().ok()?)));
        parsed.ok_or_else(|| SlotParseError(s.to_string()))
    }
}

impl Display for Slot {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{},{}", self.x, self.y)
    }
}

impl TryFrom<String> for Slot {
    type Error = SlotParseError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Slot> for String {
    fn from(slot: Slot) -> Self {
        slot.to_string()
    }
}

/// Read a place as a user types it: an edge, or a column and a row within reach.
pub fn parse_place(s: &str) -> Result<Slot, PositionParseError> {
    if let Ok(edge) = s.parse() {
        return Ok(Slot::adjacent(edge));
    }
    s.parse()
        .ok()
        .filter(|slot: &Slot| slot.is_valid())
        .ok_or_else(|| PositionParseError::new(s))
}

const EDGES: [Position; 4] = [
    Position::Left,
    Position::Right,
    Position::Top,
    Position::Bottom,
];

/// What the pointer reaches when it leaves a screen over an edge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Neighbor<T> {
    /// the middle, which is this computer when slots are relative to it
    Home,
    Computer(T),
    Nothing,
}

/// The first computer in the direction of `edge`, seen from `from`. Empty slots are skipped, so
/// that a computer stays reachable when one between it and the others is turned off or removed.
pub fn neighbor<T: Copy>(computers: &[(T, Slot)], from: Slot, edge: Position) -> Neighbor<T> {
    let mut slot = from;
    while let Some(next) = slot.step(edge) {
        slot = next;
        if slot == Slot::MIDDLE {
            return Neighbor::Home;
        }
        if let Some(&(id, _)) = computers.iter().find(|(_, s)| *s == slot) {
            return Neighbor::Computer(id);
        }
    }
    Neighbor::Nothing
}

/// Whether the middle is in the direction of `edge`, seen from `from`, at any distance.
pub fn leads_home(from: Slot, edge: Position) -> bool {
    let mut slot = from;
    while let Some(next) = slot.step(edge) {
        slot = next;
        if slot == Slot::MIDDLE {
            return true;
        }
    }
    false
}

/// The shortest way of the pointer from the middle to a computer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Route {
    /// the edge of the middle screen that is crossed first
    pub first: Position,
    /// the direction of the last step
    pub last: Position,
}

/// `None` if the pointer cannot get to `target` by crossing screen edges.
pub fn route<T: Copy + PartialEq>(computers: &[(T, Slot)], target: T) -> Option<Route> {
    let mut queue: VecDeque<(Slot, Option<Route>)> = VecDeque::from([(Slot::MIDDLE, None)]);
    let mut seen = HashSet::from([Slot::MIDDLE]);
    while let Some((from, so_far)) = queue.pop_front() {
        for edge in EDGES {
            let Neighbor::Computer(id) = neighbor(computers, from, edge) else {
                continue;
            };
            let way = Route {
                first: so_far.map_or(edge, |r| r.first),
                last: edge,
            };
            if id == target {
                return Some(way);
            }
            let slot = computers.iter().find(|(c, _)| *c == id)?.1;
            if seen.insert(slot) {
                queue.push_back((slot, Some(way)));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use Position::{Bottom, Left, Right, Top};

    const fn at(x: i8, y: i8) -> Slot {
        Slot::new(x, y)
    }

    #[test]
    fn slots_are_read_back_as_written() {
        for slot in [Slot::LEFT, Slot::RIGHT, Slot::TOP, Slot::BOTTOM, at(2, -3)] {
            assert_eq!(slot.to_string().parse::<Slot>().unwrap(), slot);
        }
        assert_eq!(at(1, 0).to_string(), "1,0");
        assert_eq!(at(1, 0).name(), "right");
        assert_eq!(parse_place("top").unwrap(), Slot::TOP);
        assert_eq!(parse_place("2,-1").unwrap(), at(2, -1));
        assert!("left".parse::<Slot>().is_err());
        assert!(parse_place("9,0").is_err());
        assert!(parse_place("middle").is_err());
    }

    #[test]
    fn the_pointer_moves_along_a_chain_and_back() {
        let computers = [(1, at(1, 0)), (2, at(2, 0)), (3, at(2, -1))];
        assert_eq!(
            neighbor(&computers, Slot::MIDDLE, Right),
            Neighbor::Computer(1)
        );
        assert_eq!(neighbor(&computers, at(1, 0), Right), Neighbor::Computer(2));
        assert_eq!(neighbor(&computers, at(2, 0), Top), Neighbor::Computer(3));
        assert_eq!(neighbor(&computers, at(2, 0), Left), Neighbor::Computer(1));
        assert_eq!(neighbor(&computers, at(1, 0), Left), Neighbor::Home);
        assert_eq!(neighbor(&computers, at(1, 0), Top), Neighbor::Nothing);
    }

    #[test]
    fn a_gap_does_not_cut_off_the_computers_behind_it() {
        let computers = [(2, at(3, 0))];
        assert_eq!(
            neighbor(&computers, Slot::MIDDLE, Right),
            Neighbor::Computer(2)
        );
        assert_eq!(neighbor(&computers, at(3, 0), Left), Neighbor::Home);
    }

    #[test]
    fn home_beyond_a_computer_is_known() {
        assert!(leads_home(at(2, 0), Left));
        assert!(!leads_home(at(2, 0), Right));
        assert!(!leads_home(at(2, -1), Left));
    }

    #[test]
    fn a_corner_is_reached_through_a_neighbor() {
        let computers = [(1, at(1, 0)), (2, at(1, -1))];
        assert_eq!(
            route(&computers, 2),
            Some(Route {
                first: Right,
                last: Top
            })
        );
        assert_eq!(
            route(&computers, 1),
            Some(Route {
                first: Right,
                last: Right
            })
        );
        // nothing leads to it without the one in between
        assert_eq!(route(&[(2, at(1, -1))], 2), None);
        assert_eq!(
            route(&[(2, at(0, 2))], 2).map(|r| (r.first, r.last)),
            Some((Bottom, Bottom))
        );
    }
}
