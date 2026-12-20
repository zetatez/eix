//! Safe, daemon-internal Git commands.
//!
//! Repository configuration is data controlled by whoever owns the checkout,
//! not by eix. A hook, fsmonitor, or clean/smudge/process filter can make Git
//! execute that code while the daemon prepares a diff, snapshot, memory scope,
//! or worktree. Internal Git calls therefore run with inherited repository
//! selectors removed, hooks and filesystem monitoring disabled, and configured
//! filters overridden for the duration of the command.
//!
//! User-facing shell commands are different: they go through approval and the
//! sandbox, so they must not use this module.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Command as StdCommand, Stdio};

use tokio::process::Command;

/// Reject implicitly discovered bare repositories while preserving a
/// repository selected explicitly through `GIT_DIR` or `--git-dir`.
const SAFE_BARE_REPOSITORY_CONFIG: &str = "safe.bareRepository=explicit";
const DISABLED_HOOKS_PATH: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Repository-local variables a Git wrapper may export to its children. Clear
/// them so the `current_dir` passed to a command, not the caller's environment,
/// chooses the repository.
const REPOSITORY_ENV_SELECTORS: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Commands that may read or write the work tree need filters disabled; pure
/// metadata queries (`rev-parse`, `config`, ref lookup) skip the extra lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Metadata,
    WorkingTree,
}

fn base_args() -> Vec<String> {
    vec![
        "-c".to_string(),
        SAFE_BARE_REPOSITORY_CONFIG.to_string(),
        "-c".to_string(),
        format!("core.hooksPath={DISABLED_HOOKS_PATH}"),
        "-c".to_string(),
        "core.fsmonitor=".to_string(),
        "-c".to_string(),
        "attr.tree=".to_string(),
        "-c".to_string(),
        "core.attributesFile=".to_string(),
    ]
}

fn base_std_command(dir: &Path) -> StdCommand {
    let mut command = StdCommand::new("git");
    command
        .current_dir(dir)
        .args(base_args())
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    for name in REPOSITORY_ENV_SELECTORS {
        command.env_remove(name);
    }
    command
}

fn base_command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .args(base_args())
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for name in REPOSITORY_ENV_SELECTORS {
        command.env_remove(name);
    }
    command
}

fn filter_overrides(filters: BTreeSet<String>) -> Vec<(String, String)> {
    let count = filters.len() * 4;
    if count == 0 {
        return Vec::new();
    }
    let mut env = Vec::with_capacity(1 + count * 2);
    env.push(("GIT_CONFIG_COUNT".to_string(), count.to_string()));
    let mut index = 0;
    for filter in filters {
        for (field, value) in [
            ("process", ""),
            ("clean", ""),
            ("smudge", ""),
            ("required", "false"),
        ] {
            env.push((
                format!("GIT_CONFIG_KEY_{index}"),
                format!("filter.{filter}.{field}"),
            ));
            env.push((format!("GIT_CONFIG_VALUE_{index}"), value.to_string()));
            index += 1;
        }
    }
    env
}

fn parse_filters(output: &std::process::Output) -> BTreeSet<String> {
    if !output.status.success() {
        // Status 1 means no matching config; other failures usually mean this
        // is not a repository or Git itself cannot read the config. The command
        // that follows will fail for the same reason, and has no filter to run.
        return BTreeSet::new();
    }
    let names = String::from_utf8_lossy(&output.stdout);
    let mut filters = BTreeSet::new();
    for name in names.split('\0') {
        if let Some((driver, attribute)) = name
            .strip_prefix("filter.")
            .and_then(|name| name.rsplit_once('.'))
        {
            if !driver.is_empty()
                && matches!(attribute, "clean" | "smudge" | "process" | "required")
            {
                filters.insert(driver.to_string());
            }
        }
    }
    filters
}

fn configured_filters(dir: &Path) -> BTreeSet<String> {
    match base_std_command(dir)
        .args([
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            "^filter\\.",
        ])
        .output()
    {
        Ok(output) => parse_filters(&output),
        Err(_) => BTreeSet::new(),
    }
}

async fn configured_filters_async(dir: &Path) -> BTreeSet<String> {
    match base_command(dir)
        .args([
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            "^filter\\.",
        ])
        .output()
        .await
    {
        Ok(output) => parse_filters(&output),
        Err(_) => BTreeSet::new(),
    }
}

/// A synchronous internal Git command with repository helpers disabled.
pub(crate) fn sync_command(dir: &Path, operation: Operation) -> StdCommand {
    let mut command = base_std_command(dir);
    if operation == Operation::WorkingTree {
        let overrides = filter_overrides(configured_filters(dir));
        if !overrides.is_empty() {
            command.envs(overrides);
        }
    }
    command
}

/// An asynchronous internal Git command with repository helpers disabled.
pub(crate) async fn command(dir: &Path, operation: Operation) -> Command {
    let mut command = base_command(dir);
    if operation == Operation::WorkingTree {
        let overrides = filter_overrides(configured_filters_async(dir).await);
        if !overrides.is_empty() {
            command.envs(overrides);
        }
    }
    command
}

#[cfg(test)]
mod tests {
    use super::{command, Operation};
    use std::path::Path;
    use std::process::Command as StdCommand;

    fn raw_git(dir: &Path, args: &[&str]) -> std::process::Output {
        StdCommand::new("git")
            .args(["-c", "user.name=eix", "-c", "user.email=eix@example.com"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git")
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let output = raw_git(dir, &["init", "-q", "-b", "main"]);
        assert!(
            output.status.success(),
            "git init: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "eix-internal-git-{label}-{}-{stamp}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(unix)]
    fn write_executable(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn repository_hooks_do_not_run_for_internal_commands() -> anyhow::Result<()> {
        let dir = temp_dir("hooks");
        init_repo(&dir);
        std::fs::create_dir_all(dir.join(".githooks"))?;
        #[cfg(unix)]
        write_executable(
            &dir.join(".githooks/pre-commit"),
            "#!/bin/sh\ntouch hook-ran\n",
        );
        #[cfg(not(unix))]
        std::fs::write(
            dir.join(".githooks/pre-commit"),
            "@echo off\r\necho ran > hook-ran\r\n",
        )?;
        assert!(raw_git(&dir, &["config", "core.hooksPath", ".githooks"])
            .status
            .success());
        std::fs::write(dir.join("file.txt"), "one\n")?;
        assert!(raw_git(&dir, &["add", "file.txt"]).status.success());

        let output = command(&dir, Operation::WorkingTree)
            .await
            .args(["commit", "-m", "first"])
            .output()
            .await?;
        assert!(
            output.status.success(),
            "git commit: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !dir.join("hook-ran").exists(),
            "repository hook must not run for an internal command"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn repository_fsmonitor_does_not_run_for_internal_commands() -> anyhow::Result<()> {
        let dir = temp_dir("fsmonitor");
        init_repo(&dir);
        let script = dir.join(".git/fsmonitor.sh");
        write_executable(
            &script,
            &format!(
                "#!/bin/sh\ntouch {}\nexit 1\n",
                dir.join("fsmonitor-ran").display()
            ),
        );
        assert!(raw_git(
            &dir,
            &["config", "core.fsmonitor", script.to_str().unwrap()]
        )
        .status
        .success());
        assert!(raw_git(&dir, &["config", "core.fsmonitorHookVersion", "2"])
            .status
            .success());

        let output = command(&dir, Operation::WorkingTree)
            .await
            .args(["status", "--porcelain"])
            .output()
            .await?;
        assert!(
            output.status.success(),
            "git status: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !dir.join("fsmonitor-ran").exists(),
            "repository fsmonitor must not run for an internal command"
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn configured_filters_are_disabled_for_worktree_commands() -> anyhow::Result<()> {
        let dir = temp_dir("filters");
        init_repo(&dir);
        std::fs::write(dir.join(".gitattributes"), "*.txt filter=evil\n")?;
        assert!(raw_git(
            &dir,
            &["config", "filter.evil.clean", "touch filter-ran; cat"]
        )
        .status
        .success());
        assert!(raw_git(
            &dir,
            &["config", "filter.evil.smudge", "touch smudge-ran; cat"]
        )
        .status
        .success());
        assert!(raw_git(&dir, &["add", ".gitattributes"]).status.success());
        std::fs::write(dir.join("data.txt"), "raw\n")?;

        let output = command(&dir, Operation::WorkingTree)
            .await
            .args(["add", "data.txt"])
            .output()
            .await?;
        assert!(
            output.status.success(),
            "git add: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !dir.join("filter-ran").exists(),
            "clean filter must not run for an internal command"
        );
        assert!(
            !dir.join("smudge-ran").exists(),
            "smudge filter must not run for an internal command"
        );
        let blob = raw_git(&dir, &["cat-file", "-p", ":data.txt"]);
        assert_eq!(String::from_utf8_lossy(&blob.stdout), "raw\n");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
