//! Config-declared command hooks.
//!
//! A `[[hooks]]` entry names an executable instead of a plugin. The host runs
//! it once per hook event, writes the payload as a single JSON line on stdin,
//! and reads one JSON object from stdout. This reuses the plugin hook pipeline
//! (ordering, timeouts, `on_error`, audit records) without spawning a long-lived
//! plugin process, which keeps small local checks cheap.

use std::process::Stdio;

use anyhow::{Context, Result};
use eix_core::plugin::PluginInitializeResult;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::{BackendFuture, ExtensionBackend, PluginSpec};

pub(super) struct CommandHookBackend {
    name: String,
    command: String,
    args: Vec<String>,
}

impl CommandHookBackend {
    pub(super) fn new(name: String, command: String, args: Vec<String>) -> Self {
        Self {
            name,
            command,
            args,
        }
    }
}

impl ExtensionBackend for CommandHookBackend {
    fn name(&self) -> &str {
        &self.name
    }

    fn initialize<'a>(
        &'a self,
        _spec: &'a PluginSpec,
    ) -> BackendFuture<'a, Result<PluginInitializeResult>> {
        // Command hooks are declared, not negotiated: they have no handshake.
        Box::pin(async { Ok(PluginInitializeResult::default()) })
    }

    fn request<'a>(&'a self, method: &'a str, params: Value) -> BackendFuture<'a, Result<Value>> {
        Box::pin(async move {
            let mut command = Command::new(&self.command);
            command
                .args(&self.args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let mut child = command
                .spawn()
                .with_context(|| format!("cannot start hook command {:?}", self.command))?;
            let payload = serde_json::json!({ "method": method, "params": params });
            if let Some(mut stdin) = child.stdin.take() {
                let mut line = serde_json::to_vec(&payload)?;
                line.push(b'\n');
                stdin.write_all(&line).await?;
                drop(stdin);
            }
            let output = child.wait_with_output().await?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!(
                    "hook command {:?} exited with {}: {}",
                    self.command,
                    output.status,
                    stderr.trim()
                );
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let trimmed = stdout.trim();
            if trimmed.is_empty() {
                return Ok(Value::Null);
            }
            serde_json::from_str(trimmed).with_context(|| {
                format!(
                    "hook command {:?} did not print a JSON object",
                    self.command
                )
            })
        })
    }

    fn notify<'a>(&'a self, _method: &'a str, _params: Value) -> BackendFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn is_closed(&self) -> bool {
        false
    }

    fn exit_reason<'a>(&'a self) -> BackendFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn shutdown<'a>(&'a self) -> BackendFuture<'a, ()> {
        Box::pin(async {})
    }
}
