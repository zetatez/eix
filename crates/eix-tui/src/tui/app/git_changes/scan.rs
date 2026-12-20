use super::*;

/// Scan the repository's uncommitted changes, its branch position and whether
/// the checkout is a linked worktree.
pub(super) fn scan_changes(cwd: &Path) -> ScanOutput {
    let Some(status) = git_capture(
        cwd,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=all",
        ],
    ) else {
        return ScanOutput {
            changes: Vec::new(),
            truncated: false,
            branch: BranchInfo::default(),
            worktree: None,
            branches: Vec::new(),
            worktrees: Vec::new(),
            submodules: Vec::new(),
            remote_branches: Vec::new(),
            tags: Vec::new(),
            commits: Vec::new(),
            reflog: Vec::new(),
            stashes: Vec::new(),
        };
    };
    let branch = parse_branch_header(&status);
    let mut changes = parse_status_v2(&status);
    let truncated = changes.len() > MAX_FILES;
    changes.truncate(MAX_FILES);
    changes.sort_by(|a, b| a.stage.cmp(&b.stage).then_with(|| a.path.cmp(&b.path)));
    if changes.iter().any(|change| change.stage == Stage::Unstaged) {
        if let Some(text) = git_capture(cwd, &["diff", "--numstat", "-z", "--no-renames"]) {
            attach_counts(&mut changes, Stage::Unstaged, &parse_numstat(&text));
        }
    }
    if changes.iter().any(|change| change.stage == Stage::Staged) {
        if let Some(text) = git_capture(
            cwd,
            &["diff", "--cached", "--numstat", "-z", "--no-renames"],
        ) {
            attach_counts(&mut changes, Stage::Staged, &parse_numstat(&text));
        }
    }
    ScanOutput {
        changes,
        truncated,
        branch,
        worktree: linked_worktree(cwd),
        branches: scan_branches(cwd),
        worktrees: scan_worktrees(cwd),
        submodules: scan_submodules(cwd),
        remote_branches: scan_remote_branches(cwd),
        tags: scan_tags(cwd),
        commits: scan_commits(cwd),
        reflog: scan_reflog(cwd),
        stashes: scan_stashes(cwd),
    }
}

/// Local branches with their upstream position, current branch first.
pub(super) fn scan_branches(cwd: &Path) -> Vec<BranchRow> {
    let Some(text) = git_capture(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(HEAD)\t%(upstream:short)\t%(upstream:track)",
            "refs/heads",
        ],
    ) else {
        return Vec::new();
    };
    let mut rows: Vec<BranchRow> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let name = fields.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let current = fields.next().is_some_and(|head| head.trim() == "*");
            let upstream = fields.next().map(str::trim).filter(|up| !up.is_empty());
            let track = fields.next().unwrap_or_default();
            let (ahead, behind) = parse_track(track);
            Some(BranchRow {
                name: name.to_string(),
                current,
                upstream: upstream.map(str::to_string),
                ahead,
                behind,
            })
        })
        .collect();
    // The checked-out branch leads; the rest keep git's name order.
    rows.sort_by_key(|row| !row.current);
    rows
}

/// Parse `%(upstream:track)`: `[ahead 2, behind 1]`, `[gone]`, or empty.
pub(super) fn parse_track(track: &str) -> (u32, u32) {
    let mut ahead = 0;
    let mut behind = 0;
    for part in track.trim_matches(['[', ']']).split(',') {
        let part = part.trim();
        if let Some(count) = part.strip_prefix("ahead ") {
            ahead = count.parse().unwrap_or(0);
        } else if let Some(count) = part.strip_prefix("behind ") {
            behind = count.parse().unwrap_or(0);
        }
    }
    (ahead, behind)
}

/// Clamped cursor step for the flat panels.
pub(super) fn step_index(index: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (index as isize + delta).clamp(0, len as isize - 1) as usize
}

/// The last few commits on HEAD: hash, subject, author and relative date.
pub(super) fn scan_commits(cwd: &Path) -> Vec<CommitRow> {
    // One `rev-list` decides the colour of every row: without an upstream the
    // set is empty and every commit reads as unpushed.
    let unpushed: HashSet<String> = git_capture(cwd, &["rev-list", "@{u}..HEAD"])
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    let Some(text) = git_capture(
        cwd,
        &[
            // `--graph` draws the lanes; the leading separator keeps them in
            // one field so the rest parses as before.
            "log",
            "--graph",
            "-n",
            &COMMIT_LIMIT.to_string(),
            // `%D` carries the refs pointing at the commit, so a row can show
            // which branch or tag it belongs to without another `git` run.
            "--format=%x1f%H%x1f%h%x1f%s%x1f%an%x1f%ar%x1f%D",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            // A lane continuation carries no commit and so has no separator.
            let (graph, rest) = line.split_once('\u{1f}')?;
            let mut fields = rest.split('\u{1f}');
            let hash = fields.next()?.to_string();
            let short = fields.next()?.to_string();
            let subject = fields.next()?.to_string();
            let author = fields.next().unwrap_or_default().to_string();
            let date = fields.next().unwrap_or_default().to_string();
            // `%D` is `HEAD -> main, tag: v1`; lazygit draws the names alone.
            let refs = fields
                .next()
                .unwrap_or_default()
                .split(", ")
                .map(|name| name.trim().strip_prefix("HEAD -> ").unwrap_or(name.trim()))
                .map(|name| name.strip_prefix("tag: ").unwrap_or(name))
                .filter(|name| !name.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let pushed = !unpushed.contains(&hash);
            (!hash.is_empty()).then_some(CommitRow {
                hash,
                short,
                subject,
                author,
                date,
                pushed,
                refs,
                graph: graph.trim().to_string(),
            })
        })
        .collect()
}

/// `git stash list`, newest first.
pub(super) fn scan_stashes(cwd: &Path) -> Vec<StashRow> {
    let Some(text) = git_capture(cwd, &["stash", "list", "--format=%gd%x1f%gs"]) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (reference, message) = line.split_once('\u{1f}')?;
            Some(StashRow {
                reference: reference.to_string(),
                message: message
                    .strip_prefix("On ")
                    .and_then(|rest| rest.split_once(": "))
                    .map(|(_, message)| message.to_string())
                    .unwrap_or_else(|| message.to_string()),
            })
        })
        .collect()
}

/// `git worktree list --porcelain`, main worktree first.
pub(super) fn scan_worktrees(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(cwd, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    // A worktree is usually on its own `eix/<slug>` branch, which has no
    // upstream, so measuring against the base branch is what actually tells the
    // reader how far the checkout has got.
    let base = base_branch(cwd);
    let here = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut rows = Vec::new();
    for block in text.split("\n\n") {
        let mut path = None;
        let mut head = String::new();
        let mut branch = None;
        let mut bare = false;
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("worktree ") {
                path = Some(rest.to_string());
            } else if let Some(rest) = line.strip_prefix("HEAD ") {
                head = rest.chars().take(7).collect();
            } else if let Some(rest) = line.strip_prefix("branch ") {
                branch = Some(rest.trim_start_matches("refs/heads/").to_string());
            } else if line == "bare" {
                bare = true;
            }
        }
        let Some(path) = path else { continue };
        let current = std::fs::canonicalize(&path)
            .map(|resolved| resolved == here)
            .unwrap_or(false);
        let name = path.rsplit('/').next().unwrap_or(&path).to_string();
        let label = branch.clone().unwrap_or_else(|| {
            if bare {
                "bare".into()
            } else {
                format!("detached {head}")
            }
        });
        // Whether the checkout can be removed without losing work, and how far
        // it sits from the base branch, are the two things a cursor on this row
        // is usually asking. Reading them here saves a trip into the checkout.
        let state = worktree_state(Path::new(&path), base.as_deref());
        let track = match &state {
            Some((_, ahead, behind)) if *ahead > 0 || *behind > 0 => {
                let mut parts = Vec::new();
                if *ahead > 0 {
                    parts.push(format!("↑{ahead}"));
                }
                if *behind > 0 {
                    parts.push(format!("↓{behind}"));
                }
                format!(
                    " vs {} {}",
                    base.as_deref().unwrap_or("base"),
                    parts.join(" ")
                )
            }
            _ => String::new(),
        };
        let work = match &state {
            Some((true, _, _)) => " · dirty",
            Some((false, _, _)) => " · clean",
            // No git, a bare entry, or a checkout git refused to read.
            None => "",
        };
        rows.push(LineRow {
            key: path.clone(),
            text: format!(
                "{}{name}  {label}{track}{work}",
                if current { "* " } else { "  " }
            ),
            detail: block.to_string(),
        });
    }
    rows
}

/// `(dirty, ahead, behind)` for one checkout against `base`, or `None` when git
/// cannot read it (a bare worktree, a removed directory, a checkout we lack
/// permission for).
///
/// `ahead` counts the commits this checkout has that `base` does not, so a
/// non-zero value means the worktree holds unmerged work; `behind` counts the
/// other direction.
pub(super) fn worktree_state(path: &Path, base: Option<&str>) -> Option<(bool, u32, u32)> {
    let output = std::process::Command::new("git")
        .args(["status", "--porcelain=v2"])
        .current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    // Every line `--porcelain=v2` prints without `--branch` is a change.
    let dirty = text.lines().any(|line| !line.trim().is_empty());
    let (ahead, behind) = base
        .map(|base| count_against_base(path, base))
        .unwrap_or((0, 0));
    Some((dirty, ahead, behind))
}

/// `git rev-list --left-right --count <base>...HEAD`: the left number is how many
/// commits `base` has that HEAD does not (behind), the right is the reverse
/// (ahead).
pub(super) fn count_against_base(worktree: &Path, base: &str) -> (u32, u32) {
    let Some(text) = git_capture(
        worktree,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{base}...HEAD"),
        ],
    ) else {
        return (0, 0);
    };
    let mut parts = text.split_whitespace();
    let behind = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let ahead = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    (ahead, behind)
}

/// The branch a worktree is measured against: `main`, else `master`, else none.
pub(super) fn base_branch(cwd: &Path) -> Option<String> {
    ["main", "master"].into_iter().find_map(|name| {
        git_capture(
            cwd,
            &["rev-parse", "--verify", &format!("refs/heads/{name}")],
        )
        .map(|_| name.to_string())
    })
}

/// `git submodule status --recursive`: one line per submodule.
pub(super) fn scan_submodules(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(cwd, &["submodule", "status", "--recursive"]) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let state = line.chars().next()?;
            let rest = line[state.len_utf8()..].trim();
            let (hash, tail) = rest.split_once(' ')?;
            let (path, describe) = match tail.split_once(' ') {
                Some((path, describe)) => {
                    (path, Some(describe.trim_matches(['(', ')']).to_string()))
                }
                None => (tail, None),
            };
            let glyph = match state {
                '+' => "+",
                '-' => "−",
                'U' => "!",
                _ => " ",
            };
            Some(LineRow {
                key: path.to_string(),
                text: format!(
                    "{glyph} {path}  {}",
                    describe
                        .clone()
                        .unwrap_or_else(|| hash[..7.min(hash.len())].to_string())
                ),
                detail: line.to_string(),
            })
        })
        .collect()
}

/// Remote-tracking branches, without the `origin/HEAD` aliases.
pub(super) fn scan_remote_branches(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(subject)",
            "refs/remotes",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (name, subject) = line.split_once('\t')?;
            if name.ends_with("/HEAD") {
                return None;
            }
            Some(LineRow {
                key: name.to_string(),
                text: name.to_string(),
                detail: subject.to_string(),
            })
        })
        .collect()
}

/// Tags, newest first.
pub(super) fn scan_tags(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(
        cwd,
        &[
            "for-each-ref",
            "--sort=-creatordate",
            "--format=%(refname:short)\t%(subject)",
            "refs/tags",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (name, subject) = line.split_once('\t')?;
            Some(LineRow {
                key: name.to_string(),
                text: name.to_string(),
                detail: subject.to_string(),
            })
        })
        .collect()
}

/// `HEAD` reflog, newest first: moving, resetting and rebasing all show up here.
pub(super) fn scan_reflog(cwd: &Path) -> Vec<LineRow> {
    let Some(text) = git_capture(
        cwd,
        &[
            "reflog",
            "-n",
            &COMMIT_LIMIT.to_string(),
            "--format=%H%x1f%h%x1f%gs",
        ],
    ) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\u{1f}');
            let hash = fields.next()?.to_string();
            let short = fields.next()?.to_string();
            let subject = fields.next().unwrap_or_default().to_string();
            (!hash.is_empty()).then_some(LineRow {
                key: hash,
                text: format!("{short} {subject}"),
                detail: subject,
            })
        })
        .collect()
}

/// Read the `# branch.*` header records of `git status --branch`. They arrive
/// `\0`-separated like every other record, so the whole payload is split.
pub(super) fn parse_branch_header(text: &str) -> BranchInfo {
    let mut info = BranchInfo::default();
    for record in text.split('\0') {
        let Some(rest) = record.strip_prefix("# branch.") else {
            continue;
        };
        let (key, value) = rest.split_once(' ').unwrap_or((rest, ""));
        match key {
            // `(detached)` is what git reports for a detached HEAD.
            "head" => info.head = Some(value.to_string()),
            "upstream" => info.upstream = Some(value.to_string()),
            "ab" => {
                // `+2 -1`: commits ahead, commits behind.
                let mut parts = value.split(' ');
                if let Some(ahead) = parts.next().and_then(|part| part.strip_prefix('+')) {
                    info.ahead = ahead.parse().unwrap_or(0);
                }
                if let Some(behind) = parts.next().and_then(|part| part.strip_prefix('-')) {
                    info.behind = behind.parse().unwrap_or(0);
                }
            }
            _ => {}
        }
    }
    info
}

/// Name of the linked worktree this checkout is, or `None` for the main one.
/// `--git-dir` differs from `--git-common-dir` only inside a linked worktree,
/// where it ends in `<common>/worktrees/<name>`.
///
/// The name, not the branch: the title already shows the branch, and two
/// worktrees on the same branch are exactly the case worth telling apart.
pub(super) fn linked_worktree(cwd: &Path) -> Option<String> {
    let text = git_capture(
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    )?;
    let mut lines = text.lines();
    let git_dir = lines.next()?;
    let common_dir = lines.next()?;
    if git_dir == common_dir {
        return None;
    }
    let name = git_dir.trim_end_matches('/').rsplit('/').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// The text handed to `git commit -m`: the subject, then the description as a
/// second paragraph. No subject means nothing to commit; an empty body adds no
/// blank paragraph.
pub(super) fn join_commit_message(summary: &str, body: &str) -> Option<String> {
    let summary = summary.trim();
    if summary.is_empty() {
        return None;
    }
    let body = body.trim();
    Some(if body.is_empty() {
        summary.to_string()
    } else {
        format!("{summary}\n\n{body}")
    })
}

/// Merge the three stages of a conflicted file, keeping both sides in file order
/// (`git merge-file --union`), and return the merged bytes.
///
/// The stages go through temp files rather than `--object-id`, which only exists
/// from git 2.43; every git that can produce a conflict can write these files.
pub(super) fn union_merge(cwd: &Path, path: &str) -> Result<Vec<u8>, String> {
    let mut stages = Vec::new();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    for stage in [2u8, 1, 3] {
        let output = std::process::Command::new("git")
            .args(["cat-file", "blob", &format!(":{stage}:{path}")])
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|err| err.to_string())?;
        if !output.status.success() {
            return Err(format!("stage {stage} of {path} is missing"));
        }
        let file =
            std::env::temp_dir().join(format!("eix-merge-{}-{stamp}-{stage}", std::process::id()));
        std::fs::write(&file, &output.stdout).map_err(|err| err.to_string())?;
        stages.push(file);
    }
    let merged = std::process::Command::new("git")
        .args(["merge-file", "--union", "--stdout"])
        .args(&stages)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output();
    for file in &stages {
        let _ = std::fs::remove_file(file);
    }
    let merged = merged.map_err(|err| err.to_string())?;
    // `merge-file` reports the conflict count as its exit code; `--union`
    // settles every conflict, so anything above 1 is a real failure.
    if merged.status.code().unwrap_or(1) > 1 {
        return Err(String::from_utf8_lossy(&merged.stderr).trim().to_string());
    }
    Ok(merged.stdout)
}

pub(super) fn git_capture(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Rebuild `hash` with a new message, keeping its tree and parent, and return
/// the new commit. The caller replays the commits above it onto this one.
pub(super) fn rewrite_commit_message(cwd: &Path, hash: &str, message: &str) -> Option<String> {
    let tree = git_capture(cwd, &["rev-parse", &format!("{hash}^{{tree}}")])?;
    let mut args = vec!["commit-tree".to_string(), tree.trim().to_string()];
    if let Some(parent) = git_capture(cwd, &["rev-parse", "--verify", &format!("{hash}^")]) {
        args.push("-p".into());
        args.push(parent.trim().to_string());
    }
    args.push("-F".into());
    args.push("-".into());
    let field = |field: &str| {
        git_capture(cwd, &["log", "-1", &format!("--format=%{field}"), hash])
            .unwrap_or_default()
            .trim_end()
            .to_string()
    };
    let author = field("an");
    let email = field("ae");
    let date = field("aI");
    let output = std::process::Command::new("git")
        .args(&args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", &author)
        .env("GIT_AUTHOR_EMAIL", &email)
        .env("GIT_AUTHOR_DATE", &date)
        // A repository without a configured identity would reject the new
        // commit; reuse the author for the committer, as squashing does.
        .env("GIT_COMMITTER_NAME", &author)
        .env("GIT_COMMITTER_EMAIL", &email)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .take()
                .ok_or_else(|| std::io::Error::other("no stdin"))?
                .write_all(message.as_bytes())?;
            child.wait_with_output()
        })
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The todo of the rebase that is running, when one is. Both the merge and the
/// apply backend are asked, since `rebase --root` may pick either.
pub(super) fn rebase_todo_path(cwd: &Path) -> Option<std::path::PathBuf> {
    for name in [
        "rebase-merge/git-rebase-todo",
        "rebase-apply/git-rebase-todo",
    ] {
        let relative = git_capture(cwd, &["rev-parse", "--git-path", name])?;
        let path = cwd.join(relative.trim());
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// Parse `git status --porcelain=v2 -z`. Each record is NUL-terminated; a
/// rename record is followed by one more record holding its source path.
pub(super) fn parse_status_v2(text: &str) -> Vec<FileChange> {
    let mut changes = Vec::new();
    let mut records = text.split('\0').filter(|record| !record.is_empty());
    while let Some(record) = records.next() {
        match record.chars().next() {
            Some('1') => {
                // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>
                let fields: Vec<&str> = record.splitn(9, ' ').collect();
                let (Some(xy), Some(path)) = (fields.get(1), fields.get(8)) else {
                    continue;
                };
                push_stages(&mut changes, xy, path, None);
            }
            Some('2') => {
                // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>
                let fields: Vec<&str> = record.splitn(10, ' ').collect();
                let (Some(xy), Some(path)) = (fields.get(1), fields.get(9)) else {
                    continue;
                };
                // The source path arrives as its own NUL-terminated record.
                let orig = records.next().map(str::to_string);
                push_stages(&mut changes, xy, path, orig);
            }
            Some('u') => {
                // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>
                let fields: Vec<&str> = record.splitn(11, ' ').collect();
                if let Some(path) = fields.get(10) {
                    changes.push(FileChange::new(
                        (*path).to_string(),
                        None,
                        Stage::Unstaged,
                        'U',
                    ));
                }
            }
            Some('?') => {
                let fields: Vec<&str> = record.splitn(2, ' ').collect();
                if let Some(path) = fields.get(1) {
                    changes.push(FileChange::new(
                        (*path).to_string(),
                        None,
                        Stage::Untracked,
                        '?',
                    ));
                }
            }
            // `!` marks ignored files, which `--untracked-files=all` can still
            // list; branch headers start with `#`. Neither is a change.
            _ => {}
        }
    }
    changes
}

/// Push the staged and worktree halves of an `XY` pair. A file changed on both
/// sides shows up in both groups, the way lazygit presents it.
pub(super) fn push_stages(
    changes: &mut Vec<FileChange>,
    xy: &str,
    path: &str,
    orig: Option<String>,
) {
    let mut letters = xy.chars();
    let index = letters.next().unwrap_or('.');
    let worktree = letters.next().unwrap_or('.');
    if index != '.' && index != '?' {
        changes.push(FileChange::new(
            path.to_string(),
            orig.clone(),
            Stage::Staged,
            status_letter(index),
        ));
    }
    if worktree != '.' && worktree != '?' {
        changes.push(FileChange::new(
            path.to_string(),
            orig,
            Stage::Unstaged,
            status_letter(worktree),
        ));
    }
}

pub(super) fn status_letter(letter: char) -> char {
    match letter {
        'M' | 'A' | 'D' | 'R' | 'C' | 'T' | 'U' => letter,
        _ => '?',
    }
}

/// Parse `git diff --numstat -z`. Binary files report `-` instead of a count,
/// which is why the result is optional per path.
pub(super) fn parse_numstat(text: &str) -> HashMap<String, (u32, u32)> {
    let mut map = HashMap::new();
    for record in text.split('\0').filter(|record| !record.is_empty()) {
        let mut parts = record.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(added), Ok(removed)) = (added.parse::<u32>(), removed.parse::<u32>()) else {
            continue;
        };
        map.insert(path.to_string(), (added, removed));
    }
    map
}

pub(super) fn attach_counts(
    changes: &mut [FileChange],
    stage: Stage,
    counts: &HashMap<String, (u32, u32)>,
) {
    for change in changes.iter_mut().filter(|change| change.stage == stage) {
        if let Some((added, removed)) = counts.get(&change.path) {
            change.added = *added;
            change.removed = *removed;
            change.counted = true;
        }
    }
}

/// The text shown for one file: its diff in the right stage, or the whole file
/// when it is untracked (git has nothing to diff against).
pub(super) fn diff_text(cwd: &Path, change: &FileChange) -> String {
    if change.stage == Stage::Untracked {
        return untracked_text(cwd, &change.path);
    }
    match run_diff(cwd, change.stage, &change.path) {
        Some(text) if !text.is_empty() => text,
        Some(_) => "no textual changes (the file may be binary)".into(),
        None => "git diff failed".into(),
    }
}

/// Every changed file under one directory, as a single diff. Tracked changes
/// come from one `git diff` over the directory; untracked files have no diff,
/// so their contents are listed the same way a single untracked file is.
pub(super) fn directory_diff_text(
    cwd: &Path,
    path: &str,
    stage: Stage,
    changes: &[FileChange],
) -> String {
    if stage != Stage::Untracked {
        return match run_diff(cwd, stage, path) {
            Some(text) if !text.is_empty() => text,
            Some(_) => "no textual changes in this directory".into(),
            None => "git diff failed".into(),
        };
    }
    let prefix = format!("{path}/");
    let mut parts = Vec::new();
    for change in changes
        .iter()
        .filter(|change| change.stage == stage && change.path.starts_with(&prefix))
    {
        parts.push(format!(
            "{}{} {}\n{}",
            glyphs::file_header(),
            change.code,
            change.path,
            untracked_text(cwd, &change.path)
        ));
    }
    if parts.is_empty() {
        "no files in this directory".into()
    } else {
        parts.join("\n\n")
    }
}

/// Run `git diff` for one path in one stage and return its stdout, or `None`
/// when git fails.
pub(super) fn run_diff(cwd: &Path, stage: Stage, path: &str) -> Option<String> {
    let mut args = vec!["diff"];
    if stage == Stage::Staged {
        args.push("--cached");
    }
    args.push("--");
    args.push(path);
    let output = std::process::Command::new("git")
        .args(&args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let output = output.ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string(),
    )
}

/// An untracked file has no diff; show its contents as additions instead.
pub(super) fn untracked_text(cwd: &Path, path: &str) -> String {
    let full = cwd.join(path);
    if full.is_dir() {
        return "untracked directory".into();
    }
    match std::fs::read(&full) {
        Ok(bytes) => {
            let bytes = &bytes[..bytes.len().min(MAX_UNTRACKED_BYTES as usize)];
            if bytes.contains(&0) {
                return "binary file".into();
            }
            let text = String::from_utf8_lossy(bytes);
            text.lines()
                .map(|line| format!("+{line}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        Err(error) => format!("cannot read file: {error}"),
    }
}
