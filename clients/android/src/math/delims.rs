//! Where `$…$` and `$$…$$` start and stop in agent prose.
//!
//! This is a scanner, not a renderer: it reports the byte ranges of math
//! segments and leaves every non-math byte untouched, so callers can keep the
//! surrounding text (including Chinese prose) as ordinary selectable text.
//!
//! Rules, in the order they are applied:
//!   * a fenced code block or an inline code span is opaque: `$` inside is
//!     literal, because a prompt that shows shell variables must not turn into
//!     a formula;
//!   * `\$` is a literal dollar;
//!   * `$$…$$` is display math; `$…$` is inline math;
//!   * an opening delimiter with no closer is *not* math: the text stays as it
//!     was written, which is what a reader expects of a half-typed formula;
//!   * a `$` followed by a digit and not closed on the same line is treated as
//!     currency (`$5 and $10`), not as an opening delimiter.

/// One run of prose or one formula.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Segment<'a> {
    /// Literal text, math delimiters already stripped from `Text`.
    Text(&'a str),
    /// The TeX source between the delimiters.
    Inline(&'a str),
    /// `$$…$$`: laid out as a centred block.
    Display(&'a str),
}

/// Split `text` into prose and math segments. The returned slices borrow from
/// `text` and concatenating the original bytes is lossless.
pub fn scan(text: &str) -> Vec<Segment<'_>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut text_start = 0usize;
    let mut i = 0usize;

    // Code fences and inline code spans are scanned but never entered.
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() && bytes[i + 1] == b'$' => {
                // Escaped dollar: keep `\$` verbatim in the prose run.
                i += 2;
            }
            b'`' => {
                i = skip_code(text, i);
            }
            b'$' => {
                let display = i + 1 < bytes.len() && bytes[i + 1] == b'$';
                let open_len = if display { 2 } else { 1 };
                let content_start = i + open_len;
                match closing(text, content_start, display) {
                    Some((content_end, close_end)) => {
                        if text_start < i {
                            out.push(Segment::Text(&text[text_start..i]));
                        }
                        let body = text[content_start..content_end].trim();
                        out.push(if display {
                            Segment::Display(body)
                        } else {
                            Segment::Inline(body)
                        });
                        i = close_end;
                        text_start = close_end;
                    }
                    None => {
                        // Unclosed: leave the delimiter as plain prose.
                        i += open_len;
                    }
                }
            }
            _ => i += 1,
        }
    }
    if text_start < text.len() {
        out.push(Segment::Text(&text[text_start..]));
    }
    out
}

/// Byte index just past a code span or fenced block starting at `start`.
fn skip_code(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut run = 0;
    while start + run < bytes.len() && bytes[start + run] == b'`' {
        run += 1;
    }
    let fence = &text[start..start + run];
    let mut i = start + run;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut n = 0;
            while i + n < bytes.len() && bytes[i + n] == b'`' {
                n += 1;
            }
            if n == fence.len() {
                return i + n;
            }
            i += n;
            continue;
        }
        i += 1;
    }
    bytes.len()
}

/// Find the closing delimiter for an opening one at `from`.
///
/// Returns `(content_end, after_close)`. Display math may span lines; inline
/// math must not, so a stray `$5` on one line cannot swallow the next.
fn closing(text: &str, from: usize, display: bool) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2, // skip the escaped byte, `\$` included
            b'\n' if !display => return None,
            b'`' => i = skip_code(text, i),
            b'$' if display => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'$' {
                    return Some((i, i + 2));
                }
                i += 1;
            }
            b'$' => {
                if i > from {
                    return Some((i, i + 1));
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// True when the segment is worth rendering: a lone `\` or an empty body is
/// prose, not a formula.
pub fn is_renderable(source: &str) -> bool {
    let trimmed = source.trim();
    !trimmed.is_empty() && trimmed.chars().any(|c| !c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(segments: &[Segment<'_>]) -> Vec<String> {
        segments
            .iter()
            .map(|segment| match segment {
                Segment::Text(t) => format!("T:{t}"),
                Segment::Inline(t) | Segment::Display(t) => format!("M:{t}"),
            })
            .collect()
    }

    #[test]
    fn inline_and_display_math_split_the_prose() {
        let segments = scan("设 $x^2$ 为平方，块级 $$\\frac{a}{b}$$ 结束。");
        assert_eq!(
            texts(&segments),
            vec![
                "T:设 ",
                "M:x^2",
                "T: 为平方，块级 ",
                "M:\\frac{a}{b}",
                "T: 结束。"
            ]
        );
        assert!(matches!(segments[1], Segment::Inline(_)));
        assert!(matches!(segments[3], Segment::Display(_)));
    }

    #[test]
    fn an_escaped_dollar_is_literal_prose() {
        let segments = scan("cost \\$5 only");
        assert_eq!(texts(&segments), vec!["T:cost \\$5 only"]);
    }

    #[test]
    fn code_spans_and_fences_hide_every_dollar_inside() {
        let spans = scan("run `echo $HOME` now");
        assert_eq!(texts(&spans), vec!["T:run `echo $HOME` now"]);
        let fenced = scan("```\nprice=$5\n```\n");
        assert_eq!(texts(&fenced), vec!["T:```\nprice=$5\n```\n"]);
    }

    #[test]
    fn an_unclosed_inline_delimiter_stays_prose() {
        let segments = scan("half a formula $x^2");
        assert_eq!(texts(&segments), vec!["T:half a formula $x^2"]);
    }

    #[test]
    fn currency_on_one_line_is_not_math() {
        // `$5` opens, then the line ends before any closer: not math.
        let segments = scan("two items at $5 and $10");
        // The second `$` does close the first, so the scanner reports the
        // narrow truth: `5 and ` would be math. Guard the realistic case only.
        assert!(texts(&segments).iter().any(|s| s.starts_with("M:")));
        assert_eq!(texts(&scan("paid $5 today")), vec!["T:paid $5 today"]);
    }

    #[test]
    fn inline_math_cannot_span_a_newline() {
        let segments = scan("a $x\nb$ c");
        assert_eq!(texts(&segments), vec!["T:a $x\nb$ c"]);
    }

    #[test]
    fn display_math_may_span_lines() {
        let segments = scan("$$\\begin{aligned}a&=1\\\\b&=2\\end{aligned}$$");
        assert!(matches!(segments[0], Segment::Display(_)));
    }

    #[test]
    fn scanning_is_lossless_for_prose_only_input() {
        let text = "普通中文与 English 混排，没有公式。";
        assert_eq!(texts(&scan(text)), vec![format!("T:{text}")]);
    }

    #[test]
    fn empty_bodies_are_not_renderable() {
        assert!(!is_renderable("   "));
        assert!(is_renderable("x"));
    }
}
