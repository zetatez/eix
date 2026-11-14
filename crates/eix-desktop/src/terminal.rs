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

#[derive(Debug, Clone)]
pub struct Line {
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
    }

    /// Drain background output. Returns true when something changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.rx.try_recv() {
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
        self.lines.push(Line { kind, text });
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
    use super::Terminal;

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
