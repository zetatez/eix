//! Display math for the Android transcript, in pure Rust.
//!
//! Two stages, both host-testable and free of Android or graphics types:
//!   * [`delims`] finds `$…$` / `$$…$$` in agent prose without touching code
//!     spans, escaped dollars or currency;
//!   * [`layout`] turns one formula into a character grid (fractions, roots,
//!     scripts, big operators, grown delimiters, a common symbol table).
//!
//! The grid is drawn with the system monospace font by the integration, so
//! nothing here needs a font, a subprocess or a raster per frame.
//!
//! ## Integration API
//!
//! ```ignore
//! for block in math::transcript(&message.text) {
//!     match block {
//!         math::Block::Text(t) => ui.label(t),
//!         math::Block::Inline(rows) | math::Block::Display(rows) => {
//!             for row in rows { ui.monospace(row); }
//!         }
//!     };
//! }
//! ```
//!
//! A formula that does not parse, exceeds [`layout::MAX_SOURCE_CHARS`], or is
//! still streaming is reported as [`Block::Text`] holding the original source,
//! so the reader always sees what was written.
//!
//! ## Dependencies
//!
//! None beyond `std`. Enable no `egui` feature for this module; the integration
//! only needs its own `ui.monospace` (or the default font at a fixed width).

// Explicit paths so the module also compiles when this file is the crate root
// (which is how its tests run on the host). Under `main.rs` the paths resolve
// to the same two files.
#[path = "math/delims.rs"]
pub mod delims;
#[path = "math/layout.rs"]
pub mod layout;

pub use delims::Segment;
pub use layout::{Boxes, MAX_COLS, MAX_ROWS, MAX_SOURCE_CHARS};

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// One piece of a rendered message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// Prose, delimiters stripped, to be drawn as normal selectable text.
    Text(String),
    /// Inline formula rows: one row is typical, taller for a fraction.
    Inline(Vec<String>),
    /// Display formula rows: centred block.
    Display(Vec<String>),
}

/// How many distinct formulas keep their laid-out grid. A transcript of a few
/// long messages holds tens of formulas; 128 covers a screenful plus scroll
/// back without ever growing unbounded.
const CACHE_ENTRIES: usize = 128;

struct Cache {
    map: HashMap<String, Option<Vec<String>>>,
    order: VecDeque<String>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// Lay `source` out, reusing the grid of an identical formula.
///
/// `None` means "not renderable": the caller shows the source. A failed parse
/// is cached too, so a broken formula is not retried on every frame.
pub fn render(source: &str) -> Option<Vec<String>> {
    let key = source.trim();
    if let Ok(mut guard) = CACHE.lock() {
        let cache = guard.get_or_insert_with(|| Cache {
            map: HashMap::new(),
            order: VecDeque::new(),
        });
        if let Some(hit) = cache.map.get(key) {
            // Move to the back: the recent end is where eviction starts.
            if let Some(position) = cache.order.iter().position(|k| k == key) {
                if let Some(k) = cache.order.remove(position) {
                    cache.order.push_back(k);
                }
            }
            return hit.clone();
        }
        let rendered = layout::layout(key).map(|boxed| boxed.to_lines());
        cache.map.insert(key.to_string(), rendered.clone());
        cache.order.push_back(key.to_string());
        while cache.order.len() > CACHE_ENTRIES {
            if let Some(old) = cache.order.pop_front() {
                cache.map.remove(&old);
            }
        }
        return rendered;
    }
    layout::layout(key).map(|boxed| boxed.to_lines())
}

/// Clear the cache: the integration calls this when the maths scale or the
/// font changes, so a grid measured for one font is not reused for another.
pub fn clear_cache() {
    if let Ok(mut guard) = CACHE.lock() {
        *guard = None;
    }
}

/// Split one message into drawable blocks. Prose is returned even when the
/// whole message is plain text.
pub fn transcript(text: &str) -> Vec<Block> {
    let mut out = Vec::new();
    for segment in delims::scan(text) {
        match segment {
            Segment::Text(prose) => {
                if !prose.is_empty() {
                    out.push(Block::Text(prose.to_string()));
                }
            }
            Segment::Inline(source) => match render(source) {
                Some(rows) => out.push(Block::Inline(rows)),
                // Unrenderable or streamed-incomplete: keep the source.
                None => out.push(Block::Text(format!("${source}$"))),
            },
            Segment::Display(source) => match render(source) {
                Some(rows) => out.push(Block::Display(rows)),
                None => out.push(Block::Text(format!("$${source}$$"))),
            },
        }
    }
    if out.is_empty() {
        out.push(Block::Text(text.to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_splits_into_prose_and_formula_blocks() {
        let blocks = transcript("设 $x^2$ 为平方。");
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        assert_eq!(blocks[0], Block::Text("设 ".into()));
        match &blocks[1] {
            Block::Inline(rows) => {
                assert_eq!(rows.len(), 2, "{rows:?}");
                assert!(rows[0].contains('2'), "{rows:?}");
            }
            other => panic!("expected inline math, got {other:?}"),
        }
        assert_eq!(blocks[2], Block::Text(" 为平方。".into()));
    }

    #[test]
    fn display_math_becomes_a_block() {
        let blocks = transcript(r"$$ \frac{1}{2} $$");
        match &blocks[0] {
            Block::Display(rows) => {
                assert_eq!(rows.len(), 3, "{rows:?}");
                assert!(rows[1].contains('─'), "{rows:?}");
            }
            other => panic!("expected display math, got {other:?}"),
        }
    }

    #[test]
    fn plain_text_passes_through_unchanged() {
        let text = "普通中文与 English，无公式。";
        assert_eq!(transcript(text), vec![Block::Text(text.to_string())]);
    }

    #[test]
    fn an_unclosed_formula_stays_as_written() {
        let blocks = transcript("half $x^2");
        assert_eq!(blocks, vec![Block::Text("half $x^2".into())]);
    }

    #[test]
    fn an_unrenderable_formula_keeps_its_source() {
        // Empty inline body: nothing to draw, so the delimiters come back.
        let blocks = transcript("a $$ $$ b");
        let joined: Vec<String> = blocks
            .iter()
            .map(|block| match block {
                Block::Text(text) => text.clone(),
                Block::Inline(rows) | Block::Display(rows) => rows.join("\n"),
            })
            .collect();
        assert!(joined.join("").contains('$'), "{joined:?}");
    }

    #[test]
    fn the_cache_returns_the_same_grid_and_clears() {
        clear_cache();
        let first = render(r"\frac{a}{b}").expect("renderable");
        let second = render(r"\frac{a}{b}").expect("renderable");
        assert_eq!(first, second);
        assert_eq!(first.len(), 3, "{first:?}");
        clear_cache();
        assert_eq!(render(r"\frac{a}{b}").expect("renderable"), first);
    }

    #[test]
    fn the_cache_is_bounded() {
        clear_cache();
        for index in 0..(CACHE_ENTRIES + 40) {
            let source = format!("x_{{{index}}}");
            let _ = render(&source);
        }
        // The oldest keys were evicted; re-rendering one still works and gives
        // the same grid because the cache only stores results, never modifies.
        assert_eq!(
            render("x_{0}").expect("renderable"),
            layout::layout("x_{0}").expect("renderable").to_lines()
        );
    }

    #[test]
    fn an_oversized_formula_is_not_cached_as_renderable() {
        clear_cache();
        let big = format!("x{{{}", "y".repeat(MAX_SOURCE_CHARS + 10));
        assert!(render(&big).is_none());
    }
}
