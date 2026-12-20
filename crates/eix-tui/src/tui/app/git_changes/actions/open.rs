//! `o` on a file row: hand the path to a configured external tool.

use super::*;

impl App {
    /// `o` in the files panel: launch the configured opener for the selected
    /// row. Nothing here waits for the child, and nothing writes to the
    /// terminal: the window keeps its cursor and the TUI stays responsive.
    pub(in crate::tui::app) fn open_selected_path(&mut self) {
        let Some(cwd) = self.git_changes.cwd.clone() else {
            return;
        };
        let Some(row) = self
            .git_changes
            .entries
            .get(self.git_changes.selected)
            .cloned()
        else {
            // An empty selection is not an error.
            return;
        };
        let (relative, is_dir) = match row {
            ChangeRow::File { index, .. } => match self.git_changes.changes.get(index) {
                Some(change) => (change.path.clone(), false),
                None => return,
            },
            ChangeRow::Dir { path, .. } => (path, true),
        };
        let absolute = cwd.join(&relative);
        // A directory is only a target when a rule claims it; otherwise the
        // cursor is on a fold, not on something an editor can open.
        if is_dir && !eix_core::opener::any_rule_matches(&self.open_rules, &relative, &absolute) {
            self.status = format!("{relative}/ is a directory · o opens files");
            return;
        }
        let line = self.open_line_for(&relative, is_dir);
        let command = match eix_core::opener::resolve(&self.open_rules, &relative, &absolute, line)
        {
            Ok(command) => command,
            Err(err) => {
                self.status = format!("open {relative}: {err}");
                return;
            }
        };
        match spawn_detached(&command.argv, &cwd) {
            Ok(()) => {
                self.status = format!("opened {relative} with {}", command.name);
            }
            // The view is untouched: the row and cursor still describe what the
            // user was looking at, only the status line reports the failure.
            Err(err) => {
                let program = command.argv.first().map(String::as_str).unwrap_or("");
                self.status = format!("open {relative} with {} ({program}): {err}", command.name);
            }
        }
    }

    /// New-side line the line cursor sits on, when that cursor is over this
    /// file. Outside the line view there is no line to name, so `{line}` opens
    /// at the top of the file instead.
    fn open_line_for(&self, path: &str, is_dir: bool) -> Option<u32> {
        if is_dir {
            return None;
        }
        let view = self.git_changes.stage_view.as_ref()?;
        if view.path != path {
            return None;
        }
        let lines = &self.git_changes.preview.as_ref()?.view.lines;
        new_line_at(lines, view.cursor)
    }
}

/// Line number on the new side of the diff at `cursor`.
fn new_line_at(lines: &[String], cursor: usize) -> Option<u32> {
    let mut new_no: Option<usize> = None;
    for (index, line) in lines.iter().enumerate().take(cursor + 1) {
        if line.starts_with("@@") {
            let mut parts = line.split_whitespace();
            parts.next()?;
            parts.next()?;
            let new = parts.next()?.strip_prefix('+')?;
            let start = new.split(',').next()?.parse::<usize>().ok()?;
            // The header itself names the hunk's first line on the new side.
            if index == cursor {
                return Some(start as u32);
            }
            new_no = Some(start);
            continue;
        }
        let Some(number) = new_no else {
            continue;
        };
        if index == cursor {
            return Some(number as u32);
        }
        // A removed line exists on the old side only; everything else advances
        // the new-side counter.
        if !line.starts_with('-') {
            new_no = Some(number + 1);
        }
    }
    None
}

/// Start the opener in its own session: no inherited terminal, no wait, and no
/// shared process group, so quitting the TUI or pressing Ctrl-C does not take
/// the tool down with it.
pub(in crate::tui::app) fn opener_command(
    argv: &[String],
    cwd: &std::path::Path,
) -> std::io::Result<std::process::Command> {
    use std::process::{Command, Stdio};

    let (program, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty command"))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // `setsid` detaches the child from the terminal's session, so the
        // alternate screen and the TUI's signals never reach it.
        //
        // SAFETY: `pre_exec` runs in the forked child before `exec`, and
        // `setsid` is async-signal-safe there; it touches no shared state.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    Ok(command)
}

/// Spawn without waiting: the child outlives the call and never shares the
/// terminal.
fn spawn_detached(argv: &[String], cwd: &std::path::Path) -> std::io::Result<()> {
    opener_command(argv, cwd)?.spawn().map(|_child| ())
}

#[cfg(test)]
mod tests {
    use super::new_line_at;

    #[test]
    fn the_line_cursor_maps_to_the_new_side_of_the_diff() {
        let lines: Vec<String> = [
            "diff --git a/x.rs b/x.rs",
            "@@ -10,4 +10,5 @@ fn a() {",
            " ctx",
            "-old",
            "+new",
            "+extra",
            " tail",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        // Cursor on the first context line is line 10 on the new side.
        assert_eq!(new_line_at(&lines, 2), Some(10));
        // A removed line does not advance the new-side counter.
        assert_eq!(new_line_at(&lines, 3), Some(11));
        assert_eq!(new_line_at(&lines, 4), Some(11));
        assert_eq!(new_line_at(&lines, 5), Some(12));
        // The header itself names the hunk's start.
        assert_eq!(new_line_at(&lines, 1), Some(10));
        // No hunk yet: no line to name.
        assert_eq!(new_line_at(&lines, 0), None);
    }
}
