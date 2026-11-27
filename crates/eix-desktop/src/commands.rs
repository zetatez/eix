//! The single command table shared by the `Ctrl+P` palette and slash menu.
//!
//! Keeping one table is what makes the desktop feel like the TUI: every action
//! is reachable by name, the same way `/help` lists it.

#[derive(Debug, Clone, Copy)]
pub struct CommandDef {
    pub id: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    pub slash: &'static str,
    /// How to run it without the palette: a chord when one is bound, else the
    /// slash form. The palette prints this on every row.
    pub keys: &'static str,
    pub needs_arg: bool,
}

pub const COMMANDS: &[CommandDef] = &[
    CommandDef {
        id: "new",
        label: "New thread",
        hint: "start a thread in a workspace",
        slash: "new",
        keys: "Ctrl+N",
        needs_arg: false,
    },
    CommandDef {
        id: "sessions",
        label: "Threads",
        hint: "focus the thread sidebar",
        slash: "sessions",
        keys: "Ctrl+B",
        needs_arg: false,
    },
    CommandDef {
        id: "open",
        label: "Open project",
        hint: "browse folders and start a thread there",
        slash: "open",
        keys: "/open",
        needs_arg: false,
    },
    CommandDef {
        id: "model",
        label: "Model",
        hint: "pin a model for this thread",
        slash: "model",
        keys: "Ctrl+/",
        needs_arg: false,
    },
    CommandDef {
        id: "mode",
        label: "Mode",
        hint: "chat · plan · build · auto · full",
        slash: "mode",
        keys: "/mode",
        needs_arg: false,
    },
    CommandDef {
        id: "interrupt",
        label: "Interrupt policy",
        hint: "always · focused · never",
        slash: "interrupt",
        keys: "/interrupt",
        needs_arg: false,
    },
    CommandDef {
        id: "abort",
        label: "Abort turn",
        hint: "cancel the running turn",
        slash: "abort",
        keys: "Ctrl+.",
        needs_arg: false,
    },
    CommandDef {
        id: "context",
        label: "Context",
        hint: "token ledger and compaction",
        slash: "context",
        keys: "/context",
        needs_arg: false,
    },
    CommandDef {
        id: "details",
        label: "Thread details",
        hint: "workspace, worktree, todos and origin",
        slash: "details",
        keys: "Ctrl+I",
        needs_arg: false,
    },
    CommandDef {
        id: "diff",
        label: "Workspace diff",
        hint: "review uncommitted changes in this workspace",
        slash: "diff",
        keys: "/diff",
        needs_arg: false,
    },
    CommandDef {
        id: "search",
        label: "Search transcript",
        hint: "filter the conversation by text",
        slash: "search",
        keys: "Ctrl+F",
        needs_arg: false,
    },
    CommandDef {
        id: "undo",
        label: "Undo last turn",
        hint: "hide the last turn and restore its files",
        slash: "undo",
        keys: "/undo",
        needs_arg: false,
    },
    CommandDef {
        id: "redo",
        label: "Redo undo",
        hint: "re-apply a turn hidden by undo",
        slash: "redo",
        keys: "/redo",
        needs_arg: false,
    },
    CommandDef {
        id: "fork",
        label: "Fork thread",
        hint: "copy this conversation into a new thread",
        slash: "fork",
        keys: "/fork",
        needs_arg: false,
    },
    CommandDef {
        id: "export",
        label: "Export thread",
        hint: "self-contained JSON for thread import",
        slash: "export",
        keys: "/export",
        needs_arg: false,
    },
    CommandDef {
        id: "compact",
        label: "Compact context",
        hint: "summarize old history now",
        slash: "compact",
        keys: "/compact",
        needs_arg: false,
    },
    CommandDef {
        id: "clear",
        label: "Clear context",
        hint: "drop everything before now from the prompt",
        slash: "clear",
        keys: "/clear",
        needs_arg: false,
    },
    CommandDef {
        id: "rename",
        label: "Rename thread",
        hint: "change the thread name",
        slash: "rename",
        keys: "/rename",
        needs_arg: true,
    },
    CommandDef {
        id: "cwd",
        label: "Change directory",
        hint: "move the thread to another workspace",
        slash: "cwd",
        keys: "/cwd",
        needs_arg: true,
    },
    CommandDef {
        id: "archive",
        label: "Archive / restore",
        hint: "hide this thread from the default list",
        slash: "archive",
        keys: "/archive",
        needs_arg: false,
    },
    CommandDef {
        id: "delete",
        label: "Delete thread",
        hint: "permanently remove this thread",
        slash: "delete",
        keys: "/delete",
        needs_arg: false,
    },
    CommandDef {
        id: "terminal",
        label: "Terminal panel",
        hint: "run build, test and git commands",
        slash: "terminal",
        keys: "Ctrl+`",
        needs_arg: false,
    },
    CommandDef {
        id: "worktree",
        label: "Worktree",
        hint: "create or remove a git worktree for this thread",
        slash: "worktree",
        keys: "/worktree",
        needs_arg: false,
    },
    CommandDef {
        id: "settings",
        label: "Settings",
        hint: "theme, text size, default model and keys",
        slash: "settings",
        keys: "Ctrl+,",
        needs_arg: false,
    },
    CommandDef {
        id: "theme",
        label: "Toggle theme",
        hint: "dark · light",
        slash: "theme",
        keys: "/theme",
        needs_arg: false,
    },
    CommandDef {
        id: "text-larger",
        label: "Conversation text larger",
        hint: "increase transcript font size",
        slash: "larger",
        keys: "/larger",
        needs_arg: false,
    },
    CommandDef {
        id: "text-smaller",
        label: "Conversation text smaller",
        hint: "decrease transcript font size",
        slash: "smaller",
        keys: "/smaller",
        needs_arg: false,
    },
    CommandDef {
        id: "help",
        label: "Help",
        hint: "keys, commands and mouse actions",
        slash: "help",
        keys: "F1",
        needs_arg: false,
    },
    CommandDef {
        id: "quit",
        label: "Quit",
        hint: "close the desktop window",
        slash: "quit",
        keys: "/quit",
        needs_arg: false,
    },
];

pub fn filtered(query: &str) -> Vec<&'static CommandDef> {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return COMMANDS.iter().collect();
    }
    COMMANDS
        .iter()
        .filter(|command| {
            command.label.to_ascii_lowercase().contains(&query)
                || command.slash.contains(&query)
                || command.hint.to_ascii_lowercase().contains(&query)
        })
        .collect()
}

/// Parse a slash line into a known command id and its argument text.
pub fn parse_slash(text: &str) -> Option<(&'static str, &str)> {
    let rest = text.trim_start().strip_prefix('/')?;
    let (name, argument) = match rest.split_once(char::is_whitespace) {
        Some((name, argument)) => (name, argument.trim()),
        None => (rest, ""),
    };
    // Match on the typed slash name too: a few aliases (`/larger`, `/smaller`)
    // differ from their command id, and matching only the id silently sent them
    // as prompts.
    COMMANDS
        .iter()
        .find(|command| command.id == name || command.slash == name)
        .map(|command| (command.id, argument))
}

#[cfg(test)]
mod tests {
    use super::{filtered, parse_slash, COMMANDS};

    /// Every row the palette draws names how to run it, so the palette can be
    /// the only entry point without hiding how an action is reachable.
    #[test]
    fn every_command_names_its_shortcut() {
        assert_eq!(COMMANDS.len(), 29, "the table grew or shrank");
        for command in COMMANDS {
            assert!(
                !command.keys.trim().is_empty(),
                "{} has no shortcut",
                command.id
            );
        }
    }

    /// Typing a prefix filters without dropping anything from the table: the
    /// filtered set is always a subset, and an empty query is all of it.
    #[test]
    fn a_prefix_filters_without_dropping_commands() {
        assert_eq!(filtered("").len(), COMMANDS.len());
        let matches = filtered("mod");
        assert!(!matches.is_empty(), "`mod` must match Model and Mode");
        assert!(
            matches
                .iter()
                .all(|command| COMMANDS.iter().any(|c| c.id == command.id)),
            "every match comes from the table"
        );
        assert!(matches.len() < COMMANDS.len(), "a prefix narrows the list");
        // Ids are unique, so a filter can never duplicate a row.
        let mut ids: Vec<&str> = matches.iter().map(|command| command.id).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), before);
    }

    #[test]
    fn slash_aliases_resolve_to_their_ids() {
        // `/larger` and `/smaller` are typed names whose ids differ.
        assert_eq!(parse_slash("/larger"), Some(("text-larger", "")));
        assert_eq!(parse_slash("/smaller"), Some(("text-smaller", "")));
        assert_eq!(parse_slash("/model gpt-4o"), Some(("model", "gpt-4o")));
        assert_eq!(parse_slash("plain text"), None);
        assert_eq!(parse_slash("/nope"), None);
    }
}
