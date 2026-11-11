//! Syntax highlighting for fenced code blocks.
//!
//! `syntect` already ships with eix (the TUI uses it), so the desktop reuses the
//! same syntax and theme data instead of inventing a second highlighter. The
//! resulting `LayoutJob` is cached by source and theme and cloned per frame.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Mutex, OnceLock};

use egui::{Color32, FontFamily, FontId, TextFormat};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;

struct Assets {
    syntaxes: SyntaxSet,
    themes: ThemeSet,
}

fn assets() -> &'static Assets {
    static ASSETS: OnceLock<Assets> = OnceLock::new();
    ASSETS.get_or_init(|| Assets {
        syntaxes: SyntaxSet::load_defaults_newlines(),
        themes: ThemeSet::load_defaults(),
    })
}

fn cache() -> &'static Mutex<HashMap<u64, egui::text::LayoutJob>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, egui::text::LayoutJob>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn theme(dark: bool) -> &'static Theme {
    let themes = &assets().themes.themes;
    let preferred = if dark {
        "base16-ocean.dark"
    } else {
        "InspiredGitHub"
    };
    themes
        .get(preferred)
        .or_else(|| themes.values().next())
        .expect("syntect ships default themes")
}

fn syntax_for(language: &str) -> &'static syntect::parsing::SyntaxReference {
    let assets = assets();
    let language = language.trim();
    if let Some(found) = assets.syntaxes.find_syntax_by_token(language) {
        return found;
    }
    let lower = language.to_ascii_lowercase();
    let extension = match lower.as_str() {
        "rust" | "rs" => "rs",
        "python" | "py" => "py",
        "javascript" | "js" => "js",
        "typescript" | "ts" => "ts",
        "tsx" => "tsx",
        "jsx" => "jsx",
        "shell" | "bash" | "sh" | "zsh" => "sh",
        "yaml" | "yml" => "yaml",
        "c++" | "cpp" => "cpp",
        "c#" | "csharp" | "cs" => "cs",
        "golang" | "go" => "go",
        "markdown" | "md" => "md",
        "docker" | "dockerfile" => "Dockerfile",
        "toml" => "toml",
        "json" | "jsonc" => "json",
        "html" => "html",
        "css" => "css",
        "sql" => "sql",
        "diff" | "patch" => "diff",
        "xml" => "xml",
        "ruby" | "rb" => "rb",
        "java" => "java",
        "kotlin" | "kt" => "kt",
        "swift" => "swift",
        "php" => "php",
        "lua" => "lua",
        "haskell" | "hs" => "hs",
        "elixir" | "ex" => "ex",
        "nix" => "nix",
        other => other,
    };
    assets
        .syntaxes
        .find_syntax_by_extension(extension)
        .unwrap_or_else(|| assets.syntaxes.find_syntax_plain_text())
}

fn key(code: &str, language: &str, dark: bool) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut hasher);
    language.hash(&mut hasher);
    dark.hash(&mut hasher);
    hasher.finish()
}

pub fn code_job(code: &str, language: &str, dark: bool, max_width: f32) -> egui::text::LayoutJob {
    let cache_key = key(code, language, dark);
    if let Ok(cache) = cache().lock() {
        if let Some(job) = cache.get(&cache_key) {
            let mut job = job.clone();
            job.wrap.max_width = max_width;
            return job;
        }
    }

    let mut job = build(code, language, dark);
    job.wrap.max_width = max_width;
    let mut cached = job.clone();
    if let Ok(mut cache) = cache().lock() {
        if cache.len() > 256 {
            cache.clear();
        }
        cached.wrap.max_width = f32::INFINITY;
        cache.insert(cache_key, cached);
    }
    job
}

fn build(code: &str, language: &str, dark: bool) -> egui::text::LayoutJob {
    let assets = assets();
    let syntax = syntax_for(language);
    let theme = theme(dark);
    let mut highlighter = HighlightLines::new(syntax, theme);
    let font_id = FontId::new(12.0, FontFamily::Monospace);
    let fallback = if dark {
        Color32::from_rgb(200, 205, 214)
    } else {
        Color32::from_rgb(45, 48, 55)
    };

    let mut job = egui::text::LayoutJob::default();
    let lines: Vec<&str> = code.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        let ranges = highlighter
            .highlight_line(line, &assets.syntaxes)
            .unwrap_or_default();
        if ranges.is_empty() {
            job.append(
                line,
                0.0,
                TextFormat {
                    font_id: font_id.clone(),
                    color: fallback,
                    ..Default::default()
                },
            );
        } else {
            for (style, text) in ranges {
                if text.is_empty() {
                    continue;
                }
                let mut format = TextFormat {
                    font_id: font_id.clone(),
                    color: Color32::from_rgb(
                        style.foreground.r,
                        style.foreground.g,
                        style.foreground.b,
                    ),
                    ..Default::default()
                };
                if style.font_style.contains(FontStyle::ITALIC) {
                    format.italics = true;
                }
                job.append(text, 0.0, format);
            }
        }
        if index + 1 < lines.len() {
            job.append(
                "\n",
                0.0,
                TextFormat {
                    font_id: font_id.clone(),
                    color: fallback,
                    ..Default::default()
                },
            );
        }
    }
    job
}

#[cfg(test)]
mod tests {
    use super::code_job;
    use std::collections::HashSet;

    #[test]
    fn rust_code_gets_multiple_colours() {
        let job = code_job(
            "fn main() { let answer: u32 = 42; println!(\"hi\"); }",
            "rust",
            false,
            640.0,
        );
        let colours: HashSet<_> = job
            .sections
            .iter()
            .map(|section| section.format.color)
            .collect();
        assert!(colours.len() >= 3, "only {} colours", colours.len());
    }

    #[test]
    fn unknown_language_falls_back_to_plain_text() {
        let job = code_job("not really code", "mystery-language", true, 400.0);
        assert!(!job.text.is_empty());
    }
}
