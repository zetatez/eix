//! Mermaid diagrams rendered through the `mmdc` CLI.
//!
//! Rendering is deliberately asynchronous: a fenced ```mermaid block asks for
//! a PNG once, a background thread runs `mmdc`, and the transcript keeps
//! reusing the cached image afterwards. Until the PNG exists the block shows a
//! small spinner, and any failure falls back to the highlighted source so the
//! diagram is never lost.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use egui::Ui;

use crate::theme::Theme;

static ENABLED: AtomicBool = AtomicBool::new(true);

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

#[derive(Clone)]
enum State {
    Pending,
    Ready(PathBuf),
    Failed(String),
}

fn cache() -> &'static Mutex<HashMap<u64, State>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, State>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub enum Outcome {
    NotMermaid,
    Rendered,
    /// Rendering failed; the caller should draw the source with this note.
    Unavailable(String),
}

/// Render a fenced `mermaid` block, or report that this is not one.
pub fn try_render(ui: &mut Ui, code: &str, theme: &Theme) -> Outcome {
    if !ENABLED.load(Ordering::Relaxed) {
        return Outcome::NotMermaid;
    }
    let syntax = first_line(code);
    if !matches!(
        syntax.as_str(),
        "sequencediagram"
            | "flowchart"
            | "graph"
            | "classdiagram"
            | "statediagram"
            | "erdiagram"
            | "gantt"
            | "pie"
            | "journey"
            | "mindmap"
            | "timeline"
    ) {
        return Outcome::NotMermaid;
    }

    let key = hash(code);
    let state = cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&key).cloned());
    let state = match state {
        Some(state) => state,
        None => {
            cache()
                .lock()
                .ok()
                .map(|mut cache| cache.insert(key, State::Pending));
            spawn(key, code.to_string());
            State::Pending
        }
    };

    match state {
        State::Pending => {
            pending(ui, theme);
            ui.ctx().request_repaint_after(Duration::from_millis(250));
            Outcome::Rendered
        }
        State::Ready(path) => match crate::images::file(ui.ctx(), &path) {
            Some(loaded) => {
                let max_width = (ui.available_width() - 2.0).max(120.0);
                let size = crate::images::fit(loaded.size, max_width, 560.0);
                egui::Frame::new()
                    .fill(theme.code_bg)
                    .stroke(egui::Stroke::new(1.0_f32, theme.border))
                    .corner_radius(egui::CornerRadius::same(9))
                    .inner_margin(egui::Margin::symmetric(11, 9))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.add(
                                egui::Image::new((loaded.id, size))
                                    .corner_radius(egui::CornerRadius::same(6)),
                            );
                        });
                    });
                ui.add_space(4.0);
                Outcome::Rendered
            }
            None => Outcome::Unavailable("cannot read rendered diagram".into()),
        },
        State::Failed(err) => Outcome::Unavailable(err),
    }
}

fn pending(ui: &mut Ui, theme: &Theme) {
    egui::Frame::new()
        .fill(theme.code_bg)
        .stroke(egui::Stroke::new(1.0_f32, theme.border))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    egui::RichText::new("rendering mermaid diagram…")
                        .size(11.0)
                        .color(theme.muted),
                );
            });
        });
    ui.add_space(4.0);
}

fn first_line(code: &str) -> String {
    code.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("%%"))
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn dir() -> PathBuf {
    std::env::temp_dir().join("eix-desktop-mermaid")
}

fn spawn(key: u64, code: String) {
    let _ = std::thread::Builder::new()
        .name(format!("eix-mermaid-{key:x}"))
        .spawn(move || {
            let result = render(key, &code);
            if let Ok(mut cache) = cache().lock() {
                match result {
                    Ok(path) => {
                        cache.insert(key, State::Ready(path));
                    }
                    Err(err) => {
                        cache.insert(key, State::Failed(err));
                    }
                }
            }
        });
}

fn render(key: u64, code: &str) -> Result<PathBuf, String> {
    let dir = dir();
    std::fs::create_dir_all(&dir).map_err(|err| format!("cannot create cache dir: {err}"))?;
    let source = dir.join(format!("{key:x}.mmd"));
    let output = dir.join(format!("{key:x}.png"));
    let config = dir.join(format!("{key:x}.puppeteer.json"));
    std::fs::write(&source, code).map_err(|err| format!("cannot write diagram: {err}"))?;
    let _ = std::fs::remove_file(&output);

    let mut command = std::process::Command::new("mmdc");
    command
        .arg("-i")
        .arg(&source)
        .arg("-o")
        .arg(&output)
        .arg("-b")
        .arg("transparent")
        .arg("-s")
        .arg("2");
    if let Some(chrome) = chrome() {
        let config_json = format!(
            "{{\"executablePath\":{:?},\"args\":[\"--no-sandbox\",\"--disable-gpu\"]}}",
            chrome
        );
        std::fs::write(&config, config_json)
            .map_err(|err| format!("cannot write config: {err}"))?;
        command.arg("-p").arg(&config);
        command.env("PUPPETEER_EXECUTABLE_PATH", &chrome);
    }

    let result = command
        .output()
        .map_err(|err| format!("mmdc is not available: {err} (install @mermaid-js/mermaid-cli)"))?;
    if !result.status.success() || !output.is_file() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let line = stderr
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("mmdc failed");
        return Err(trim_error(line));
    }
    Ok(output)
}

fn chrome() -> Option<String> {
    if let Ok(path) = std::env::var("EIX_MERMAID_CHROME") {
        if !path.trim().is_empty() {
            return Some(path);
        }
    }
    [
        "/usr/bin/google-chrome-stable",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/snap/bin/chromium",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
    ]
    .into_iter()
    .find(|path| PathBuf::from(path).is_file())
    .map(str::to_string)
}

fn trim_error(line: &str) -> String {
    let line = line.lines().next().unwrap_or_default().trim();
    let line = line.strip_prefix("Error: ").unwrap_or(line);
    if line.chars().count() > 180 {
        let mut short: String = line.chars().take(180).collect();
        short.push('…');
        short
    } else {
        line.to_string()
    }
}

fn hash(code: &str) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(code.as_bytes());
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::{first_line, trim_error};

    #[test]
    fn recognises_supported_diagram_headers() {
        assert_eq!(
            first_line("sequenceDiagram\n  A->>B: hi"),
            "sequencediagram"
        );
        assert_eq!(first_line("flowchart TD\n  A-->B"), "flowchart");
        assert_eq!(first_line("%% comment\ngraph LR\n  A-->B"), "graph");
    }

    #[test]
    fn error_lines_are_compact() {
        assert_eq!(trim_error("Error: boom\nmore"), "boom");
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::{first_line, trim_error};

    #[test]
    fn comments_and_blank_lines_skip_to_the_directive() {
        assert_eq!(first_line("\n\n%% note\nflowchart LR\nA-->B"), "flowchart");
        assert_eq!(first_line(""), "");
    }

    #[test]
    fn trim_error_takes_the_first_line_and_drops_the_prefix() {
        assert_eq!(trim_error("Error: boom  \nmore"), "boom");
        assert_eq!(trim_error("plain"), "plain");
    }

    #[test]
    fn trim_error_truncates_a_very_long_line() {
        let long = "x".repeat(300);
        let short = trim_error(&long);
        assert_eq!(short.chars().count(), 181);
        assert!(short.ends_with('…'));
    }
}
