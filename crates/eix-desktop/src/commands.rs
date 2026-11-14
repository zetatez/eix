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
    pub needs_arg: bool,
}

pub const COMMANDS: &[CommandDef] = &[
    CommandDef {
        id: "new",
        label: "New thread",
        hint: "start a thread in a workspace",
        slash: "new",
        needs_arg: false,
    },
    CommandDef {
        id: "sessions",
        label: "Threads",
        hint: "focus the thread sidebar",
        slash: "sessions",
        needs_arg: false,
    },
    CommandDef {
        id: "open",
        label: "Open project",
        hint: "browse folders and start a thread there",
        slash: "open",
        needs_arg: false,
    },
    CommandDef {
        id: "model",
        label: "Model",
        hint: "pin a model for this thread",
        slash: "model",
        needs_arg: false,
    },
    CommandDef {
        id: "mode",
        label: "Mode",
        hint: "chat · plan · build · auto · full",
        slash: "mode",
        needs_arg: false,
    },
    CommandDef {
        id: "interrupt",
        label: "Interrupt policy",
        hint: "always · focused · never",
        slash: "interrupt",
        needs_arg: false,
    },
    CommandDef {
        id: "abort",
        label: "Abort turn",
        hint: "cancel the running turn",
        slash: "abort",
        needs_arg: false,
    },
    CommandDef {
        id: "context",
        label: "Context",
        hint: "token ledger and compaction",
        slash: "context",
        needs_arg: false,
    },
    CommandDef {
        id: "details",
        label: "Thread details",
        hint: "workspace, worktree, todos and origin",
        slash: "details",
        needs_arg: false,
    },
    CommandDef {
        id: "diff",
        label: "Workspace diff",
        hint: "review uncommitted changes in this workspace",
        slash: "diff",
        needs_arg: false,
    },
    CommandDef {
        id: "search",
        label: "Search transcript",
        hint: "filter the conversation by text",
        slash: "search",
        needs_arg: false,
    },
    CommandDef {
        id: "undo",
        label: "Undo last turn",
        hint: "hide the last turn and restore its files",
        slash: "undo",
        needs_arg: false,
    },
    CommandDef {
        id: "redo",
        label: "Redo undo",
        hint: "re-apply a turn hidden by undo",
        slash: "redo",
        needs_arg: false,
    },
    CommandDef {
        id: "fork",
        label: "Fork thread",
        hint: "copy this conversation into a new thread",
        slash: "fork",
        needs_arg: false,
    },
    CommandDef {
        id: "export",
        label: "Export thread",
        hint: "self-contained JSON for thread import",
        slash: "export",
        needs_arg: false,
    },
    CommandDef {
        id: "compact",
        label: "Compact context",
        hint: "summarize old history now",
        slash: "compact",
        needs_arg: false,
    },
    CommandDef {
        id: "clear",
        label: "Clear context",
        hint: "drop everything before now from the prompt",
        slash: "clear",
        needs_arg: false,
    },
    CommandDef {
        id: "rename",
        label: "Rename thread",
        hint: "change the thread name",
        slash: "rename",
        needs_arg: true,
    },
    CommandDef {
        id: "cwd",
        label: "Change directory",
        hint: "move the thread to another workspace",
        slash: "cwd",
        needs_arg: true,
    },
    CommandDef {
        id: "archive",
        label: "Archive / restore",
        hint: "hide this thread from the default list",
        slash: "archive",
        needs_arg: false,
    },
    CommandDef {
        id: "delete",
        label: "Delete thread",
        hint: "permanently remove this thread",
        slash: "delete",
        needs_arg: false,
    },
    CommandDef {
        id: "terminal",
        label: "Terminal panel",
        hint: "run build, test and git commands",
        slash: "terminal",
        needs_arg: false,
    },
    CommandDef {
        id: "worktree",
        label: "Worktree",
        hint: "create or remove a git worktree for this thread",
        slash: "worktree",
        needs_arg: false,
    },
    CommandDef {
        id: "settings",
        label: "Settings",
        hint: "theme, text size, default model and keys",
        slash: "settings",
        needs_arg: false,
    },
    CommandDef {
        id: "theme",
        label: "Toggle theme",
        hint: "dark · light",
        slash: "theme",
        needs_arg: false,
    },
    CommandDef {
        id: "text-larger",
        label: "Conversation text larger",
        hint: "increase transcript font size",
        slash: "larger",
        needs_arg: false,
    },
    CommandDef {
        id: "text-smaller",
        label: "Conversation text smaller",
        hint: "decrease transcript font size",
        slash: "smaller",
        needs_arg: false,
    },
    CommandDef {
        id: "help",
        label: "Help",
        hint: "keys, commands and mouse actions",
        slash: "help",
        needs_arg: false,
    },
    CommandDef {
        id: "quit",
        label: "Quit",
        hint: "close the desktop window",
        slash: "quit",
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
    use super::parse_slash;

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
