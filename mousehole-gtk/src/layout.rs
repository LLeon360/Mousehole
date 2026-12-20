//! Which computer is on which screen edge, for the arrangement grid. Kept apart from the
//! widget in `layout_grid` so that it can be tested without a display.

use mousehole_ipc::{ClientHandle, Position};

/// The screen edges. The `place-client` signal carries an index into this array, because
/// `Position` is not a GLib type.
pub const EDGES: [Position; 4] = [
    Position::Left,
    Position::Right,
    Position::Top,
    Position::Bottom,
];

pub fn position_from_index(idx: u32) -> Position {
    EDGES.get(idx as usize).copied().unwrap_or(Position::Left)
}

pub fn index_of_position(pos: Position) -> u32 {
    EDGES
        .iter()
        .position(|p| *p == pos)
        .expect("EDGES covers every Position") as u32
}

/// A computer as the grid shows it.
#[derive(Debug, Clone)]
pub struct LayoutClient {
    pub handle: ClientHandle,
    pub label: String,
    pub pos: Position,
    /// Whether the computer is reachable now. The grid draws other ones dimmed.
    pub connected: bool,
    /// the shortcut that leads to it, as shown to the user
    pub shortcut: Option<String>,
}

/// Group clients by their edge, in the order of [`EDGES`]. Clients on the same edge keep
/// their order.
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
            connected: true,
            shortcut: None,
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
    fn out_of_range_index_defaults_to_left() {
        assert_eq!(position_from_index(4), Position::Left);
        assert_eq!(position_from_index(u32::MAX), Position::Left);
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
