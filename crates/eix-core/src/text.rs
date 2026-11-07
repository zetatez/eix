//! Small text helpers shared by the daemon, the plugins and the frontends.

/// Truncate `text` to at most `max` bytes without splitting a UTF-8 code
/// point, appending an ellipsis when anything was dropped.
///
/// The daemon truncates provider bodies, plugin output, log lines and picker
/// rows. Every one of those can be arbitrary UTF-8, so slicing at a raw byte
/// offset would panic on a multi-byte character. Keeping a single
/// implementation means the boundary walk cannot be forgotten at a new call
/// site.
pub fn truncate_ellipsis(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_short_text_untouched() {
        assert_eq!(truncate_ellipsis("hello", 5), "hello");
        assert_eq!(truncate_ellipsis("hello", 99), "hello");
        assert_eq!(truncate_ellipsis("", 0), "");
    }

    #[test]
    fn never_splits_a_code_point() {
        // Each CJK character is three bytes, so a two-byte budget lands inside
        // one and must fall back to the previous boundary instead of panicking.
        assert_eq!(truncate_ellipsis("漢字漢字", 4), "漢…");
        assert_eq!(truncate_ellipsis("漢字", 3), "漢…");
        // An emoji is four bytes; a one-byte budget has nothing to keep.
        assert_eq!(truncate_ellipsis("🚀abc", 1), "…");
        // ASCII still truncates at the requested width.
        assert_eq!(truncate_ellipsis("abcdef", 3), "abc…");
    }
}
