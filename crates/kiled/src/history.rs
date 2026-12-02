//! Where the window has been: the places Back and Forward return to, the files opened lately
//! (Quick Open lists them first) and the files of closed tabs (Reopen Closed Editor). One
//! struct, so a rename or a trashed folder reaches every list at once.
//!
//! A place holds an anchor its editor maps through every edit. Releasing an anchor needs
//! the editor, which this doesn't have: what drops places hands them back to the caller,
//! which releases their anchors.

use std::path::{Path, PathBuf};

use gpui::EntityId;
use kiled_core::document::AnchorId;

/// Files opened lately that Quick Open lists first.
const RECENT_LIMIT: usize = 30;
/// Places Back keeps; the oldest goes first.
pub const BACK_LIMIT: usize = 100;

/// A place Back and Forward return to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub path: PathBuf,
    /// Where it was when filed, or when its tab closed.
    pub offset: usize,
    /// While its tab is open: the editor, and an anchor in its text that edits made since
    /// (above it, say) carry along. Released when the location is dropped.
    pub anchor: Option<(EntityId, AnchorId)>,
}

#[derive(Debug, Default)]
pub struct History {
    back: Vec<Location>,
    forward: Vec<Location>,
    /// The latest first.
    recent: Vec<PathBuf>,
    /// The latest last.
    closed: Vec<PathBuf>,
}

impl History {
    // ── Back and Forward ─────────────────────────────────────────────────────────────

    /// Files `location` for Back. Returns the oldest places let go past [`BACK_LIMIT`],
    /// whose anchors the caller releases.
    #[must_use]
    pub fn push_back(&mut self, location: Location) -> Vec<Location> {
        self.back.push(location);
        let over = self.back.len().saturating_sub(BACK_LIMIT);
        self.back.drain(..over).collect()
    }

    /// Files `location` for Forward (Back was just taken).
    pub fn push_forward(&mut self, location: Location) {
        self.forward.push(location);
    }

    /// The place Back (`back`) or Forward goes to, taken off its list.
    pub fn pop(&mut self, back: bool) -> Option<Location> {
        if back {
            self.back.pop()
        } else {
            self.forward.pop()
        }
    }

    /// A new jump drops what Forward had; the caller releases their anchors.
    #[must_use]
    pub fn clear_forward(&mut self) -> Vec<Location> {
        std::mem::take(&mut self.forward)
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    #[cfg(test)]
    pub fn back_len(&self) -> usize {
        self.back.len()
    }

    /// `editor` closed, its anchors with it: its places keep where they had got to
    /// (`resolve` says where an anchor is now), and are reached by path from then on.
    pub fn detach(&mut self, editor: EntityId, resolve: impl Fn(AnchorId) -> Option<usize>) {
        for location in self.back.iter_mut().chain(&mut self.forward) {
            if let Some((id, anchor)) = location.anchor
                && id == editor
            {
                location.offset = resolve(anchor).unwrap_or(location.offset);
                location.anchor = None;
            }
        }
    }

    /// Places in `editor` follow it to `path`, where Save As put it: once its tab closes,
    /// they are reached by path.
    pub fn follow_save_as(&mut self, editor: EntityId, path: &Path) {
        for location in self.back.iter_mut().chain(&mut self.forward) {
            if location.anchor.is_some_and(|(id, _)| id == editor) {
                path.clone_into(&mut location.path);
            }
        }
    }

    // ── recent and closed files ──────────────────────────────────────────────────────

    /// `path` came to the front: the most recent, at most [`RECENT_LIMIT`] kept.
    pub fn visit(&mut self, path: &Path) {
        self.recent.retain(|recent| recent != path);
        self.recent.insert(0, path.to_owned());
        self.recent.truncate(RECENT_LIMIT);
    }

    /// `path` opened but not yet in front (the last session's files): the least recent.
    pub fn opened(&mut self, path: &Path) {
        if !self.recent.iter().any(|recent| recent == path) {
            self.recent.push(path.to_owned());
        }
    }

    /// Files opened lately, the latest first.
    pub fn recent(&self) -> &[PathBuf] {
        &self.recent
    }

    /// A tab on `path` closed, for Reopen Closed Editor.
    pub fn closed(&mut self, path: &Path) {
        self.closed.push(path.to_owned());
    }

    /// The latest closed file, taken off the list.
    pub fn pop_closed(&mut self) -> Option<PathBuf> {
        self.closed.pop()
    }

    pub fn has_closed(&self) -> bool {
        !self.closed.is_empty()
    }

    // ── all of it ────────────────────────────────────────────────────────────────────

    /// `from` was renamed to `to`: every list follows it, and what was inside it.
    pub fn remap(&mut self, from: &Path, to: &Path) {
        for path in self.recent.iter_mut().chain(&mut self.closed) {
            if let Some(moved) = remapped(path, from, to) {
                *path = moved;
            }
        }
        for location in self.back.iter_mut().chain(&mut self.forward) {
            if let Some(moved) = remapped(&location.path, from, to) {
                location.path = moved;
            }
        }
    }

    /// `path` and what is under it are gone (trashed): no list keeps them. Their editors
    /// were closed first, and the anchors went with them.
    pub fn forget(&mut self, path: &Path) {
        self.recent.retain(|recent| !recent.starts_with(path));
        self.closed.retain(|closed| !closed.starts_with(path));
        self.back
            .retain(|location| !location.path.starts_with(path));
        self.forward
            .retain(|location| !location.path.starts_with(path));
    }

    /// Another folder: its editors are gone, and their anchors with them. Reopen Closed
    /// Editor keeps its files.
    pub fn clear_navigation(&mut self) {
        self.back.clear();
        self.forward.clear();
        self.recent.clear();
    }
}

/// Where `path` went when `from` was renamed to `to`: itself renamed, or carried along
/// in a renamed folder. `None` when the rename doesn't touch it.
pub fn remapped(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    if path == from {
        return Some(to.to_owned());
    }
    path.strip_prefix(from).ok().map(|rest| to.join(rest))
}

#[cfg(test)]
mod tests {
    use kiled_core::{document::Document, text::Indent};

    use super::*;

    fn at(path: &str, offset: usize) -> Location {
        Location {
            path: PathBuf::from(path),
            offset,
            anchor: None,
        }
    }

    fn anchored(path: &str, editor: u64, anchor: AnchorId) -> Location {
        Location {
            anchor: Some((EntityId::from(editor), anchor)),
            ..at(path, 0)
        }
    }

    #[test]
    fn back_should_keep_its_limit_and_hand_back_the_oldest() {
        let mut history = History::default();
        let mut dropped = Vec::new();
        for offset in 0..BACK_LIMIT + 2 {
            dropped.extend(history.push_back(at("/a", offset)));
        }
        let offsets: Vec<usize> = dropped.iter().map(|location| location.offset).collect();
        assert_eq!((history.back_len(), offsets), (BACK_LIMIT, vec![0, 1]));
        assert_eq!(
            history.pop(true).map(|location| location.offset),
            Some(BACK_LIMIT + 1)
        );
    }

    #[test]
    fn back_and_forward_should_pop_the_latest_and_clear_forward_hand_it_back() {
        let mut history = History::default();
        let _ = history.push_back(at("/a", 1));
        history.push_forward(at("/b", 2));
        history.push_forward(at("/c", 3));
        assert!(history.can_go_back() && history.can_go_forward());
        assert_eq!(history.pop(false), Some(at("/c", 3)));
        assert_eq!(history.clear_forward(), vec![at("/b", 2)]);
        assert!(!history.can_go_forward());
        assert_eq!(history.pop(true), Some(at("/a", 1)));
        assert_eq!(history.pop(true), None);
    }

    #[test]
    fn a_closed_editor_should_leave_its_places_where_its_anchors_had_got_to() {
        let mut doc = Document::new("abcdef", None, Indent::default());
        let anchor = doc.anchor(2);
        let mut history = History::default();
        let _ = history.push_back(anchored("/a", 1, anchor));
        history.push_forward(anchored("/b", 2, anchor));
        history.detach(EntityId::from(1), |_| Some(5));
        assert_eq!(history.pop(true), Some(at("/a", 5)));
        // Another editor's place keeps its anchor.
        assert_eq!(history.pop(false), Some(anchored("/b", 2, anchor)));
    }

    #[test]
    fn save_as_should_move_only_the_saved_editors_places() {
        let mut doc = Document::new("abc", None, Indent::default());
        let anchor = doc.anchor(1);
        let mut history = History::default();
        let _ = history.push_back(anchored("/a", 1, anchor));
        let _ = history.push_back(at("/a", 0));
        history.follow_save_as(EntityId::from(1), Path::new("/b"));
        assert_eq!(history.pop(true), Some(at("/a", 0)));
        assert_eq!(
            history.pop(true).map(|location| location.path),
            Some(PathBuf::from("/b"))
        );
    }

    #[test]
    fn a_rename_should_reach_every_list_and_a_trash_empty_them() {
        let mut history = History::default();
        history.visit(Path::new("/p/src/a.rs"));
        history.closed(Path::new("/p/src/b.rs"));
        let _ = history.push_back(at("/p/src/c.rs", 0));
        history.push_forward(at("/p/other.rs", 0));
        history.remap(Path::new("/p/src"), Path::new("/p/lib"));
        assert_eq!(history.recent(), [PathBuf::from("/p/lib/a.rs")]);
        assert_eq!(history.closed, vec![PathBuf::from("/p/lib/b.rs")]);
        assert_eq!(history.back, vec![at("/p/lib/c.rs", 0)]);
        assert_eq!(history.forward, vec![at("/p/other.rs", 0)]);
        history.forget(Path::new("/p/lib"));
        assert!(history.recent().is_empty() && !history.has_closed());
        assert!(!history.can_go_back() && history.can_go_forward());
    }

    #[test]
    fn recent_should_put_the_visited_first_and_the_opened_last() {
        let mut history = History::default();
        history.visit(Path::new("/a"));
        history.opened(Path::new("/b"));
        history.opened(Path::new("/a"));
        history.visit(Path::new("/b"));
        assert_eq!(history.recent(), [PathBuf::from("/b"), PathBuf::from("/a")]);
        for index in 0..RECENT_LIMIT + 5 {
            history.visit(Path::new(&format!("/{index}")));
        }
        assert_eq!(history.recent().len(), RECENT_LIMIT);
    }

    #[test]
    fn remapped_should_follow_a_file_or_its_folder() {
        let (from, to) = (Path::new("/p/a"), Path::new("/p/b"));
        assert_eq!(remapped(from, from, to), Some(to.to_owned()));
        assert_eq!(
            remapped(Path::new("/p/a/x.rs"), from, to),
            Some(PathBuf::from("/p/b/x.rs"))
        );
        assert_eq!(remapped(Path::new("/p/ab"), from, to), None);
    }
}
