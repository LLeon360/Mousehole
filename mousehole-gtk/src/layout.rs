//! Pure (GTK-free) mapping logic backing the visual layout grid.
//!
//! The layout grid is only a new *view* over the existing per-client
//! [`Position`] state that the old position dropdown drove. Keeping the
//! index<->edge mapping and the client bucketing here — free of any widget
//! code — lets us unit-test the parts that are easy to get wrong (edge order,
//! reciprocal opposite, multiple clients sharing an edge) without a display.
//!
//! The `EDGES` order intentionally matches the historic dropdown item order
//! (Left, Right, Top, Bottom) so the emitted `pos_idx` stays wire-compatible
//! with `Window`'s existing `request-position-change` handling.
//!
//! Left factored so (numbered direct-jump hotkeys, labelled in this grid)
//! can layer a per-client number/bind on top of [`LayoutClient`] without
//! reworking the placement math.

use mousehole_ipc::{ClientHandle, Position};

/// Screen edges in the canonical dropdown order. Index into this array is the
/// `pos_idx` used by the `request-position-change` signal.
pub const EDGES: [Position; 4] = [
    Position::Left,
    Position::Right,
    Position::Top,
    Position::Bottom,
];

/// Map an edge index (`0..=3`) to a [`Position`]. Out-of-range indices fall
/// back to [`Position::Left`], mirroring the dropdown's default arm.
pub fn position_from_index(idx: u32) -> Position {
    EDGES.get(idx as usize).copied().unwrap_or(Position::Left)
}

/// Map a [`Position`] to its edge index (`0..=3`), the inverse of
/// [`position_from_index`].
pub fn index_of_position(pos: Position) -> u32 {
    EDGES
        .iter()
        .position(|p| *p == pos)
        .expect("EDGES covers every Position") as u32
}

/// A connected client as the grid needs to render it: which peer, a
/// human-readable label, and the edge it currently sits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutClient {
    pub handle: ClientHandle,
    pub label: String,
    pub pos: Position,
}

/// Group clients by the edge they occupy, preserving input order within each
/// edge. Input order is the client-list order, so multiple clients sharing an
/// edge keep the same ordering the list (and the daemon's `position_map`) uses.
///
/// Returns one bucket per entry in [`EDGES`], in that same order.
pub fn bucket_by_edge(clients: &[LayoutClient]) -> [Vec<LayoutClient>; 4] {
    let mut buckets: [Vec<LayoutClient>; 4] = Default::default();
    for client in clients {
        buckets[index_of_position(client.pos) as usize].push(client.clone());
    }
    buckets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(handle: ClientHandle, label: &str, pos: Position) -> LayoutClient {
        LayoutClient {
            handle,
            label: label.to_owned(),
            pos,
        }
    }

    #[test]
    fn index_position_round_trips() {
        for (idx, pos) in EDGES.iter().enumerate() {
            assert_eq!(index_of_position(*pos), idx as u32);
            assert_eq!(position_from_index(idx as u32), *pos);
        }
    }

    #[test]
    fn dropdown_indices_are_stable() {
        // Guards the wire-compatible mapping the old ComboRow relied on.
        assert_eq!(position_from_index(0), Position::Left);
        assert_eq!(position_from_index(1), Position::Right);
        assert_eq!(position_from_index(2), Position::Top);
        assert_eq!(position_from_index(3), Position::Bottom);
    }

    #[test]
    fn out_of_range_index_defaults_to_left() {
        assert_eq!(position_from_index(4), Position::Left);
        assert_eq!(position_from_index(u32::MAX), Position::Left);
    }

    #[test]
    fn opposite_edges_pair_up() {
        // The reciprocal-positioning invariant the grid must respect.
        assert_eq!(Position::Left.opposite(), Position::Right);
        assert_eq!(Position::Top.opposite(), Position::Bottom);
    }

    #[test]
    fn bucketing_places_each_client_on_its_edge() {
        let clients = [
            client(1, "left-peer", Position::Left),
            client(2, "right-peer", Position::Right),
            client(3, "top-peer", Position::Top),
            client(4, "bottom-peer", Position::Bottom),
        ];
        let [left, right, top, bottom] = bucket_by_edge(&clients);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].handle, 1);
        assert_eq!(right[0].handle, 2);
        assert_eq!(top[0].handle, 3);
        assert_eq!(bottom[0].handle, 4);
    }

    #[test]
    fn multiple_clients_share_an_edge_in_list_order() {
        let clients = [
            client(10, "first", Position::Right),
            client(20, "second", Position::Right),
            client(30, "third", Position::Right),
        ];
        let [_, right, _, _] = bucket_by_edge(&clients);
        let handles: Vec<ClientHandle> = right.iter().map(|c| c.handle).collect();
        assert_eq!(handles, vec![10, 20, 30]);
    }

    #[test]
    fn empty_input_yields_empty_buckets() {
        let buckets = bucket_by_edge(&[]);
        assert!(buckets.iter().all(Vec::is_empty));
    }
}
