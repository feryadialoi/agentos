//! For which calls a hook runs: `matcher` looks at the name of the tool, `if`
//! also at its input.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use super::names;

#[derive(Debug, Clone)]
pub enum Matcher {
    All,
    Names(Vec<String>),
    Pattern(Regex),
}

impl Matcher {
    pub fn read(text: Option<&str>) -> Result<Self, String> {
        let text = text.unwrap_or_default();
        let is_name = |c: char| c.is_ascii_alphanumeric() || "_- ,|".contains(c);
        if text.is_empty() || text == "*" {
            Ok(Self::All)
        } else if text.chars().all(is_name) {
            let names = text.split(['|', ',']).map(|name| name.trim().to_owned());
            Ok(Self::Names(names.collect()))
        } else {
            let read = Regex::new(text);
            let why = |_| format!("the matcher `{text}` cannot be read");
            Ok(Self::Pattern(read.map_err(why)?))
        }
    }

    pub fn takes(&self, names: &[&str]) -> bool {
        match self {
            Self::All => true,
            Self::Names(wanted) => wanted.iter().any(|name| names.contains(&name.as_str())),
            Self::Pattern(pattern) => names.iter().any(|name| pattern.is_match(name)),
        }
    }
}

/// `if`: one permission rule of Claude Code, such as `Bash(git *)`.
#[derive(Debug, Clone)]
pub struct Condition {
    tool: Regex,
    of: Option<Pattern>,
}

#[derive(Debug, Clone)]
enum Pattern {
    Command {
        shape: Regex,
        says_more: bool,
    },
    File(String),
    /// The host of a page, without `www.`.
    Site(Regex),
}

/// `*` stands for anything.
fn wildcard(text: &str) -> Regex {
    let parts: Vec<String> = text.split('*').map(regex::escape).collect();
    Regex::new(&format!("(?s)^{}$", parts.join(".*"))).expect("escaped text is a pattern")
}

impl Condition {
    pub fn read(rule: &str) -> Result<Self, String> {
        let rule = rule.trim();
        let unreadable = || format!("the rule `{rule}` in `if` cannot be read");
        let (tool, of) = match rule.split_once('(') {
            None => (rule, None),
            Some((tool, rest)) => (tool, Some(rest.strip_suffix(')').ok_or_else(unreadable)?)),
        };
        let is_list = of.is_some_and(|of| of.contains(") && ") || of.contains(") || "));
        if tool.is_empty() || tool.contains(char::is_whitespace) || is_list {
            return Err(unreadable());
        }
        let of = match (tool, of.filter(|of| !of.is_empty() && *of != "*")) {
            (_, None) => None,
            ("Bash" | "shell", Some(of)) => Some(Pattern::command(of)),
            ("Edit" | "Write" | "Read" | "Glob" | "Grep", Some(of)) => {
                let of = of.strip_prefix("./").unwrap_or(of);
                glob::Pattern::new(of).map_err(|_| unreadable())?;
                Some(Pattern::File(of.to_owned()))
            }
            ("WebFetch", Some(of)) => {
                let host = of.strip_prefix("domain:").ok_or_else(unreadable)?;
                let host = host.trim().to_ascii_lowercase();
                Some(Pattern::Site(wildcard(
                    host.strip_prefix("www.").unwrap_or(&host),
                )))
            }
            _ => return Err(unreadable()),
        };
        // A rule about edits is one about every change of a file, and one
        // about reading is one about searching.
        let tool = match tool {
            "Edit" => Regex::new("^(Edit|Write)$").expect("a fixed pattern"),
            "Read" => Regex::new("^(Read|Glob|Grep)$").expect("a fixed pattern"),
            tool => wildcard(tool),
        };
        Ok(Self { tool, of })
    }

    /// `input` is the one of Claude Code.
    pub fn takes(&self, names: &[&str], input: &Value, folder: &Path) -> bool {
        if !names.iter().any(|name| self.tool.is_match(name)) {
            return false;
        }
        let text = |field: &str| input[field].as_str();
        match &self.of {
            None => true,
            Some(Pattern::Command { shape, says_more }) => {
                runs(text("command").unwrap_or_default(), shape, *says_more)
            }
            Some(Pattern::File(pattern)) => {
                let path = text("file_path").or(text("path")).unwrap_or(".");
                names_file(pattern, &names::absolute(path, folder), folder)
            }
            Some(Pattern::Site(host)) => {
                agentos_tools::web_fetch::site_of(input).is_some_and(|site| host.is_match(&site))
            }
        }
    }
}

impl Pattern {
    fn command(of: &str) -> Self {
        // An older form: `npm:*`.
        let of = match of.strip_suffix(":*") {
            Some(start) => format!("{start} *"),
            None => of.to_owned(),
        };
        let name = of.strip_suffix(" *").unwrap_or(&of);
        let says_more = name.contains(char::is_whitespace);
        // `git *` is also `git` alone.
        let shape = match of.strip_suffix(" *") {
            Some(start) => {
                let start = wildcard(start).to_string();
                Regex::new(&format!("{}(\\s.*)?$", start.trim_end_matches('$')))
                    .expect("escaped text is a pattern")
            }
            None => wildcard(&of),
        };
        Self::Command { shape, says_more }
    }
}

/// Whether one of the commands in the line `line` has this shape. When that
/// cannot be told, yes: the hook sees the line and can tell.
fn runs(line: &str, shape: &Regex, says_more: bool) -> bool {
    static SET: OnceLock<Regex> = OnceLock::new();
    let set = SET.get_or_init(|| {
        Regex::new(r#"^(?:[A-Za-z_]\w*=(?:'[^']*'|"[^"]*"|[^\s'"])*\s+)+"#).expect("a pattern")
    });
    let Some((commands, computed)) = commands(line) else {
        return true;
    };
    if says_more && computed {
        return true;
    }
    let mut all = commands.iter().map(|command| command.trim());
    all.any(|command| shape.is_match(command) || shape.is_match(&set.replace(command, "")))
}

/// The commands in `line`, also those in `$()` and backticks, and whether a
/// part of it is only known when it runs. `None` when a quote stays open.
fn commands(line: &str) -> Option<(Vec<String>, bool)> {
    let mut found = vec![line.to_owned(), String::new()];
    let (mut single, mut double, mut computed) = (false, false, false);
    // Whether what a bracket or a backtick interrupted was in quotes.
    let (mut brackets, mut backtick) = (Vec::new(), None);
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        let is_end = match c {
            '\'' if !double => {
                single = !single;
                false
            }
            _ if single => false,
            '"' => {
                double = !double;
                false
            }
            '\\' => {
                let current = found.last_mut()?;
                current.push(c);
                current.extend(chars.next());
                continue;
            }
            '`' => {
                computed = true;
                (double, backtick) = match backtick {
                    Some(before) => (before, None),
                    None => (false, Some(double)),
                };
                true
            }
            '$' => {
                computed = true;
                let opens = chars.next_if_eq(&'(').is_some();
                if opens {
                    brackets.push(std::mem::take(&mut double));
                }
                opens
            }
            '(' if !double => {
                brackets.push(false);
                true
            }
            ')' if !double => {
                double = brackets.pop().unwrap_or(false);
                true
            }
            ';' | '|' | '&' | '\n' => !double,
            _ => false,
        };
        match is_end {
            true => found.push(String::new()),
            false => found.last_mut()?.push(c),
        }
    }
    (!single && !double).then_some((found, computed))
}

/// Whether `pattern` names the file `path`: by its name alone, or with a
/// slash by its path from `folder`.
fn names_file(pattern: &str, path: &Path, folder: &Path) -> bool {
    let whole = |pattern: PathBuf| {
        let options = glob::MatchOptions {
            require_literal_separator: true,
            ..glob::MatchOptions::default()
        };
        glob::Pattern::new(&pattern.to_string_lossy())
            .is_ok_and(|pattern| pattern.matches_path_with(path, options))
    };
    let escaped = |folder: &Path| PathBuf::from(glob::Pattern::escape(&folder.to_string_lossy()));
    if let Some(absolute) = pattern.strip_prefix("//") {
        whole(Path::new("/").join(absolute))
    } else if let Some(rest) = pattern.strip_prefix("~/") {
        std::env::var("HOME").is_ok_and(|home| whole(escaped(Path::new(&home)).join(rest)))
    } else if pattern.contains('/') {
        whole(escaped(folder).join(pattern.trim_start_matches('/')))
    } else {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        glob::Pattern::new(pattern).is_ok_and(|pattern| pattern.matches(&name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // spec: hooks.R-005
    #[test]
    fn a_matcher_is_a_list_of_names_or_a_pattern() {
        let takes =
            |matcher: &str, name: &str| Matcher::read(Some(matcher)).unwrap().takes(&[name]);
        assert!(takes("", "Bash") && takes("*", "Bash"));
        assert!(Matcher::read(None).unwrap().takes(&["Bash"]));
        assert!(takes("Edit|Write", "Write") && takes("Edit, Write", "Write"));
        assert!(!takes("Edit", "NotebookEdit"));
        assert!(takes("Edit.*", "NotebookEdit"));
        assert!(takes("mcp__memory__.*", "mcp__memory__add"));
        assert!(!takes("mcp__memory", "mcp__memory__add"));
        assert!(Matcher::read(Some("(")).is_err());
    }

    // spec: hooks.R-021
    #[test]
    fn a_condition_looks_at_every_command() {
        let takes = |rule: &str, command: &str| {
            let rule = Condition::read(rule).unwrap();
            rule.takes(
                &["shell", "Bash"],
                &json!({ "command": command }),
                Path::new("/w"),
            )
        };
        // The table of Claude Code.
        assert!(takes("Bash(git *)", "FOO=bar git push"));
        assert!(takes("Bash(git *)", "npm test && git push"));
        assert!(takes("Bash(rm *)", "echo $(rm -rf /)"));
        assert!(!takes("Bash(rm *)", "echo $(date)"));
        assert!(takes("Bash(git push *)", "echo $(date)"));

        assert!(takes("Bash(rm *)", "echo \"`rm x`\""));
        assert!(takes("Bash(rm *)", "echo \"$(date; rm x) y\""));
        assert!(!takes("Bash(rm *)", "echo \"$(date) ; rm x\""));
        assert!(takes("Bash(git *)", "git"));
        assert!(!takes("Bash(git *)", "gitk"));
        assert!(!takes("Bash(rm *)", "echo 'a; rm x'"));
        assert!(takes("Bash(rm *)", "echo 'open"));
        assert!(takes("Bash(npm:*)", "npm test"));
        assert!(takes("Bash", "anything"));
        assert!(!takes("Edit(*.ts)", "vi a.ts"));
    }

    // spec: hooks.R-021
    #[test]
    fn a_condition_looks_at_the_file() {
        let takes = |rule: &str, name: &str, path: &str| {
            let rule = Condition::read(rule).unwrap();
            rule.takes(&[name], &json!({ "file_path": path }), Path::new("/w"))
        };
        assert!(takes("Edit(*.ts)", "Edit", "/w/src/a.ts"));
        assert!(takes("Edit(*.ts)", "Write", "/w/a.ts"));
        assert!(!takes("Edit(*.ts)", "Edit", "/w/a.rs"));
        assert!(takes("Edit(src/**)", "Edit", "/w/src/x/a.rs"));
        assert!(!takes("Edit(src/**)", "Edit", "/w/web/src/a.rs"));
        assert!(takes("Edit(**/src/**)", "Edit", "/w/web/src/a.rs"));
        assert!(!takes("Read(*.env)", "Edit", "/w/.env"));
        assert!(Condition::read("Edit(*.ts").is_err());
        assert!(Condition::read("WebSearch(x)").is_err());
        assert!(Condition::read("Bash(a) && Bash(b)").is_err());
    }

    // spec: hooks.R-021
    // spec: web-fetch.R-008
    #[test]
    fn a_condition_looks_at_the_host_of_a_page() {
        let takes = |rule: &str, url: &str| {
            let rule = Condition::read(rule).unwrap();
            rule.takes(&["WebFetch"], &json!({ "url": url }), Path::new("/w"))
        };
        assert!(takes("WebFetch(domain:docs.rs)", "https://docs.rs/tokio"));
        assert!(takes("WebFetch(domain:docs.rs)", "https://www.docs.rs/"));
        assert!(takes("WebFetch(domain:*.rs)", "https://docs.rs/"));
        assert!(!takes(
            "WebFetch(domain:docs.rs)",
            "https://docs.rs.evil.com/"
        ));
        assert!(Condition::read("WebFetch(docs.rs)").is_err());
    }
}
