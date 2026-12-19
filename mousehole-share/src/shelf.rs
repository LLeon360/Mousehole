//! The clipboard shelf: a short list of items the user pushed to share between computers.
//!
//! Unlike a clipboard history, it only holds what the user put there.

use std::collections::VecDeque;

use crate::protocol::{Image, ShelfContent};

/// Number of entries kept. Pinned entries count towards it but are never evicted.
const DEFAULT_SHELF_CAPACITY: usize = 16;

/// Length of a text preview in characters.
const PREVIEW_LEN: usize = 80;

#[derive(Clone, Debug)]
pub struct ShelfEntry {
    /// Identifies the entry on this computer. The same item has another id on other computers.
    pub id: u64,
    pub content: ShelfContent,
    pub pinned: bool,
}

impl ShelfEntry {
    /// One line that describes the entry in a list.
    pub fn preview(&self) -> String {
        match &self.content {
            ShelfContent::Text(text) => {
                let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
                match line.char_indices().nth(PREVIEW_LEN) {
                    Some((end, _)) => format!("{}…", &line[..end]),
                    None => line,
                }
            }
            ShelfContent::Image(Image { width, height, .. }) => {
                format!("[image {width}×{height}]")
            }
        }
    }

    /// `"text"` or `"image"`; frontends receive this string.
    pub fn kind(&self) -> &'static str {
        match &self.content {
            ShelfContent::Text(_) => "text",
            ShelfContent::Image(_) => "image",
        }
    }
}

#[derive(Debug)]
pub struct Shelf {
    /// newest first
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
    fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity,
            next_id: 0,
        }
    }

    /// Entries, newest first.
    pub fn entries(&self) -> impl Iterator<Item = &ShelfEntry> {
        self.entries.iter()
    }

    /// Add `content` as the newest entry and return its id. If the shelf already has the same
    /// content, that entry moves to the front and keeps its id.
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

    pub fn get(&self, id: u64) -> Option<&ShelfContent> {
        self.entries.iter().find(|e| e.id == id).map(|e| &e.content)
    }

    /// Returns whether an entry was removed.
    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.id != id);
        self.entries.len() != before
    }

    /// Returns whether the entry exists and its state changed.
    pub fn set_pinned(&mut self, id: u64, pinned: bool) -> bool {
        match self.entries.iter_mut().find(|e| e.id == id) {
            Some(e) if e.pinned != pinned => {
                e.pinned = pinned;
                true
            }
            _ => false,
        }
    }

    /// Remove all entries that are not pinned. Returns whether there were any.
    pub fn clear(&mut self) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.pinned);
        self.entries.len() != before
    }

    /// Evict the oldest entries that are not pinned. The newest one always stays, so a push is
    /// never lost. If all others are pinned, the shelf exceeds its capacity.
    fn enforce_capacity(&mut self) {
        while self.entries.len() > self.capacity {
            match self.entries.iter().rposition(|e| !e.pinned) {
                Some(oldest) if oldest > 0 => self.entries.remove(oldest),
                _ => break,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> ShelfContent {
        ShelfContent::Text(s.into())
    }

    fn ids(shelf: &Shelf) -> Vec<u64> {
        shelf.entries().map(|e| e.id).collect()
    }

    #[test]
    fn newest_entry_is_first() {
        let mut s = Shelf::default();
        let a = s.push(&text("a"));
        let b = s.push(&text("b"));
        assert_ne!(a, b);
        assert_eq!(ids(&s), [b, a]);
    }

    #[test]
    fn duplicate_push_moves_entry_to_front() {
        let mut s = Shelf::default();
        let a = s.push(&text("a"));
        let b = s.push(&text("b"));
        assert_eq!(s.push(&text("a")), a);
        assert_eq!(ids(&s), [a, b]);
    }

    #[test]
    fn oldest_unpinned_entry_is_evicted() {
        let mut s = Shelf::with_capacity(2);
        let a = s.push(&text("a"));
        assert!(s.set_pinned(a, true));
        s.push(&text("b"));
        let c = s.push(&text("c"));
        assert_eq!(ids(&s), [c, a]);
    }

    #[test]
    fn push_succeeds_when_all_entries_are_pinned() {
        let mut s = Shelf::with_capacity(2);
        let a = s.push(&text("a"));
        let b = s.push(&text("b"));
        s.set_pinned(a, true);
        s.set_pinned(b, true);
        let c = s.push(&text("c"));
        assert_eq!(ids(&s), [c, b, a]);
    }

    #[test]
    fn clear_keeps_pinned_entries() {
        let mut s = Shelf::default();
        s.push(&text("a"));
        let b = s.push(&text("b"));
        s.set_pinned(b, true);
        assert!(s.clear());
        assert_eq!(ids(&s), [b]);
        assert!(!s.clear());
    }

    #[test]
    fn remove_by_id() {
        let mut s = Shelf::default();
        let a = s.push(&text("a"));
        assert!(s.remove(a));
        assert!(!s.remove(a));
        assert!(s.get(a).is_none());
    }

    #[test]
    fn preview_is_one_truncated_line() {
        let entry = |content| ShelfEntry {
            id: 0,
            content,
            pinned: false,
        };
        assert_eq!(entry(text("a\n b\tc")).preview(), "a b c");
        let long = entry(text(&"é\n".repeat(100))).preview();
        assert_eq!(long.chars().count(), PREVIEW_LEN + 1);
        assert!(long.ends_with('…'));
    }
}
