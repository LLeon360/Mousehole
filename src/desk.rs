//! The shared desk map: one grid for all computers, in which each has the same place seen from
//! everywhere. The daemon's own arrangement stays relative to this computer, and with a shared map
//! it is derived from the places here. `Service` (in `service/desk.rs`) sends and applies them.

use std::collections::HashSet;

use mousehole_ipc::Slot;

use crate::{
    config::TomlPlace,
    synced::{Replica, Synced, newer_or_larger, time_of_choice},
};

/// More computers than any desk has. Peers cannot make the configuration grow beyond this.
const MAX_PLACES: usize = 64;

pub(crate) struct Desk {
    /// certificate fingerprint of this computer
    me: String,
    /// whether all computers use the map
    pub(crate) mode: Synced<bool>,
    /// the places of the computers, by certificate fingerprint
    places: Replica<String, Slot>,
}

impl Desk {
    pub(crate) fn new(me: String, mode: (bool, u64), places: Vec<TomlPlace>) -> Self {
        let mut desk = Self {
            me,
            mode: Synced::new(mode.0, mode.1),
            places: Replica::default(),
        };
        for p in places {
            desk.receive(p.computer, Slot::new(p.slot[0], p.slot[1]), p.changed_at);
        }
        desk
    }

    pub(crate) fn to_config(&self) -> Vec<TomlPlace> {
        self.places
            .iter()
            .map(|(computer, place)| TomlPlace {
                computer: computer.clone(),
                slot: [place.value.x, place.value.y],
                changed_at: place.changed_at,
            })
            .collect()
    }

    pub(crate) fn shared(&self) -> bool {
        self.mode.value
    }

    pub(crate) fn places(&self) -> impl Iterator<Item = (&String, &Synced<Slot>)> {
        self.places.iter()
    }

    pub(crate) fn place(&self, computer: &str) -> Option<Synced<Slot>> {
        self.places.get(&computer.to_owned()).copied()
    }

    /// Where this computer is, which is the offset between its own arrangement and what the user
    /// sees. Without a shared map it is in the middle of its own arrangement.
    pub(crate) fn own_place(&self) -> Slot {
        match self.place(&self.me) {
            Some(place) if self.shared() => place.value,
            _ => Slot::MIDDLE,
        }
    }

    /// Returns whether the peer's choice about sharing the map replaced ours.
    pub(crate) fn receive_mode(&mut self, shared: bool, changed_at: u64) -> bool {
        let theirs = Synced::new(shared, changed_at);
        let news = newer_or_larger(&self.mode, &theirs);
        if news {
            self.mode = theirs;
        }
        news
    }

    /// Returns whether the place was news, and should be passed on.
    pub(crate) fn receive(&mut self, computer: String, slot: Slot, changed_at: u64) -> bool {
        if !slot.is_valid()
            || (self.places.len() >= MAX_PLACES && self.places.get(&computer).is_none())
        {
            return false;
        }
        self.places.merge(computer, Synced::new(slot, changed_at))
    }

    /// The user of this computer put a computer somewhere.
    pub(crate) fn choose(&mut self, computer: &str, slot: Slot) {
        self.places.choose(computer.to_owned(), slot);
    }

    /// The user turned the shared map on or off here. When it is turned on, what this computer
    /// shows becomes the map. This computer keeps its place if it had one, and is in the middle
    /// otherwise. `clients` are the fingerprints and slots of its clients.
    pub(crate) fn set_shared(&mut self, shared: bool, clients: &[(String, Slot)]) {
        self.mode = Synced::new(shared, time_of_choice(self.mode.changed_at));
        if !shared {
            return;
        }
        let me = self.place(&self.me).map_or(Slot::MIDDLE, |p| p.value);
        self.choose(&self.me.clone(), me);
        for (computer, slot) in clients {
            self.choose(computer, me + *slot);
        }
    }

    /// Put computers that nobody has placed on the map where this computer has them, and this
    /// computer where one of its clients implies. These are guesses, which any choice replaces.
    /// Returns the computers that were added.
    pub(crate) fn guess(&mut self, clients: &[(String, Slot)]) -> Vec<String> {
        if !self.shared() {
            return vec![];
        }
        let mut added = vec![];
        if self.place(&self.me).is_none() {
            let implied = clients
                .iter()
                .find_map(|(c, slot)| Some(self.place(c)?.value - *slot));
            if implied.is_some_and(|me| self.receive(self.me.clone(), me, 0)) {
                added.push(self.me.clone());
            }
        }
        let Some(me) = self.place(&self.me) else {
            return added;
        };
        for (computer, slot) in clients {
            if self.place(computer).is_none() && self.receive(computer.clone(), me.value + *slot, 0)
            {
                added.push(computer.clone());
            }
        }
        added
    }

    /// Where the map puts a computer relative to this one, and when that was last chosen.
    pub(crate) fn relative(&self, computer: &str) -> Option<Synced<Slot>> {
        if !self.shared() {
            return None;
        }
        let (me, other) = (self.place(&self.me)?, self.place(computer)?);
        let slot = other.value - me.value;
        (slot != Slot::MIDDLE && slot.is_valid())
            .then(|| Synced::new(slot, me.changed_at.max(other.changed_at)))
    }
}

/// Which of the wanted moves can be made. A slot takes one active computer: two computers can end
/// up wanting the same one if they were moved on computers that were apart. The newer choice gets
/// it then, and a computer is never turned off to make room.
///
/// `current` has each client with its slot and whether it is active.
pub(crate) fn possible_moves<T: Copy + Eq + std::hash::Hash>(
    current: &[(T, Slot, bool)],
    wanted: &[(T, Synced<Slot>)],
) -> Vec<(T, Slot)> {
    let is_active = |id: T| current.iter().any(|&(c, _, active)| c == id && active);
    let mut wanted = wanted.to_vec();
    wanted.sort_by_key(|(_, place)| std::cmp::Reverse(place.changed_at));
    let mut taken = HashSet::new();
    let mut moves: Vec<(T, Slot)> = wanted
        .into_iter()
        .filter(|&(id, place)| !is_active(id) || taken.insert(place.value))
        .map(|(id, place)| (id, place.value))
        .filter(|&(id, slot)| current.iter().any(|&(c, at, _)| c == id && at != slot))
        .collect();
    // Dropping one move can leave a computer in the way of another, so until nothing changes.
    loop {
        let moving: HashSet<T> = moves.iter().map(|&(id, _)| id).collect();
        let before = moves.len();
        moves.retain(|&(id, slot)| {
            !is_active(id)
                || !current
                    .iter()
                    .any(|&(c, at, active)| active && at == slot && !moving.contains(&c))
        });
        if moves.len() == before {
            return moves;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(x: i8, y: i8) -> Slot {
        Slot::new(x, y)
    }

    fn desk(me: &str) -> Desk {
        Desk::new(me.to_owned(), (false, 0), vec![])
    }

    fn clients(list: &[(&str, Slot)]) -> Vec<(String, Slot)> {
        list.iter().map(|&(c, s)| (c.to_owned(), s)).collect()
    }

    /// Hand everything that one computer knows to another.
    fn sync(from: &Desk, to: &mut Desk) {
        to.receive_mode(from.mode.value, from.mode.changed_at);
        for (computer, place) in from.places() {
            to.receive(computer.clone(), place.value, place.changed_at);
        }
    }

    #[test]
    fn the_computer_that_turns_the_map_on_is_in_its_middle() {
        let mut a = desk("a");
        a.set_shared(true, &clients(&[("b", at(1, 0)), ("c", at(2, 0))]));
        assert_eq!(a.own_place(), Slot::MIDDLE);

        // b learns where c is, which it has not been told by c
        let mut b = desk("b");
        b.guess(&clients(&[("a", at(-1, 0))]));
        sync(&a, &mut b);
        assert_eq!(b.own_place(), at(1, 0));
        assert_eq!(b.relative("a").map(|p| p.value), Some(at(-1, 0)));
        assert_eq!(b.relative("c").map(|p| p.value), Some(at(1, 0)));
    }

    #[test]
    fn a_guess_gives_way_to_a_choice_in_either_order() {
        let mut a = desk("a");
        a.set_shared(true, &[]);
        let mut b = desk("b");
        sync(&a, &mut b);
        assert_eq!(b.guess(&clients(&[("a", at(1, 0))])), ["b"]);
        assert_eq!(b.own_place(), at(-1, 0));

        a.choose("b", at(0, 1));
        sync(&a, &mut b);
        assert_eq!(b.own_place(), at(0, 1));
        sync(&b, &mut a);
        assert_eq!(a.place("b"), b.place("b"));
    }

    #[test]
    fn a_map_that_is_off_changes_nothing() {
        let mut a = desk("a");
        a.set_shared(true, &clients(&[("b", at(1, 0))]));
        a.set_shared(false, &[]);
        assert_eq!(a.own_place(), Slot::MIDDLE);
        assert_eq!(a.relative("b"), None);
        assert!(a.guess(&clients(&[("c", at(1, 0))])).is_empty());
    }

    #[test]
    fn moves_never_put_two_active_computers_into_one_slot() {
        let current = [
            (1, at(1, 0), true),
            (2, at(2, 0), true),
            (3, at(0, 1), false),
        ];
        let wanted = |list: &[(u8, Slot, u64)]| -> Vec<(u8, Synced<Slot>)> {
            list.iter()
                .map(|&(id, slot, time)| (id, Synced::new(slot, time)))
                .collect()
        };
        let sorted = |mut moves: Vec<(u8, Slot)>| {
            moves.sort();
            moves
        };
        let swap = wanted(&[(1, at(2, 0), 5), (2, at(1, 0), 5)]);
        assert_eq!(
            sorted(possible_moves(&current, &swap)),
            [(1, at(2, 0)), (2, at(1, 0))]
        );
        // the other one stays, so the slot is not free
        let onto = wanted(&[(1, at(2, 0), 5)]);
        assert!(possible_moves(&current, &onto).is_empty());
        // both want the same slot: the newer choice gets it
        let same = wanted(&[(1, at(3, 0), 5), (2, at(3, 0), 9)]);
        assert_eq!(possible_moves(&current, &same), [(2, at(3, 0))]);
        // a computer that is off does not take a slot
        let off = wanted(&[(3, at(1, 0), 5)]);
        assert_eq!(possible_moves(&current, &off), [(3, at(1, 0))]);
    }
}
