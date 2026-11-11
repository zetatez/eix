//! How the git-changes window opens a file: user-configured, per-pattern
//! commands.
//!
//! Each rule pairs a glob with an argv template. Rules are tried in the order
//! they were declared and the first match wins; a rule without a pattern is the
//! `default`, used when nothing else matches. Nothing here ever invokes a
//! shell: the template is split into argv here and every placeholder becomes
//! part of one argument, so a path with spaces, quotes or `;` stays a single
//! argument.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// One `[[git_changes.open]]` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRule {
    /// Label shown in the status line. Defaults to the pattern, or `default`.
    pub name: Option<String>,
    /// Glob matched against the path. `None` makes this the default rule.
    pub pattern: Option<String>,
    /// Program and arguments. Placeholders: `{file}`, `{dir}`, `{line}`,
    /// `{name}`.
    pub command: String,
}

impl OpenRule {
    /// Label for diagnostics and the status line.
    pub fn label(&self) -> String {
        match (&self.name, &self.pattern) {
            (Some(name), _) => name.clone(),
            (None, Some(pattern)) => pattern.clone(),
            (None, None) => "default".to_string(),
        }
    }
}

/// A resolved rule: what to run, and the label to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedCommand {
    pub name: String,
    /// Program followed by its arguments. Never a shell string.
    pub argv: Vec<String>,
}

/// Placeholders a template may use. Anything else is a config error, so a typo
/// cannot silently pass a literal `{flie}` to the editor.
const PLACEHOLDERS: [&str; 4] = ["{file}", "{dir}", "{line}", "{name}"];

/// Programs that would reintroduce a shell around the path. A rule naming one
/// is refused at load instead of being spawned.
const SHELLS: [&str; 5] = ["sh", "bash", "zsh", "dash", "cmd"];

/// Validate one rule. The error names the rule so the user can find it.
pub fn validate_rule(index: usize, rule: &OpenRule) -> Result<(), String> {
    let label = format!("git_changes.open[{index}] ({})", rule.label());
    if rule.command.trim().is_empty() {
        return Err(format!("{label}: command is empty"));
    }
    let argv = split_template(&rule.command).map_err(|err| format!("{label}: {err}"))?;
    let program = argv.first().map(String::as_str).unwrap_or("");
    if program.is_empty() {
        return Err(format!("{label}: command names no program"));
    }
    let bare = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if SHELLS.contains(&bare) {
        return Err(format!(
            "{label}: runs through {program:?}; write the program directly so the path cannot be re-split by a shell"
        ));
    }
    // Every brace group must be one of the known placeholders.
    for element in &argv {
        let mut rest = element.as_str();
        while let Some(start) = rest.find('{') {
            let Some(len) = rest[start..].find('}') else {
                return Err(format!("{label}: unclosed placeholder in {element:?}"));
            };
            let token = &rest[start..start + len + 1];
            if !PLACEHOLDERS.contains(&token) {
                return Err(format!(
                    "{label}: unknown placeholder {token} (known: {})",
                    PLACEHOLDERS.join(", ")
                ));
            }
            rest = &rest[start + len + 1..];
        }
    }
    if let Some(pattern) = rule.pattern.as_deref() {
        if pattern.trim().is_empty() {
            return Err(format!("{label}: pattern is empty"));
        }
        // Character classes are not supported; accepting them silently would
        // turn `*.[ch]` into a rule that matches nothing.
        if pattern.contains('[') || pattern.contains(']') {
            return Err(format!(
                "{label}: pattern {pattern:?} uses a character class, which is not supported (use `*` and `?`)"
            ));
        }
    }
    Ok(())
}

/// Validate every rule, in declaration order, so the first bad one is named.
pub fn validate_rules(rules: &[OpenRule]) -> Result<(), String> {
    for (index, rule) in rules.iter().enumerate() {
        validate_rule(index, rule)?;
    }
    Ok(())
}

/// Split a template into argv without a shell.
///
/// Whitespace separates arguments; single and double quotes group; a backslash
/// escapes the next character. An unbalanced quote is an error rather than a
/// silent guess.
pub fn split_template(template: &str) -> Result<Vec<String>, String> {
    let mut argv = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), '\\') => match chars.next() {
                Some(next) => current.push(next),
                None => return Err("template ends with a lone backslash".into()),
            },
            (Some(_), c) => current.push(c),
            (None, '"') | (None, '\'') => {
                quote = Some(ch);
                started = true;
            }
            (None, '\\') => match chars.next() {
                Some(next) => {
                    current.push(next);
                    started = true;
                }
                None => return Err("template ends with a lone backslash".into()),
            },
            (None, c) if c.is_whitespace() => {
                if started {
                    argv.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, c) => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("template has an unclosed quote".into());
    }
    if started {
        argv.push(current);
    }
    Ok(argv)
}

/// Whether `rule` claims this path.
///
/// A pattern with a `/` is a glob over the relative path (and the absolute one).
/// A pattern without one is matched against the file name, so `*.rs` means what
/// a reader expects. A pattern with no `*`/`?` is an extension: `rs` and `.rs`
/// both claim `src/lib.rs`.
fn rule_matches(pattern: &str, relative: &str, absolute: &str) -> bool {
    let name = Path::new(relative)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(relative);
    if !pattern.contains('/') {
        let glob = pattern.contains('*') || pattern.contains('?');
        if glob {
            return crate::config::glob_match(pattern, name);
        }
        // A plain word means the file itself (`Makefile`) or, when nothing is
        // named that, the extension (`rs` / `.rs` for `src/lib.rs`).
        if pattern.eq_ignore_ascii_case(name) {
            return true;
        }
        let extension = pattern.trim_start_matches('.');
        return Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension));
    }
    crate::config::glob_match(pattern, relative) || crate::config::glob_match(pattern, absolute)
}

/// Substitute the placeholders in one argv element. The element stays a single
/// argument, whatever the path contains.
fn substitute(element: &str, file: &str, dir: &str, line: Option<u32>, name: &str) -> String {
    let line = line
        .map(|line| line.to_string())
        .unwrap_or_else(|| "1".into());
    element
        .replace("{file}", file)
        .replace("{dir}", dir)
        .replace("{line}", &line)
        .replace("{name}", name)
}

/// Resolve the command for one path.
///
/// `relative` is the path as the view lists it (used for matching and `{file}`
/// so the editor's working directory still makes sense), `absolute` is what
/// `{dir}` and the fallback match use.
pub fn resolve(
    rules: &[OpenRule],
    relative: &str,
    absolute: &Path,
    line: Option<u32>,
) -> Result<OpenedCommand, String> {
    let absolute = absolute.to_string_lossy().into_owned();
    let chosen = rules
        .iter()
        .filter(|rule| rule.pattern.is_some())
        .find(|rule| {
            rule.pattern
                .as_deref()
                .is_some_and(|pattern| rule_matches(pattern, relative, &absolute))
        })
        .or_else(|| rules.iter().find(|rule| rule.pattern.is_none()));
    match chosen {
        Some(rule) => build(rule, relative, &absolute, line),
        // Nothing configured: `$VISUAL`, then `$EDITOR`, then `xdg-open`.
        None => match fallback_rule(
            std::env::var("VISUAL").ok().as_deref(),
            std::env::var("EDITOR").ok().as_deref(),
        ) {
            Some(rule) => build(&rule, relative, &absolute, line),
            None => Err("no opener configured and no $VISUAL/$EDITOR set".into()),
        },
    }
}

/// Whether any pattern rule claims this path. A directory is only a target when
/// a rule explicitly names it, so a fold row is not silently handed to a file
/// opener that cannot show a tree.
pub fn any_rule_matches(rules: &[OpenRule], relative: &str, absolute: &Path) -> bool {
    let absolute = absolute.to_string_lossy().into_owned();
    rules.iter().any(|rule| {
        rule.pattern
            .as_deref()
            .is_some_and(|pattern| rule_matches(pattern, relative, &absolute))
    })
}

fn build(
    rule: &OpenRule,
    relative: &str,
    absolute: &str,
    line: Option<u32>,
) -> Result<OpenedCommand, String> {
    let element_file = relative;
    let dir = Path::new(absolute)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = Path::new(relative)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(relative);
    let argv: Vec<String> = split_template(&rule.command)?
        .into_iter()
        .map(|element| substitute(&element, element_file, &dir, line, name))
        .collect();
    if argv.first().is_none_or(String::is_empty) {
        return Err(format!("{}: command names no program", rule.label()));
    }
    Ok(OpenedCommand {
        name: rule.label(),
        argv,
    })
}

/// The built-in fallback, kept pure so tests do not depend on the environment.
/// A `$VISUAL`/`$EDITOR` value may carry arguments, so it is split like a
/// template and `{file}` is appended when the value does not mention it.
pub fn fallback_rule(visual: Option<&str>, editor: Option<&str>) -> Option<OpenRule> {
    for (value, name) in [(visual, "VISUAL"), (editor, "EDITOR")] {
        let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
            continue;
        };
        let command = if value.contains("{file}") {
            value.to_string()
        } else {
            format!("{value} {{file}}")
        };
        return Some(OpenRule {
            name: Some(name.to_string()),
            pattern: None,
            command,
        });
    }
    Some(OpenRule {
        name: Some("xdg-open".into()),
        pattern: None,
        command: "xdg-open {file}".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, command: &str) -> OpenRule {
        OpenRule {
            name: None,
            pattern: Some(pattern.into()),
            command: command.into(),
        }
    }

    fn default_rule(command: &str) -> OpenRule {
        OpenRule {
            name: None,
            pattern: None,
            command: command.into(),
        }
    }

    #[test]
    fn rules_keep_declaration_order_and_resolve_by_pattern() {
        let rules = vec![
            rule("*.rs", "code --goto {file}:{line}"),
            rule("*.md", "obsidian {file}"),
            rule("Makefile", "code {file}"),
            default_rule("xdg-open {file}"),
        ];
        let resolve_name = |relative: &str| {
            resolve(
                &rules,
                relative,
                Path::new("/w").join(relative).as_path(),
                None,
            )
            .map(|cmd| (cmd.name, cmd.argv))
        };

        // `.rs` and `.md` hit their own rule.
        let (name, argv) = resolve_name("src/lib.rs").unwrap();
        assert_eq!(name, "*.rs");
        assert_eq!(argv, ["code", "--goto", "src/lib.rs:1"]);
        assert_eq!(resolve_name("docs/x.md").unwrap().0, "*.md");
        // A declaration without a slash is matched against the file name.
        assert_eq!(resolve_name("Makefile").unwrap().0, "Makefile");
        // An extensionless file that matches no pattern falls to `default`.
        let (name, argv) = resolve_name("LICENSE").unwrap();
        assert_eq!(name, "default");
        assert_eq!(argv, ["xdg-open", "LICENSE"]);
        // A bare extension is accepted too.
        let by_extension = vec![rule(".toml", "taplo {file}")];
        assert_eq!(
            resolve(
                &by_extension,
                "Cargo.toml",
                Path::new("/w/Cargo.toml"),
                None
            )
            .unwrap()
            .name,
            ".toml"
        );
    }

    #[test]
    fn a_path_with_spaces_quotes_and_a_semicolon_stays_one_argument() {
        let rules = vec![rule("*", "code {file}")];
        let hostile = "src/a b'c\";rm -rf x.rs";
        let command = resolve(
            &rules,
            hostile,
            Path::new("/w").join(hostile).as_path(),
            Some(7),
        )
        .expect("resolved");
        assert_eq!(command.argv.len(), 2, "{:?}", command.argv);
        assert_eq!(
            command.argv[1], hostile,
            "the path is one untouched argument"
        );
    }

    #[test]
    fn every_placeholder_expands_and_line_is_optional() {
        let rules = vec![rule(
            "*.rs",
            "tool --file {file} --dir {dir} --line {line} --name {name}",
        )];
        let argv = resolve(&rules, "src/x.rs", Path::new("/w/src/x.rs"), Some(42))
            .unwrap()
            .argv;
        assert_eq!(
            argv,
            ["tool", "--file", "src/x.rs", "--dir", "/w/src", "--line", "42", "--name", "x.rs"]
        );
        // Without a known line the rule still works, and `{line}` opens at the
        // top of the file rather than producing `file:`.
        let argv = resolve(&rules, "src/x.rs", Path::new("/w/src/x.rs"), None)
            .unwrap()
            .argv;
        assert_eq!(argv[6], "1");
        // A template that never mentions `{line}` is unaffected by its absence.
        let plain = vec![rule("*.rs", "code {file}")];
        assert_eq!(
            resolve(&plain, "src/x.rs", Path::new("/w/src/x.rs"), None)
                .unwrap()
                .argv,
            ["code", "src/x.rs"]
        );
    }

    #[test]
    fn the_builtin_fallback_prefers_visual_then_editor_then_xdg_open() {
        let visual = fallback_rule(Some("nvim -f"), Some("vi")).unwrap();
        assert_eq!(visual.command, "nvim -f {file}");
        assert_eq!(visual.name.as_deref(), Some("VISUAL"));

        let editor = fallback_rule(None, Some("ed")).unwrap();
        assert_eq!(editor.command, "ed {file}");
        assert_eq!(editor.name.as_deref(), Some("EDITOR"));

        // An empty value counts as unset.
        let empty = fallback_rule(Some("  "), Some("vi")).unwrap();
        assert_eq!(empty.name.as_deref(), Some("EDITOR"));

        let xdg = fallback_rule(None, None).unwrap();
        assert_eq!(xdg.command, "xdg-open {file}");
    }

    #[test]
    fn validation_names_the_offending_rule() {
        let unknown = vec![OpenRule {
            name: Some("code".into()),
            pattern: Some("*.rs".into()),
            command: "code {flie}".into(),
        }];
        let err = validate_rules(&unknown).unwrap_err();
        assert!(err.contains("git_changes.open[0]"), "{err}");
        assert!(err.contains("code"), "{err}");
        assert!(err.contains("{flie}"), "{err}");

        let malformed = vec![rule("*.[ch]", "code {file}")];
        let err = validate_rules(&malformed).unwrap_err();
        assert!(err.contains("character class"), "{err}");

        assert!(
            validate_rules(&[rule("*.rs", "  ")]).is_err(),
            "empty command"
        );
        let shell = validate_rules(&[rule("*.rs", "sh -c 'code {file}'")]).unwrap_err();
        assert!(shell.contains("shell"), "{shell}");
        assert!(
            validate_rules(&[rule("*.rs", "code \"{file}")]).is_err(),
            "quote"
        );
    }
}
