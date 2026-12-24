//! What the arrangement grid shows: which computer is in which slot, which free slots it offers
//! and where a key press moves a computer. Kept apart from the widget in `layout_grid` so that
//! it can be tested without a display.
//!
//! All slots here are as the user sees them: relative to this computer, or places on the shared
//! desk map.

use std::collections::BTreeSet;

use mousehole_ipc::{
    ClientHandle, Position, Slot,
    arrangement::{MAX_SLOT, route},
};

/// The screen edges, in the order in which they are listed to the user.
pub const EDGES: [Position; 4] = [
    Position::Left,
    Position::Right,
    Position::Top,
    Position::Bottom,
];

/// Stands for this computer where the grid takes a client handle.
pub const THIS_COMPUTER: ClientHandle = ClientHandle::MAX;

/// How far from the middle the grid offers free slots unless the user asks for more: a grid of
/// three by three.
const COMPACT_RADIUS: i8 = 1;

/// A computer as the grid shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutClient {
    pub handle: ClientHandle,
    pub label: String,
    pub slot: Slot,
    /// Whether the pointer is meant to get there, which only computers that are on are.
    pub active: bool,
    /// Whether the computer is reachable now. The grid draws other ones dimmed.
    pub connected: bool,
    /// the shortcut that leads to it, as shown to the user
    pub shortcut: Option<String>,
}

/// The whole arrangement.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Arrangement {
    pub clients: Vec<LayoutClient>,
    /// where this computer is
    pub this: Slot,
    /// Whether it is a map that all computers share, on which this computer can be moved too.
    pub shared: bool,
}

impl Arrangement {
    fn occupied(&self, without: Option<ClientHandle>) -> BTreeSet<Slot> {
        let this = (without != Some(THIS_COMPUTER)).then_some(self.this);
        self.clients
            .iter()
            .filter(|c| Some(c.handle) != without)
            .map(|c| c.slot)
            .chain(this)
            .collect()
    }

    /// The slots to show: all that have a computer, and the free ones next to them. Without
    /// `larger`, free ones are only offered close to the middle.
    pub fn cells(&self, larger: bool) -> BTreeSet<Slot> {
        self.cells_without(None, larger)
    }

    fn cells_without(&self, moving: Option<ClientHandle>, larger: bool) -> BTreeSet<Slot> {
        let radius = if larger { MAX_SLOT } else { COMPACT_RADIUS } as u8;
        let occupied = self.occupied(moving);
        let free = occupied
            .iter()
            .flat_map(|&slot| EDGES.iter().filter_map(move |&edge| slot.step(edge)))
            .filter(|s| s.x.unsigned_abs() <= radius && s.y.unsigned_abs() <= radius);
        free.chain(occupied.iter().copied()).collect()
    }

    fn slot_of(&self, handle: ClientHandle) -> Option<Slot> {
        if handle == THIS_COMPUTER {
            return Some(self.this);
        }
        self.clients
            .iter()
            .find(|c| c.handle == handle)
            .map(|c| c.slot)
    }

    /// Where an arrow key moves a computer: one slot in that direction, if the grid would offer
    /// that slot without the computer that moves. Otherwise next to this computer on that side,
    /// so that the key for an edge of this computer always leads there. `None` if the key has
    /// nowhere to move it.
    pub fn arrow_target(
        &self,
        handle: ClientHandle,
        direction: Position,
        larger: bool,
    ) -> Option<Slot> {
        let from = self.slot_of(handle)?;
        let mut next = from.step(direction);
        // without a shared map, this computer stays where it is and is passed over
        if !self.shared && next == Some(self.this) {
            next = self.this.step(direction);
        }
        let cells = self.cells_without(Some(handle), larger);
        next.filter(|&s| cells.contains(&s) && self.accepts(handle, s))
            .or_else(|| {
                (handle != THIS_COMPUTER)
                    .then(|| self.this.step(direction))
                    .flatten()
            })
            .filter(|&s| s != from && (self.shared || s != self.this))
            .filter(|&s| self.accepts(handle, s))
    }

    /// Whether a computer may be moved to a slot: the pointer has to be able to get to it there,
    /// and to every computer that it can get to now. A computer that is already in the slot
    /// changes places with the one that moves.
    pub fn accepts(&self, handle: ClientHandle, slot: Slot) -> bool {
        let Some(from) = self.slot_of(handle) else {
            return false;
        };
        let mut after = self.clone();
        for client in &mut after.clients {
            if client.handle == handle {
                client.slot = slot;
            } else if client.slot == slot {
                client.slot = from;
            }
        }
        if handle == THIS_COMPUTER {
            after.this = slot;
        } else if slot == self.this {
            // without a shared map, this computer cannot change places
            if !self.shared {
                return false;
            }
            after.this = from;
        }
        let moved_is_reachable = handle == THIS_COMPUTER || after.reachable(handle);
        moved_is_reachable
            && self
                .clients
                .iter()
                .all(|c| !self.reachable(c.handle) || after.reachable(c.handle))
    }

    /// Whether the pointer can get to a computer by crossing screen edges. Computers that are
    /// off are not expected to be reachable, and are reported as if they were.
    pub fn reachable(&self, handle: ClientHandle) -> bool {
        let active: Vec<_> = self
            .clients
            .iter()
            .filter(|c| c.active)
            .map(|c| (c.handle, c.slot - self.this))
            .collect();
        !active.iter().any(|&(h, _)| h == handle) || route(&active, handle).is_some()
    }

    /// A slot in words, for tooltips and screen readers.
    pub fn describe(&self, slot: Slot) -> String {
        let offset = slot - self.this;
        match offset.edge() {
            Some(Position::Left) => return "Left of this computer".into(),
            Some(Position::Right) => return "Right of this computer".into(),
            Some(Position::Top) => return "Above this computer".into(),
            Some(Position::Bottom) => return "Below this computer".into(),
            None if offset == Slot::MIDDLE => return "This computer".into(),
            None => {}
        }
        let across = match offset.x {
            0 => None,
            x if x < 0 => Some(format!("{} left", x.unsigned_abs())),
            x => Some(format!("{x} right")),
        };
        let along = match offset.y {
            0 => None,
            y if y < 0 => Some(format!("{} up", y.unsigned_abs())),
            y => Some(format!("{y} down")),
        };
        let parts: Vec<_> = across.into_iter().chain(along).collect();
        format!("{} from this computer", parts.join(" and "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(x: i8, y: i8) -> Slot {
        Slot::new(x, y)
    }

    fn arrangement(slots: &[Slot]) -> Arrangement {
        let clients = slots
            .iter()
            .enumerate()
            .map(|(handle, &slot)| LayoutClient {
                handle: handle as ClientHandle,
                label: String::new(),
                slot,
                active: true,
                connected: true,
                shortcut: None,
            })
            .collect();
        Arrangement {
            clients,
            ..Default::default()
        }
    }

    #[test]
    fn free_slots_appear_around_filled_ones() {
        let empty = arrangement(&[]);
        let cross = [
            Slot::LEFT,
            Slot::TOP,
            Slot::MIDDLE,
            Slot::BOTTOM,
            Slot::RIGHT,
        ];
        assert_eq!(empty.cells(false), BTreeSet::from(cross));
        assert_eq!(empty.cells(true), BTreeSet::from(cross));

        // the corners next to a filled edge, and nothing beyond three by three
        let left = arrangement(&[Slot::LEFT]);
        let cells = left.cells(false);
        assert!(cells.contains(&at(-1, 1)) && cells.contains(&at(-1, -1)));
        assert!(!cells.contains(&at(-2, 0)) && !cells.contains(&at(1, 1)));
        assert!(left.cells(true).contains(&at(-2, 0)));
    }

    #[test]
    fn a_computer_outside_the_small_grid_stays_visible() {
        let far = arrangement(&[at(1, 0), at(3, 0)]);
        assert!(far.cells(false).contains(&at(3, 0)));
        assert!(!far.cells(false).contains(&at(2, 0)));
    }

    #[test]
    fn arrow_keys_move_between_offered_slots() {
        use Position::{Left, Right, Top};
        let one = arrangement(&[Slot::LEFT]);
        // as with four edges: every key leads to that edge, over this computer if need be
        assert_eq!(one.arrow_target(0, Right, false), Some(Slot::RIGHT));
        assert_eq!(one.arrow_target(0, Top, false), Some(Slot::TOP));
        assert_eq!(one.arrow_target(0, Left, false), None);
        assert_eq!(one.arrow_target(0, Left, true), None);

        // a corner next to another computer
        let two = arrangement(&[Slot::LEFT, Slot::TOP]);
        assert_eq!(two.arrow_target(0, Top, false), Some(at(-1, -1)));
        let pair = arrangement(&[Slot::RIGHT, Slot::TOP]);
        assert_eq!(pair.arrow_target(1, Right, false), Some(at(1, -1)));
    }

    #[test]
    fn this_computer_moves_only_on_a_shared_map() {
        let mut map = arrangement(&[Slot::RIGHT]);
        map.shared = true;
        assert_eq!(
            map.arrow_target(THIS_COMPUTER, Position::Right, false),
            Some(Slot::RIGHT)
        );
        map.this = Slot::LEFT;
        assert_eq!(
            map.arrow_target(0, Position::Left, false),
            Some(Slot::MIDDLE)
        );
    }

    #[test]
    fn computers_that_no_edge_leads_to_are_known() {
        let mut arrangement = arrangement(&[Slot::RIGHT, at(1, -1), at(-1, 1)]);
        assert!(arrangement.reachable(1));
        assert!(!arrangement.reachable(2));
        // turned off, it is not expected to be reachable
        arrangement.clients[2].active = false;
        assert!(arrangement.reachable(2));
    }

    #[test]
    fn a_computer_cannot_be_moved_where_the_pointer_cannot_get() {
        let one = arrangement(&[Slot::RIGHT]);
        // a corner with nothing beside it, also one that it is next to itself
        assert!(!one.accepts(0, at(1, -1)));
        assert!(!one.accepts(0, at(-1, 1)));
        assert!(one.accepts(0, Slot::TOP));
        assert_eq!(one.arrow_target(0, Position::Top, false), Some(Slot::TOP));

        // nor may the one that leads to another be taken away
        let chain = arrangement(&[Slot::RIGHT, at(1, -1)]);
        assert!(!chain.accepts(0, Slot::BOTTOM));
        // but the two may change places, and the second may move
        assert!(chain.accepts(0, at(1, -1)));
        assert!(chain.accepts(1, Slot::LEFT));

        // one that is stranded already can be brought back
        let stranded = arrangement(&[at(1, -1)]);
        assert!(stranded.accepts(0, Slot::RIGHT));
    }

    #[test]
    fn slots_are_described_from_this_computer() {
        let mut a = arrangement(&[]);
        assert_eq!(a.describe(Slot::TOP), "Above this computer");
        assert_eq!(a.describe(at(-2, -1)), "2 left and 1 up from this computer");
        a.this = Slot::RIGHT;
        assert_eq!(a.describe(Slot::MIDDLE), "Left of this computer");
    }
}
