//! Undo one turn's text changes without touching later turns.
//!
//! Snapshots only store the pre-image of a write, so the daemon can rebuild a
//! turn's diff as `pre -> post`. Rewinding that diff onto the current file is
//! a three-way problem: the file may have been edited again afterwards. Each
//! hunk is applied only when its turn-end text still occurs exactly once in
//! the current file. A hunk that no longer matches means a later turn touched
//! the same lines, so the file is reported as skipped instead of overwritten.

use similar::{ChangeTag, TextDiff};

/// Undo the change `base -> after` from `current`.
///
/// `base` is the file before the turn, `after` its content when the turn
/// ended, and `current` the file as it is now. Returns `None` when a hunk no
/// longer matches unambiguously, so the caller must leave the file alone.
pub fn revert_text(base: &str, after: &str, current: &str) -> Option<String> {
    if current == base {
        // Already in the pre-turn state.
        return Some(current.to_string());
    }
    if current == after {
        return Some(base.to_string());
    }
    let diff = TextDiff::from_lines(base, after);
    // Context makes a hunk's location unambiguous; when later edits crowd it,
    // fall back to less context before giving up.
    for context in [3usize, 1, 0] {
        let groups = diff.grouped_ops(context);
        if let Some(result) = apply_groups(&diff, &groups, current) {
            return Some(result);
        }
    }
    None
}

fn apply_groups(
    diff: &TextDiff<'_, '_, '_, str>,
    groups: &[Vec<similar::DiffOp>],
    current: &str,
) -> Option<String> {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for group in groups {
        let mut old = String::new();
        let mut new = String::new();
        for op in group {
            for change in diff.iter_changes(op) {
                match change.tag() {
                    ChangeTag::Equal => {
                        old.push_str(change.value());
                        new.push_str(change.value());
                    }
                    ChangeTag::Delete => old.push_str(change.value()),
                    ChangeTag::Insert => new.push_str(change.value()),
                }
            }
        }
        if old == new {
            continue;
        }
        let start = find_unique(current, &new)?;
        edits.push((start, new.len(), old));
    }
    if edits.is_empty() {
        return Some(current.to_string());
    }
    edits.sort_by_key(|(start, _, _)| *start);
    // Overlapping hunks cannot both be applied to the same bytes.
    for pair in edits.windows(2) {
        if pair[0].0 + pair[0].1 > pair[1].0 {
            return None;
        }
    }
    let mut out = current.to_string();
    for (start, len, replacement) in edits.into_iter().rev() {
        out.replace_range(start..start + len, &replacement);
    }
    Some(out)
}

/// Offset of the only whole-line occurrence of `needle` in `haystack`.
fn find_unique(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    let mut found = None;
    for (start, _) in haystack.match_indices(needle) {
        let end = start + needle.len();
        let line_start = start == 0 || haystack.as_bytes()[start - 1] == b'\n';
        let line_end =
            end == haystack.len() || needle.ends_with('\n') || haystack.as_bytes()[end] == b'\n';
        if line_start && line_end {
            if found.is_some() {
                return None;
            }
            found = Some(start);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverts_the_turn_and_keeps_later_edits() {
        let base = "one\ntwo\nthree\nfour\nfive\n";
        let after = "one\nTWO\nthree\nfour\nfive\n";
        let current = "one\nTWO\nthree\nfour\nFIVE\n";
        let reverted = revert_text(base, after, current).expect("revert");
        assert_eq!(reverted, "one\ntwo\nthree\nfour\nFIVE\n");
    }

    #[test]
    fn exact_post_image_returns_the_pre_image() {
        let base = "a\nb\n";
        let after = "a\nB\nc\n";
        assert_eq!(revert_text(base, after, after).as_deref(), Some(base));
    }

    #[test]
    fn conflicts_are_reported_not_guessed() {
        // The turn changed the same line a later turn changed again.
        let base = "a\nb\n";
        let after = "a\nB\n";
        let current = "a\nBB\n";
        assert_eq!(revert_text(base, after, current), None);
    }

    #[test]
    fn repeated_context_is_ambiguous() {
        let base = "same\nsame\n";
        let after = "same\nSAME\n";
        let current = "same\nSAME\nother\nsame\nSAME\n";
        assert_eq!(revert_text(base, after, current), None);
    }

    #[test]
    fn disjoint_hunks_apply_together() {
        let base = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n";
        let after = "A\nb\nc\nd\ne\nf\ng\nh\ni\nJ\n";
        let current = "A\nb\nc\nd\ne\nf\ng\nh\ni\nJ\nk\n";
        assert_eq!(
            revert_text(base, after, current).as_deref(),
            Some("a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\n")
        );
    }

    #[test]
    fn already_reverted_is_unchanged() {
        let base = "a\nb\n";
        let after = "a\nB\n";
        assert_eq!(revert_text(base, after, base).as_deref(), Some(base));
    }
}
