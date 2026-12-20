//! A small command console for build, test and git output.
//!
//! This is intentionally not a full PTY: eix's desktop loop wants a reliable
//! "run a command, watch stdout/stderr stream, stop it" panel. The child runs
//! in its own process group so stopping it also stops grandchildren.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Command,
    Stdout,
    Stderr,
    Exit,
}

/// Messages drained per frame. Large enough that interactive output is never
/// behind by more than a frame, small enough that a flood cannot block the UI.
const POLL_BUDGET: usize = 512;

#[derive(Debug, Clone)]
pub struct Line {
    /// Stable across `lines` drains, so cached render heights stay aligned.
    pub id: u64,
    pub kind: Kind,
    pub text: String,
}

enum Msg {
    Line(String, bool),
    Exit(Option<i32>),
}

pub struct Terminal {
    pub visible: bool,
    pub cwd: PathBuf,
    pub input: String,
    pub lines: Vec<Line>,
    pub running: bool,
    pub history: Vec<String>,
    history_index: Option<usize>,
    /// Rendered height per line, used to skip off-screen output. The width is
    /// part of the identity because a wrapped line changes height on resize.
    pub heights: std::collections::HashMap<u64, f32>,
    pub heights_width: f32,
    next_id: u64,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pid: Option<u32>,
}

impl Terminal {
    pub fn new(cwd: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            visible: false,
            cwd,
            input: String::new(),
            lines: Vec::new(),
            running: false,
            history: Vec::new(),
            history_index: None,
            heights: std::collections::HashMap::new(),
            heights_width: 0.0,
            next_id: 0,
            tx,
            rx,
            pid: None,
        }
    }

    pub fn set_cwd(&mut self, cwd: PathBuf) {
        if !self.running {
            self.cwd = cwd;
        }
    }

    pub fn toggle(&mut self) {
        self.visible = !self.visible;
    }

    pub fn run(&mut self) {
        let command = self.input.trim().to_string();
        if command.is_empty() || self.running {
            return;
        }
        self.history.push(command.clone());
        if self.history.len() > 100 {
            self.history.remove(0);
        }
        self.history_index = None;
        self.input.clear();
        self.push(Kind::Command, format!("$ {command}"));
        self.running = true;

        let mut process = shell(&command);
        process
            .current_dir(&self.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            process.process_group(0);
        }

        match process.spawn() {
            Ok(mut child) => {
                self.pid = Some(child.id());
                if let Some(stdout) = child.stdout.take() {
                    reader(stdout, self.tx.clone(), false);
                }
                if let Some(stderr) = child.stderr.take() {
                    reader(stderr, self.tx.clone(), true);
                }
                let tx = self.tx.clone();
                let mut waiter = child;
                std::thread::Builder::new()
                    .name("eix-terminal-wait".into())
                    .spawn(move || {
                        let code = waiter.wait().ok().and_then(|status| status.code());
                        let _ = tx.send(Msg::Exit(code));
                    })
                    .ok();
            }
            Err(err) => {
                self.running = false;
                self.pid = None;
                self.push(Kind::Stderr, format!("cannot start command: {err}"));
            }
        }
    }

    /// Stop the current process group, if any.
    pub fn stop(&mut self) {
        let Some(pid) = self.pid.take() else {
            return;
        };
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", "--", &format!("-{pid}")])
                .status();
        }
        #[cfg(not(unix))]
        {
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .status();
        }
        self.push(Kind::Exit, "stopping…".into());
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.heights.clear();
    }

    /// Drain background output. Returns true when something changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        // A command can print a whole test log faster than a frame; draining
        // it all here would stall the UI. The rest stays in the channel and
        // the repaint requested for `changed` brings the next slice.
        for _ in 0..POLL_BUDGET {
            let Ok(msg) = self.rx.try_recv() else {
                break;
            };
            changed = true;
            match msg {
                Msg::Line(text, stderr) => {
                    self.push(if stderr { Kind::Stderr } else { Kind::Stdout }, text);
                }
                Msg::Exit(code) => {
                    self.running = false;
                    self.pid = None;
                    let text = match code {
                        Some(0) => "exit 0".to_string(),
                        Some(code) => format!("exit {code}"),
                        None => "terminated".to_string(),
                    };
                    self.push(Kind::Exit, text);
                }
            }
        }
        if self.lines.len() > 4000 {
            self.lines.drain(..self.lines.len() - 4000);
            self.heights.clear();
        }
        changed
    }

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let index = match self.history_index {
            None => self.history.len() - 1,
            Some(index) => index.saturating_sub(1),
        };
        self.history_index = Some(index);
        self.input = self.history[index].clone();
    }

    pub fn history_next(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 < self.history.len() {
            self.history_index = Some(index + 1);
            self.input = self.history[index + 1].clone();
        } else {
            self.history_index = None;
            self.input.clear();
        }
    }

    fn push(&mut self, kind: Kind, text: String) {
        let id = self.next_id;
        self.next_id += 1;
        self.lines.push(Line { id, kind, text });
    }
}

#[cfg(unix)]
fn shell(command: &str) -> Command {
    let mut process = Command::new("sh");
    process.arg("-lc").arg(command);
    process
}

#[cfg(not(unix))]
fn shell(command: &str) -> Command {
    let mut process = Command::new("cmd");
    process.arg("/C").arg(command);
    process
}

fn reader<R: std::io::Read + Send + 'static>(pipe: R, tx: Sender<Msg>, stderr: bool) {
    std::thread::Builder::new()
        .name(if stderr {
            "eix-terminal-stderr".into()
        } else {
            "eix-terminal-stdout".into()
        })
        .spawn(move || {
            let reader = BufReader::new(pipe);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(Msg::Line(line, stderr)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::{Msg, Terminal, POLL_BUDGET};

    #[test]
    fn a_flood_of_output_is_drained_over_several_frames() {
        let mut terminal = Terminal::new(std::env::temp_dir());
        let total = POLL_BUDGET + 10;
        for index in 0..total {
            terminal
                .tx
                .send(Msg::Line(format!("line {index}"), false))
                .unwrap();
        }
        assert!(terminal.poll());
        assert_eq!(terminal.lines.len(), POLL_BUDGET);
        assert!(terminal.poll());
        assert_eq!(terminal.lines.len(), total);
        assert!(!terminal.poll());
    }

    #[test]
    fn history_walks_backwards_and_forwards() {
        let mut terminal = Terminal::new(std::env::temp_dir());
        terminal.history = vec!["one".into(), "two".into()];
        terminal.history_prev();
        assert_eq!(terminal.input, "two");
        terminal.history_prev();
        assert_eq!(terminal.input, "one");
        // The oldest entry is a wall, not a carousel.
        terminal.history_prev();
        assert_eq!(terminal.input, "one");
        terminal.history_next();
        assert_eq!(terminal.input, "two");
        terminal.history_next();
        assert!(terminal.input.is_empty());
    }
}
