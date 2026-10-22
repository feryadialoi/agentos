//! The single slash-command registry consumed by composer completion,
//! the command palette, and argument validation.
//!
//! CLI and TUI both read from this one table so definitions can never
//! diverge.

/// One slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// Slash name without the leading `/`.
    pub name: &'static str,
    /// One-line description shown in the palette.
    pub description: &'static str,
    /// Argument hint (`None` when the command takes no arguments).
    pub args: Option<&'static str>,
    /// Whether the command exits the TUI.
    pub exits: bool,
}

/// All interactive commands, in palette order.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "model",
        description: "Open the model picker, or select `provider/model` directly",
        args: Some("[provider/model]"),
        exits: false,
    },
    CommandSpec {
        name: "theme",
        description: "Change the terminal theme",
        args: Some("[theme-name]"),
        exits: false,
    },
    CommandSpec {
        name: "session",
        description: "Show the current session id, or open the picker",
        args: Some("[pick]"),
        exits: false,
    },
    CommandSpec {
        name: "new",
        description: "Start a fresh session",
        args: None,
        exits: false,
    },
    CommandSpec {
        name: "resume",
        description: "Resume a previous session (opens the picker)",
        args: None,
        exits: false,
    },
    CommandSpec {
        name: "clear",
        description: "Clear the conversation view",
        args: None,
        exits: false,
    },
    CommandSpec {
        name: "help",
        description: "Show available commands and shortcuts",
        args: None,
        exits: false,
    },
    CommandSpec {
        name: "tools",
        description: "List the agent's registered tools",
        args: None,
        exits: false,
    },
    CommandSpec {
        name: "agents",
        description: "Inspect the multi-agent hierarchy (opens the agent panel)",
        args: None,
        exits: false,
    },
    CommandSpec {
        name: "status",
        description: "Show workspace, model, permissions and session status",
        args: None,
        exits: false,
    },
    CommandSpec {
        name: "repl",
        description: "Fall back to the classic text REPL after exit",
        args: None,
        exits: false,
    },
    CommandSpec {
        name: "exit",
        description: "Quit AgentOS",
        args: None,
        exits: true,
    },
];

impl CommandSpec {
    /// Renders the palette label, e.g. `/model [provider/model]`.
    pub fn full_display(&self) -> String {
        match self.args {
            Some(args) => format!("/{} {}", self.name, args),
            None => format!("/{}", self.name),
        }
    }
}

/// Validates `<name> <args>` for a typed command; returns a user-facing
/// error message when the shape is wrong.
pub fn validate_command(name: &str, args: &str) -> Result<(), String> {
    let _ = args;
    let Some(spec) = COMMANDS.iter().find(|c| c.name == name) else {
        return Err(format!("unknown command /{name}; type / for suggestions"));
    };
    let has_args = !args.trim().is_empty();
    match spec.args {
        None if has_args => Err(format!("/{name} takes no arguments")),
        _ => Ok(()),
    }
}

/// Fuzzy subsequence match used by pickers and completion.
///
/// A `None` result filters the candidate out; `Some(score)` ranks above
/// zero with bonuses for: word starts, consecutive runs and matches
/// anchored at the beginning. Lower is better? No — **higher is better**.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    let query_lower = query.to_lowercase();
    let candidate_lower = candidate.to_lowercase();
    let q: Vec<char> = query_lower.chars().collect();
    if q.is_empty() {
        return Some(0);
    }
    let c: Vec<char> = candidate_lower.chars().collect();
    let mut score: i64 = 0;
    let mut q_idx = 0usize;
    let mut last_hit: Option<usize> = None;
    let mut consecutive: i64 = 0;
    let mut start_anchor: i64 = 0;
    for (i, ch) in c.iter().enumerate() {
        if q_idx >= q.len() {
            break;
        }
        if *ch == q[q_idx] {
            score += 1 + consecutive;
            consecutive += 1;
            let at_word_start = i == 0
                || !c[i - 1].is_alphanumeric()
                || (c[i - 1].is_uppercase() && !ch.is_uppercase());
            if at_word_start {
                score += 2;
                if i == 0 {
                    start_anchor = 1;
                }
            }
            if last_hit.is_some_and(|last| i == last + 1) {
                score += 3;
            }
            last_hit = Some(i);
            q_idx += 1;
        } else {
            consecutive = 0;
        }
    }
    if q_idx < q.len() {
        return None;
    }
    let len_penalty = (c.len() as i64 - q.len() as i64) / 8;
    Some(score + start_anchor * 4 - len_penalty)
}

/// Extracts the command name + arguments from raw composer input.
/// Returns `None` when the input is not a command.
pub fn parse_command(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('/') {
        return None;
    }
    let body = &trimmed[1..];
    let (name, rest) = match body.find(char::is_whitespace) {
        Some(idx) => (&body[..idx], body[idx..].trim().to_owned()),
        None => (body, String::new()),
    };
    Some((name.trim().to_lowercase(), rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(
            parse_command("/model"),
            Some(("model".to_owned(), String::new()))
        );
        assert_eq!(
            parse_command("/model opencode/glm-5"),
            Some(("model".to_owned(), "opencode/glm-5".to_owned()))
        );
        assert_eq!(parse_command("hello there"), None);
    }

    #[test]
    fn validates_known_commands() {
        assert!(validate_command("model", "").is_ok());
        assert!(validate_command("model", "x/y").is_ok());
        assert!(validate_command("clear", "unexpected").is_err());
        assert!(validate_command("nope", "").is_err());
    }

    #[test]
    fn fuzzy_prefers_prefix_hits() {
        assert!(fuzzy_score("mo", "model") > fuzzy_score("mo", "resume"));
        assert!(fuzzy_score("mo", "model").is_some());
    }

    #[test]
    fn fuzzy_filters_non_matches() {
        assert_eq!(fuzzy_score("xyz", "model"), None);
        assert_eq!(fuzzy_score("", "anything"), Some(0));
        assert!(fuzzy_score("md", "model").is_some());
    }

    #[test]
    fn command_displays() {
        assert_eq!(COMMANDS[0].full_display(), "/model [provider/model]");
    }
}
