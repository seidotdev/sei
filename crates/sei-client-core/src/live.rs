//! Joining a turn's live text on the client: a snapshot of each open block, then the deltas
//! after it, by revision and UTF-8 byte offset. Live text is never durable; the block's
//! committed event replaces it.
use std::collections::{HashMap, HashSet};

/// What applying a snapshot or delta did to one block.
#[derive(Debug, PartialEq, Eq)]
pub enum Applied {
    /// New text at the end of the block.
    Append(String),
    /// The block's whole text, replacing what was shown.
    Replace(String),
    /// Already shown, stale, or the block has its committed event.
    Ignored,
    /// Text is missing between what was shown and this frame: fetch a new snapshot.
    Gap,
}

#[derive(Default)]
pub struct LiveView {
    blocks: HashMap<String, (u64, String)>,
    finished: HashSet<String>,
}

impl LiveView {
    /// A block's text as the daemon held it when the client subscribed.
    pub fn snapshot(&mut self, block: &str, revision: u64, text: &str) -> Applied {
        if self.finished.contains(block) {
            return Applied::Ignored;
        }
        if let Some((shown, current)) = self.blocks.get(block)
            && (*shown > revision || (*shown == revision && current.len() >= text.len()))
        {
            return Applied::Ignored;
        }
        self.blocks
            .insert(block.to_owned(), (revision, text.to_owned()));
        Applied::Replace(text.to_owned())
    }

    /// Text that starts at byte `offset` of the block's revision `revision`.
    pub fn delta(&mut self, block: &str, revision: u64, offset: usize, text: &str) -> Applied {
        if self.finished.contains(block) {
            return Applied::Ignored;
        }
        let Some((shown, current)) = self.blocks.get_mut(block) else {
            if offset != 0 {
                return Applied::Gap;
            }
            self.blocks
                .insert(block.to_owned(), (revision, text.to_owned()));
            return Applied::Append(text.to_owned());
        };
        // A rewrite advances the revision; its text cannot be joined by length.
        if revision < *shown {
            return Applied::Ignored;
        }
        if revision > *shown || offset > current.len() {
            return Applied::Gap;
        }
        let covered = current.len() - offset;
        if covered >= text.len() {
            return Applied::Ignored;
        }
        if !text.is_char_boundary(covered) {
            return Applied::Gap;
        }
        current.push_str(&text[covered..]);
        Applied::Append(text[covered..].to_owned())
    }

    /// The block's committed event arrived: drop its live text and refuse late frames.
    pub fn finish(&mut self, block: &str) -> bool {
        self.finished.insert(block.to_owned());
        self.blocks.remove(block).is_some()
    }

    /// The view changed under the client: show nothing live until new snapshots arrive.
    pub fn reset(&mut self) {
        self.blocks.clear();
        self.finished.clear();
    }
}

/// The live block a committed event replaces, from its vendor ID (`<block>#message` or
/// `<block>#partial`).
pub fn block_of(raw_event_id: &str) -> Option<&str> {
    raw_event_id
        .strip_suffix("#message")
        .or_else(|| raw_event_id.strip_suffix("#partial"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_join_a_snapshot_by_utf8_offset_and_the_committed_event_wins() {
        let mut view = LiveView::default();
        // "héllo" is six bytes; the snapshot covers "hé" (three bytes).
        assert_eq!(view.snapshot("b", 0, "hé"), Applied::Replace("hé".into()));
        // An overlapping delta contributes only its unseen part.
        assert_eq!(view.delta("b", 0, 1, "éllo"), Applied::Append("llo".into()));
        // Fully covered, then a stale revision: nothing.
        assert_eq!(view.delta("b", 0, 0, "héllo"), Applied::Ignored);
        // A cut inside a character cannot be joined.
        assert_eq!(view.delta("b", 0, 5, "éz"), Applied::Gap);
        // Text past the end leaves a hole.
        assert_eq!(view.delta("b", 0, 9, "x"), Applied::Gap);
        // A rewrite needs a new snapshot, then supersedes the old revision.
        assert_eq!(view.delta("b", 1, 6, "!"), Applied::Gap);
        assert_eq!(view.snapshot("b", 1, "Hi"), Applied::Replace("Hi".into()));
        assert_eq!(view.delta("b", 0, 6, "late"), Applied::Ignored);
        // A block first seen mid-stream is a gap; from offset 0 it starts.
        assert_eq!(view.delta("c", 0, 4, "x"), Applied::Gap);
        assert_eq!(
            view.delta("c", 0, 0, "日本"),
            Applied::Append("日本".into())
        );
        // Once committed, late deltas and snapshots for the block are refused.
        assert!(view.finish("b"));
        assert_eq!(view.delta("b", 1, 2, "!"), Applied::Ignored);
        assert_eq!(view.snapshot("b", 2, "Hi!"), Applied::Ignored);
        assert_eq!(block_of("item_7#partial"), Some("item_7"));
        assert_eq!(block_of("item_7#tool"), None);
    }
}
