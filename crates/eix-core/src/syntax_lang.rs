//! Fenced-code language aliases shared by both frontends.
//!
//! The TUI and the desktop client both highlight Markdown code fences with the
//! bundled `syntect` syntax set. That set resolves a language by name or file
//! extension, but common fence tokens (`ts`, `golang`, `csharp`, `yml`, …) do
//! not match either, so each frontend used to carry its own copy of the alias
//! table and could drift. This is the single source of truth; callers pass the
//! result to `SyntaxSet::find_syntax_by_token`.

/// Map a fence language token such as `ts` or `golang` to the name `syntect`
/// recognises. Unknown tokens are returned trimmed and unchanged so a caller's
/// extension fallback still sees the original spelling.
pub fn syntax_token(language: &str) -> &str {
    // A fence may carry extra words (`rust,ignore`, `rust {.line-numbers}`);
    // only the first token selects the grammar. Trim first so leading spaces
    // do not produce an empty token.
    let language = language
        .trim()
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | '{' | '}'))
        .next()
        .unwrap_or("")
        .trim();
    match language.to_ascii_lowercase().as_str() {
        // Shells all resolve to the bundled bash grammar.
        "sh" | "shell" | "zsh" => "bash",
        "yml" => "yaml",
        // No TypeScript grammar is bundled; JavaScript is the closest match.
        "ts" | "tsx" | "jsx" | "typescript" => "javascript",
        "golang" => "go",
        "csharp" | "cs" => "c#",
        "c++" => "cpp",
        "py" => "python",
        "rs" => "rust",
        "rb" => "ruby",
        "hs" => "haskell",
        "md" => "markdown",
        "make" | "mk" => "makefile",
        _ => language,
    }
}

#[cfg(test)]
mod tests {
    use super::syntax_token;

    #[test]
    fn aliases_collapse_to_the_bundled_names() {
        assert_eq!(syntax_token("ts"), "javascript");
        assert_eq!(syntax_token("golang"), "go");
        assert_eq!(syntax_token("csharp"), "c#");
        assert_eq!(syntax_token("yml"), "yaml");
        assert_eq!(syntax_token("sh"), "bash");
    }

    #[test]
    fn a_fence_with_options_uses_only_the_first_word() {
        assert_eq!(syntax_token("rust,ignore"), "rust");
        assert_eq!(syntax_token("rust {.line-numbers}"), "rust");
        assert_eq!(syntax_token("  go  "), "go");
    }

    #[test]
    fn unknown_tokens_are_returned_unchanged() {
        assert_eq!(syntax_token("mystery-language"), "mystery-language");
        assert_eq!(syntax_token(""), "");
    }
}
