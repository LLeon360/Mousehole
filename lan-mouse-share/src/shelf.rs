//! The clipboard *shelf*: a small, bounded, explicitly-curated list of items
//! the user has pushed for transfer across machines.
//!
//! Unlike the live clipboard sync (which mirrors the *current* clipboard), the
//! shelf is an explicit-push buffer — the user chooses what lands on it. This
//! keeps it out of the auto-capture / secret-leak surface of a full clipboard
//! *history* manager: nothing reaches the shelf unless the user asks. Items
//! sync across peers on push; the buffer is capped and oldest-unpinned entries
//! are evicted first.

use std::collections::VecDeque;

use crate::clipboard::Image;
use crate::protocol::ShelfContent;

/// Default maximum number of entries kept on the shelf. Pinned entries are
/// never evicted by this bound (but still count toward it).
pub const DEFAULT_SHELF_CAPACITY: usize = 16;

/// How many characters of a text item to keep for the human-readable preview.
const PREVIEW_LEN: usize = 80;

/// One entry on the shelf.
#[derive(Clone, Debug)]
pub struct ShelfEntry {
    /// stable, monotonic id assigned by *this* daemon (used by the frontend/CLI
    /// to address an entry for apply/remove/pin). Ids are local: a synced item
    /// gets a fresh id on each machine.
    pub id: u64,
    /// the item's content (text or image)
    pub content: ShelfContent,
    /// pinned entries are protected from capacity-based eviction
    pub pinned: bool,
}

impl ShelfEntry {
    /// A short, human-readable, one-line preview for listings (never the full
    /// image bytes). Text is trimmed of newlines and truncated.
    pub fn preview(&self) -> String {
        match &self.content {
            ShelfContent::Text(t) => {
                let one_line: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
                if one_line.chars().count() > PREVIEW_LEN {
                    let truncated: String = one_line.chars().take(PREVIEW_LEN).collect();
                    format!("{truncated}…")
                } else {
                    one_line
                }
            }
            ShelfContent::Image { width, height, .. } => {
                format!("[image {width}×{height}]")
            }
        }
    }

    /// `"text"` or `"image"` — a stable kind tag for frontends.
    pub fn kind(&self) -> &'static str {
        match &self.content {
            ShelfContent::Text(_) => "text",
            ShelfContent::Image { .. } => "image",
        }
    }
}

/// A bounded, explicit-push clipboard shelf.
#[derive(Debug)]
pub struct Shelf {
    /// newest entries at the front
    entries: VecDeque<ShelfEntry>,
    capacity: usize,
    next_id: u64,
}

impl Default for Shelf {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_SHELF_CAPACITY)
    }
}

impl Shelf {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity: capacity.max(1),
            next_id: 0,
        }
    }

    /// Entries, newest first.
    pub fn entries(&self) -> impl Iterator<Item = &ShelfEntry> {
        self.entries.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Push `content` onto the front of the shelf, returning the new entry's id.
    ///
    /// If an entry with identical content already exists it is *moved* to the
    /// front (and its id reused) rather than duplicated — re-pushing the same
    /// thing just bumps its recency. Capacity is enforced by evicting the
    /// oldest non-pinned entry.
    ///
    /// Takes `content` by reference and only clones it when a new entry is
    /// actually inserted, so re-pushing a large image (the dedup path) doesn't
    /// allocate+copy a buffer that would be immediately discarded.
    pub fn push(&mut self, content: &ShelfContent) -> u64 {
        if let Some(pos) = self.entries.iter().position(|e| &e.content == content) {
            let existing = self.entries.remove(pos).expect("position valid");
            let id = existing.id;
            self.entries.push_front(existing);
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.entries.push_front(ShelfEntry {
            id,
            content: content.clone(),
            pinned: false,
        });
        self.enforce_capacity();
        id
    }

    /// Look up an entry's content by id (for applying it to the clipboard).
    pub fn get(&self, id: u64) -> Option<&ShelfContent> {
        self.entries.iter().find(|e| e.id == id).map(|e| &e.content)
    }

    /// Remove the entry with `id`. Returns true if one was removed.
    pub fn remove(&mut self, id: u64) -> bool {
        if let Some(pos) = self.entries.iter().position(|e| e.id == id) {
            self.entries.remove(pos);
            true
        } else {
            false
        }
    }

    /// Set the pinned flag of the entry with `id`. Returns true if the flag
    /// actually changed (so callers can skip a redundant frontend update when
    /// the entry is missing or already in the requested state).
    pub fn set_pinned(&mut self, id: u64, pinned: bool) -> bool {
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if e.pinned != pinned => {
                e.pinned = pinned;
                true
            }
            _ => false,
        }
    }

    /// Remove all non-pinned entries. Returns true if anything was removed.
    pub fn clear(&mut self) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.pinned);
        self.entries.len() != before
    }

    /// Evict oldest non-pinned entries until within capacity. Position 0 (the
    /// entry just pushed to the front) is never evicted, so an explicit push
    /// always lands even when every *older* entry is pinned — in that case the
    /// shelf may temporarily exceed capacity, the same as when all entries are
    /// pinned. Without this guard a push made while every slot is pinned would
    /// self-evict and silently vanish locally while still being sent to peers.
    fn enforce_capacity(&mut self) {
        while self.entries.len() > self.capacity {
            let Some(pos) = self
                .entries
                .iter()
                .enumerate()
                .rev()
                .find(|(i, e)| *i > 0 && !e.pinned)
                .map(|(i, _)| i)
            else {
                break;
            };
            self.entries.remove(pos);
        }
    }
}

/// Convert a clipboard image into shelf content.
pub fn image_content(image: Image) -> ShelfContent {
    ShelfContent::Image {
        width: image.width,
        height: image.height,
        rgba: image.rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> ShelfContent {
        ShelfContent::Text(s.into())
    }

    #[test]
    fn push_orders_newest_first_and_assigns_ids() {
        let mut s = Shelf::default();
        let a = s.push(&text("a"));
        let b = s.push(&text("b"));
        assert_ne!(a, b);
        let ids: Vec<u64> = s.entries().map(|e| e.id).collect();
        assert_eq!(ids, vec![b, a], "newest first");
    }

    #[test]
    fn duplicate_push_moves_to_front_keeping_id() {
        let mut s = Shelf::default();
        let a = s.push(&text("a"));
        let _b = s.push(&text("b"));
        let a_again = s.push(&text("a"));
        assert_eq!(a, a_again, "re-pushing identical content reuses the id");
        assert_eq!(s.entries().count(), 2, "no duplicate entry created");
        assert_eq!(s.entries().next().unwrap().id, a, "moved to front");
    }

    #[test]
    fn capacity_evicts_oldest_unpinned() {
        let mut s = Shelf::with_capacity(2);
        let a = s.push(&text("a"));
        let _b = s.push(&text("b"));
        let _c = s.push(&text("c"));
        assert_eq!(s.entries().count(), 2);
        assert!(s.get(a).is_none(), "oldest 'a' evicted");
    }

    #[test]
    fn pinned_entries_survive_eviction() {
        let mut s = Shelf::with_capacity(2);
        let a = s.push(&text("a"));
        assert!(s.set_pinned(a, true));
        let _b = s.push(&text("b"));
        let _c = s.push(&text("c"));
        assert!(s.get(a).is_some(), "pinned 'a' is protected");
        assert_eq!(s.entries().count(), 2);
    }

    #[test]
    fn push_lands_even_when_all_existing_entries_pinned() {
        let mut s = Shelf::with_capacity(2);
        let a = s.push(&text("a"));
        let b = s.push(&text("b"));
        assert!(s.set_pinned(a, true));
        assert!(s.set_pinned(b, true));
        // shelf is full and every entry is pinned; an explicit push must still
        // land (and is not allowed to self-evict), temporarily exceeding cap.
        let c = s.push(&text("c"));
        assert!(s.get(c).is_some(), "explicit push must not vanish");
        assert_eq!(s.entries().next().unwrap().id, c, "newest is at the front");
        assert_eq!(
            s.entries().count(),
            3,
            "pinned entries survive, cap exceeded"
        );
    }

    #[test]
    fn clear_keeps_pinned() {
        let mut s = Shelf::default();
        let a = s.push(&text("a"));
        let b = s.push(&text("b"));
        s.set_pinned(b, true);
        s.clear();
        assert!(s.get(a).is_none());
        assert!(s.get(b).is_some());
    }

    #[test]
    fn remove_by_id() {
        let mut s = Shelf::default();
        let a = s.push(&text("a"));
        assert!(s.remove(a));
        assert!(!s.remove(a), "second remove is a no-op");
        assert!(s.is_empty());
    }

    #[test]
    fn preview_is_single_line_and_truncated() {
        let entry = ShelfEntry {
            id: 0,
            content: text(&"x ".repeat(100)),
            pinned: false,
        };
        let p = entry.preview();
        assert!(
            p.chars().count() <= PREVIEW_LEN + 1,
            "truncated with ellipsis"
        );
        assert!(!p.contains('\n'));
    }

    #[test]
    fn valid_dims_rejects_mismatched_image() {
        let good = ShelfContent::Image {
            width: 2,
            height: 2,
            rgba: vec![0; 2 * 2 * 4],
        };
        let bad = ShelfContent::Image {
            width: 2,
            height: 2,
            rgba: vec![0; 3],
        };
        assert!(good.valid_dims());
        assert!(!bad.valid_dims());
        assert!(text("anything").valid_dims());
    }
}
