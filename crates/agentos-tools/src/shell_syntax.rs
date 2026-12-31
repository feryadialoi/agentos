//! What a shell command runs, read with the grammar of Bash.
//!
//! [`crate::command_risk`] and the word rules of [`crate::auto_rules`] cut a
//! command at every `;`, `|` and `(`, also inside quotes. That finds a
//! `git push` anywhere, but it takes the pattern of a `grep` or the words of
//! a report for commands. Here quoted text stays text.

use std::collections::HashMap;

use tree_sitter::{Node, Parser};

use crate::command_risk::{command_and_args, is_flag};

/// How deep `sh -c "sh -c '…'"` is followed.
const MAX_DEPTH: usize = 4;

/// Shells that read commands from their input or behind `-c`.
pub(crate) const SHELLS: [&str; 6] = ["sh", "bash", "zsh", "dash", "ksh", "fish"];

/// Programs that write their input down or pass it on as text.
const TAKES_TEXT: [&str; 5] = ["cat", "tee", "git", "gh", "glab"];

/// One command, as far as its text tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Command {
    /// The name, wrappers before it, and the arguments, without their quotes.
    /// What is only known at run time stands as it was written (`$X`).
    pub words: Vec<String>,
    pub after_pipe: bool,
    /// The command as it was written.
    pub raw: String,
    /// The words of an `rm` that name what the text itself made before it:
    /// `$T` from `mktemp`, or an absolute path. Whether something stood at
    /// that path already is not known here.
    pub made: Vec<String>,
}

/// Words of a command or a script that could put something of the person in
/// the place of a file that the command made.
const SWAPS: [&str; 12] = [
    "mv", "ln", "rsync", "ditto", "mount", "source", "alias", "eval", "move", "rename", "symlink",
    "nameref",
];

/// Variables that the shell sets by itself.
const SET_BY_SHELL: [&str; 7] = [
    "_", "PWD", "OLDPWD", "REPLY", "MAPFILE", "OPTARG", "DIRSTACK",
];

/// A command as the shell would read it.
#[derive(Debug, Default)]
pub(crate) struct Reading {
    pub commands: Vec<Command>,
    /// Scripts that stand in the command.
    pub scripts: Vec<Script>,
    /// A script whose text is only complete at run time.
    pub unknown_script: bool,
    /// The command without its scripts and the text it writes down.
    pub plain: String,
    /// Files that it writes, with their text.
    written: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Script {
    pub language: Language,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    Python,
    JavaScript,
    /// Ruby, Perl or PHP.
    Other,
}

impl Language {
    /// The language that the program `name` runs.
    fn of(name: &str) -> Option<Self> {
        let python = name.strip_prefix("python");
        if python.is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.')) {
            return Some(Self::Python);
        }
        match name {
            "node" => Some(Self::JavaScript),
            "ruby" | "perl" | "php" => Some(Self::Other),
            _ => None,
        }
    }
}

impl Script {
    /// The script without its comments and without the strings that are no
    /// single word, so that text it only writes or looks for is not taken for
    /// its acts. `None` when it cannot be read.
    pub fn code(&self) -> Option<String> {
        let language = match self.language {
            Language::Python => tree_sitter_python::LANGUAGE,
            Language::JavaScript => tree_sitter_javascript::LANGUAGE,
            Language::Other => return None,
        };
        let mut parser = Parser::new();
        parser.set_language(&language.into()).ok()?;
        let tree = parser.parse(&self.text, None)?;
        if tree.root_node().has_error() {
            return None;
        }
        let mut nodes = Vec::new();
        collect(tree.root_node(), &mut nodes);
        let mut code = String::new();
        let mut from = 0;
        for node in nodes {
            let text = &self.text[node.byte_range()];
            let is_text = match node.kind() {
                "comment" | "regex_pattern" => true,
                "string_content" | "string_fragment" => {
                    text.contains(|c: char| c.is_whitespace() || "(){}\"'<>=;,".contains(c))
                }
                _ => false,
            };
            if is_text && node.start_byte() >= from {
                code.push_str(&self.text[from..node.start_byte()]);
                from = node.end_byte();
            }
        }
        code.push_str(&self.text[from..]);
        Some(code)
    }
}

/// Stands in a script for what is only known at run time. In a string it is
/// text like any other, elsewhere the script cannot be read.
const RUN_TIME: &str = "at run time";

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// `None` when the grammar cannot read all of `command`.
pub(crate) fn read(command: &str) -> Option<Reading> {
    let mut reading = Reading::default();
    let inert = read_into(command, 0, &mut reading)?;
    read_what_it_writes_and_runs(&mut reading)?;
    let mut words = command
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .chain(reading.commands.iter().flat_map(|command| {
            let words = command.words.iter();
            words.map(|word| basename(word))
        }));
    let includes = |command: &Command| command.words.first().is_some_and(|word| word == ".");
    if words.any(|word| SWAPS.contains(&word))
        || command.contains("os.replace")
        || reading.commands.iter().any(includes)
    {
        for command in &mut reading.commands {
            command.made.clear();
        }
    }
    // A word stays for each, so that it does not look like `… | python3`.
    let mut from = 0;
    for (start, end) in inert {
        if start < from {
            continue;
        }
        reading.plain.push_str(&command[from..start]);
        reading.plain.push_str("text");
        from = end;
    }
    reading.plain.push_str(&command[from..]);
    Some(reading)
}

/// `cat > a.py <<'E' … E; python3 a.py`: the file is a script of the command.
fn read_what_it_writes_and_runs(reading: &mut Reading) -> Option<()> {
    for (file, text) in std::mem::take(&mut reading.written) {
        // `Some(None)` when a shell runs it, or it runs by itself.
        let runs = reading.commands.iter().find_map(|command| {
            let names: Vec<&str> = command.words.iter().map(|word| basename(word)).collect();
            let at = names.iter().position(|name| *name == file)?;
            let before = &names[..at];
            if let Some(language) = before.iter().find_map(|name| Language::of(name)) {
                return Some(Some(language));
            }
            let shell = before
                .iter()
                .any(|name| SHELLS.contains(name) || matches!(*name, "." | "source"));
            let itself = command_and_args(&command.words).0.as_deref() == Some(&*file);
            (shell || itself).then_some(None)
        });
        let Some(language) = runs else { continue };
        let first = text.lines().next().filter(|line| line.starts_with("#!"));
        let by_first = first.and_then(|line| line.split([' ', '/']).find_map(Language::of));
        match language.or(by_first) {
            Some(language) => reading.scripts.push(Script { language, text }),
            None => {
                read_into(&text, 1, reading)?;
            }
        }
    }
    Some(())
}

/// Adds what `text` runs to `reading`, and returns the parts of `text` that
/// are no shell commands.
fn read_into(text: &str, depth: usize, reading: &mut Reading) -> Option<Vec<(usize, usize)>> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(text, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    let mut nodes = Vec::new();
    collect(tree.root_node(), &mut nodes);
    let mut file = File {
        text,
        variables: HashMap::new(),
        sets: HashMap::new(),
        steady: HashMap::new(),
        made: Vec::new(),
    };
    for node in &nodes {
        file.learn(*node);
    }
    file.learn_made(&nodes);
    let mut inert = Vec::new();
    for node in nodes.iter().filter(|node| node.kind() == "command") {
        file.read_command(*node, depth, reading, &mut inert)?;
    }
    inert.sort_unstable();
    Some(inert)
}

/// Every node below `node`, in the order of the text.
fn collect<'tree>(node: Node<'tree>, found: &mut Vec<Node<'tree>>) {
    // By hand: a long chain of `&&` is a deep tree.
    let mut left = vec![node];
    while let Some(node) = left.pop() {
        found.push(node);
        let mut cursor = node.walk();
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        left.extend(children.into_iter().rev());
    }
}

/// The text of a word, and whether a part of it is only known at run time.
#[derive(Default)]
struct Word {
    text: String,
    /// The same with [`RUN_TIME`] in the places that are not known.
    filled: String,
    unknown: bool,
}

impl Word {
    fn known(text: String) -> Self {
        Self {
            filled: text.clone(),
            text,
            unknown: false,
        }
    }

    fn unknown(raw: &str) -> Self {
        Self {
            text: raw.to_owned(),
            filled: RUN_TIME.to_owned(),
            unknown: true,
        }
    }

    fn push(&mut self, part: &Self) {
        self.text.push_str(&part.text);
        self.filled.push_str(&part.filled);
        self.unknown |= part.unknown;
    }
}

struct File<'text> {
    text: &'text str,
    /// `None` for a variable that the text sets to something unknown, or to
    /// more than one thing.
    variables: HashMap<String, Option<String>>,
    /// How often the text sets each variable.
    sets: HashMap<String, usize>,
    /// Variables that hold one value from a place in the text on, whatever
    /// happens before it.
    steady: HashMap<String, usize>,
    /// Files and folders that the text makes, each with the place from which
    /// it is there.
    made: Vec<(usize, String)>,
}

impl File<'_> {
    fn raw(&self, node: Node<'_>) -> &str {
        &self.text[node.byte_range()]
    }

    /// Finds the files that the text makes, for [`Command::made`].
    fn learn_made(&mut self, nodes: &[Node<'_>]) {
        let changes_meaning = |node: &Node<'_>| match node.kind() {
            // It could be called `mktemp`.
            "function_definition" => true,
            // `declare -n A=B` makes one variable of two.
            "declaration_command" => self.raw(*node).contains(" -"),
            _ => false,
        };
        let sets = |name| self.variables.contains_key(name);
        if nodes.iter().any(changes_meaning) || sets("PATH") || sets("IFS") {
            return;
        }
        let mut made = Vec::new();
        let mut steady = HashMap::new();
        for node in nodes {
            match node.kind() {
                "variable_assignment" if always_runs(*node) => {
                    let name = node.child_by_field_name("name");
                    let name = name.map_or("", |name| self.raw(name));
                    if self.sets.get(name) != Some(&1)
                        || SET_BY_SHELL.contains(&name)
                        || name.starts_with("BASH")
                    {
                        continue;
                    }
                    steady.insert(name.to_owned(), node.end_byte());
                    let value = node.child_by_field_name("value");
                    if value.is_some_and(|value| is_mktemp(self.raw(value))) {
                        made.push((node.end_byte(), format!("${name}")));
                    }
                }
                "file_redirect" => {
                    let Some(to) = node.child_by_field_name("destination") else {
                        continue;
                    };
                    let sign = &self.text[node.start_byte()..to.start_byte()];
                    if sign.contains('>') {
                        made.push((node.end_byte(), self.word(to).text));
                    }
                }
                "command" => {
                    let words = self.words(*node);
                    if matches!(words[..], [ref name, ..] if name == "mkdir" || name == "tee") {
                        let made_here = words.into_iter().skip(1);
                        made.extend(made_here.map(|word| (node.end_byte(), word)));
                    }
                }
                _ => {}
            }
        }
        made.retain(|(_, name)| name.starts_with(['/', '$']));
        self.made = made;
        self.steady = steady;
    }

    /// The words of the `rm` at `node` that name what the text made before.
    fn made_before(&self, node: Node<'_>, words: &[String]) -> Vec<String> {
        let deletes = words
            .first()
            .is_some_and(|word| matches!(basename(word), "rm" | "rmdir" | "unlink"));
        let mut parts = Vec::new();
        collect(node, &mut parts);
        let steady = parts
            .iter()
            .filter(|part| matches!(part.kind(), "simple_expansion" | "expansion"))
            .all(|part| {
                let name = self.raw(*part).trim_start_matches('$');
                let name = name.trim_start_matches('{').trim_end_matches('}');
                let from = self.steady.get(name);
                name.is_empty() || from.is_some_and(|from| *from <= node.start_byte())
            });
        if !deletes || !steady {
            return Vec::new();
        }
        let made = |word: &&String| {
            let plain = word
                .strip_prefix("${")
                .and_then(|name| name.strip_suffix('}'))
                .map_or_else(|| (*word).clone(), |name| format!("${name}"));
            self.made
                .iter()
                .any(|(from, name)| *from <= node.start_byte() && *name == plain)
        };
        words[1..].iter().filter(made).cloned().collect()
    }

    /// Remembers what `node` does to a variable.
    fn learn(&mut self, node: Node<'_>) {
        match node.kind() {
            "variable_assignment" => {
                let Some(name) = node.child_by_field_name("name") else {
                    return;
                };
                let value = match node.child_by_field_name("value") {
                    Some(value) => {
                        let word = self.word(value);
                        let known = !word.unknown
                            || self.is_program_path(&word.text)
                            || is_path_with_pid(&word.text);
                        (known && value.kind() != "array").then_some(word.text)
                    }
                    None => Some(String::new()),
                };
                let adds = self.raw(node)[name.end_byte() - node.start_byte()..].starts_with('+');
                let name = self.raw(name).to_owned();
                self.set(name, value.filter(|_| !adds));
            }
            "for_statement" => {
                if let Some(name) = node.child_by_field_name("variable") {
                    let name = self.raw(name).to_owned();
                    self.set(name, None);
                }
            }
            // `${X:=git}` sets it too.
            "expansion" if self.raw(node).contains('=') => {
                if let Some(name) = node.named_child(0) {
                    let name = self.raw(name).to_owned();
                    self.set(name, None);
                }
            }
            "command" => {
                let words = self.words(node);
                let sets = words.iter().any(|word| {
                    matches!(
                        word.as_str(),
                        "read" | "mapfile" | "readarray" | "printf" | "getopts" | "let"
                    )
                });
                if sets {
                    for word in words {
                        self.set(word, None);
                    }
                }
            }
            _ => {}
        }
    }

    /// `$PWD/target/debug/tool`: the folder is not known, but the program is.
    fn is_program_path(&self, text: &str) -> bool {
        ["PWD", "HOME"].iter().any(|folder| {
            let rest = text
                .strip_prefix('$')
                .and_then(|rest| rest.strip_prefix(folder));
            !self.variables.contains_key(*folder)
                && rest.is_some_and(|rest| {
                    rest.starts_with('/')
                        && rest
                            .chars()
                            .all(|c| c.is_alphanumeric() || "-_./+@".contains(c))
                })
        })
    }

    fn set(&mut self, name: String, value: Option<String>) {
        *self.sets.entry(name.clone()).or_default() += 1;
        let known = self.variables.entry(name).or_insert_with(|| value.clone());
        if *known != value {
            *known = None;
        }
    }

    fn word(&self, node: Node<'_>) -> Word {
        let raw = self.raw(node);
        match node.kind() {
            "raw_string" => Word::known(raw.trim_matches('\'').to_owned()),
            "ansi_c_string" => decoded(raw).map_or_else(|| Word::unknown(raw), Word::known),
            "simple_expansion" | "expansion" => {
                let name = raw.trim_start_matches('$');
                let name = name
                    .strip_prefix('{')
                    .map_or(name, |name| name.trim_end_matches('}'));
                // With another separator the shell cuts a value elsewhere.
                let cuts = self.variables.get("IFS");
                let cuts = cuts.is_some_and(|value| value.as_deref() != Some(""));
                match self.variables.get(name) {
                    Some(Some(value)) if !cuts => Word::known(value.clone()),
                    Some(Some(_)) => Word::unknown(raw),
                    Some(None) => Word::unknown(raw),
                    // `${TOOL:-tool}`, where nothing here sets it.
                    None => match name.split_once(":-") {
                        Some((name, usual))
                            if !self.variables.contains_key(name)
                                && usual
                                    .chars()
                                    .all(|c| c.is_alphanumeric() || "-_./".contains(c)) =>
                        {
                            Word::known(usual.to_owned())
                        }
                        _ => Word::unknown(raw),
                    },
                }
            }
            "command_substitution" | "process_substitution" | "arithmetic_expansion" => {
                Word::unknown(raw)
            }
            kind @ ("string" | "concatenation" | "translated_string" | "command_name"
            | "heredoc_body") => {
                let quoted = matches!(kind, "string" | "heredoc_body");
                let edge = usize::from(kind == "string");
                let mut word = Word::default();
                let mut at = node.start_byte() + edge;
                let end = node.end_byte() - edge;
                let mut cursor = node.walk();
                for child in node.named_children(&mut cursor) {
                    if quoted && matches!(child.kind(), "string_content" | "heredoc_content") {
                        continue;
                    }
                    let between = unescaped(&self.text[at..child.start_byte()], quoted);
                    word.push(&Word::known(between));
                    word.push(&self.word(child));
                    at = child.end_byte();
                }
                word.push(&Word::known(unescaped(&self.text[at..end], quoted)));
                word
            }
            _ => Word::known(unescaped(raw, false)),
        }
    }

    /// The words of a command, a variable without quotes cut at its spaces.
    fn words(&self, command: Node<'_>) -> Vec<String> {
        let mut words = Vec::new();
        let mut cursor = command.walk();
        for child in command.named_children(&mut cursor) {
            match child.kind() {
                "file_redirect" | "herestring_redirect" | "heredoc_redirect" => {}
                "variable_assignment" => words.push(self.raw(child).to_owned()),
                kind => {
                    let word = self.word(child).text;
                    let inner = match kind {
                        "command_name" => child.named_child(0).map_or("", |inner| inner.kind()),
                        kind => kind,
                    };
                    match inner {
                        "simple_expansion" | "expansion" => {
                            words.extend(word.split_whitespace().map(str::to_owned));
                        }
                        _ => words.push(word),
                    }
                }
            }
        }
        words
    }

    fn read_command(
        &self,
        node: Node<'_>,
        depth: usize,
        reading: &mut Reading,
        inert: &mut Vec<(usize, usize)>,
    ) -> Option<()> {
        let mut words = self.words(node);
        if let Some(pattern) = self.search_pattern(node) {
            let text = self.word(pattern).text;
            if let Some(word) = words.iter_mut().skip(1).find(|word| **word == text) {
                "text".clone_into(word);
                inert.push((pattern.start_byte(), pattern.end_byte()));
            }
        }
        let is = |known: &[&str]| words.iter().any(|word| known.contains(&basename(word)));
        let (shell, text) = (is(&SHELLS), is(&TAKES_TEXT));
        let language = words.iter().find_map(|word| Language::of(basename(word)));

        // The code behind `-c` and `-e`.
        let (mut interpreter, mut code_follows) = (false, false);
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            let word = self.word(child);
            let name = basename(&word.text);
            let flag = is_flag(&word.text);
            if code_follows && !flag {
                code_follows = false;
                if shell {
                    read_into(&word.text, depth + 1, reading)?;
                } else if let Some(language) = language {
                    if !word.unknown {
                        inert.push((child.start_byte(), child.end_byte()));
                    }
                    reading.add_script(language, word);
                }
            } else if SHELLS.contains(&name) || Language::of(name).is_some() {
                interpreter = true;
            } else if interpreter && flag && !word.text.starts_with("--") {
                // `bash -ce`, but Python takes what follows the `c` for code.
                let ends = |c| word.text.ends_with(c);
                code_follows |= match language {
                    Some(_) if !shell => ends('c') || ends('e') || ends('p'),
                    _ => word.text.contains('c'),
                };
            }
        }

        // What stands below the command, or behind `<<<`.
        for redirect in self.redirects(node) {
            let mut cursor = redirect.walk();
            let below = redirect.kind() == "heredoc_redirect";
            let body = redirect
                .named_children(&mut cursor)
                .find(|part| !below || part.kind() == "heredoc_body");
            let Some(body) = body else { continue };
            let as_it_is = below
                && redirect
                    .named_child(0)
                    .is_some_and(|mark| self.raw(mark).contains(['\'', '"', '\\']));
            let word = match as_it_is {
                true => Word::known(self.raw(body).to_owned()),
                false => self.word(body),
            };
            if shell {
                read_into(&word.text, depth + 1, reading)?;
                continue;
            }
            // The grammar does not see the commands in these.
            if below && !as_it_is && self.raw(body).contains('`') {
                reading.unknown_script = true;
                continue;
            }
            if !word.unknown && (text || language.is_some()) {
                inert.push((body.start_byte(), body.end_byte()));
            }
            if let Some(language) = language {
                reading.add_script(language, word);
            } else if text && let Some(file) = self.written_by(node, &words) {
                reading.written.push((file, word.text));
            }
        }
        reading.commands.push(Command {
            made: self.made_before(node, &words),
            words,
            after_pipe: after_pipe(node),
            raw: self.raw(node).to_owned(),
        });
        Some(())
    }

    /// What `grep` or `rg` looks for, which is text and no file. `None` when it
    /// is not sure that this is the first word without a dash.
    fn search_pattern<'tree>(&self, command: Node<'tree>) -> Option<Node<'tree>> {
        // Another command could have the name.
        if ["()", "function ", "alias"]
            .iter()
            .any(|sign| self.text.contains(sign))
        {
            return None;
        }
        let mut cursor = command.walk();
        let mut parts = command.named_children(&mut cursor);
        let name = parts.next().filter(|part| part.kind() == "command_name")?;
        if !matches!(self.raw(name), "grep" | "egrep" | "fgrep" | "rg") {
            return None;
        }
        let mut pattern = None;
        for part in parts {
            let word = self.word(part);
            // `-e x` and `-f file` give the pattern in another way.
            let other = word.text.starts_with('-')
                && !word.text.starts_with("--include=")
                && word.text.contains(['e', 'f']);
            if other || word.unknown {
                return None;
            }
            if pattern.is_none()
                && !word.text.starts_with('-')
                && matches!(part.kind(), "string" | "raw_string")
            {
                pattern = Some(part);
            } else if pattern.is_none() && !word.text.starts_with('-') {
                return None;
            }
        }
        pattern
    }

    /// The name of the file that `cat > file` or `tee file` writes.
    fn written_by(&self, command: Node<'_>, words: &[String]) -> Option<String> {
        if let Some(at) = words.iter().position(|word| basename(word) == "tee") {
            let file = words[at + 1..].iter().find(|word| !is_flag(word))?;
            return Some(basename(file).to_owned());
        }
        let statement = command
            .parent()
            .filter(|parent| parent.kind() == "redirected_statement");
        [Some(command), statement]
            .into_iter()
            .flatten()
            .find_map(|node| {
                let mut cursor = node.walk();
                let mut parts = node.named_children(&mut cursor);
                let redirect = parts.find(|part| part.kind() == "file_redirect")?;
                let file = self.word(redirect.child_by_field_name("destination")?);
                Some(basename(&file.text).to_owned())
            })
    }

    /// The texts that `command` gets as its input.
    fn redirects<'tree>(&self, command: Node<'tree>) -> Vec<Node<'tree>> {
        let mut from = vec![command];
        // `python3 - <<'E' 2>&1`: they belong to the whole statement.
        let mut node = command;
        while let Some(parent) = node.parent() {
            match parent.kind() {
                "redirected_statement" => from.push(parent),
                "pipeline" | "list" | "do_group" | "compound_statement" | "subshell"
                | "while_statement" | "for_statement" | "if_statement" => {}
                _ => break,
            }
            node = parent;
        }
        let mut found = Vec::new();
        for node in from {
            let mut cursor = node.walk();
            found.extend(
                node.named_children(&mut cursor).filter(|part| {
                    matches!(part.kind(), "heredoc_redirect" | "herestring_redirect")
                }),
            );
        }
        found
    }
}

impl Reading {
    fn add_script(&mut self, language: Language, word: Word) {
        let script = Script {
            language,
            text: word.filled,
        };
        match word.unknown && script.code().is_none() {
            true => self.unknown_script = true,
            false => self.scripts.push(script),
        }
    }
}

/// Whether the assignment at `node` takes place whenever the text runs, in the
/// shell of the text itself: not behind `&&`, in a loop, or for one command.
fn always_runs(node: Node<'_>) -> bool {
    let start = node.start_byte();
    let mut node = node;
    while let Some(parent) = node.parent() {
        match parent.kind() {
            // With `&` it happens in another shell.
            "program" => return node.next_sibling().is_none_or(|next| next.kind() != "&"),
            "list" | "variable_assignments" if parent.start_byte() == start => node = parent,
            _ => return false,
        }
    }
    false
}

/// `$(mktemp -d)`: its output is always one new name without spaces.
fn is_mktemp(value: &str) -> bool {
    let call = value
        .trim_matches('"')
        .strip_prefix("$(")
        .and_then(|call| call.strip_suffix(')'))
        .unwrap_or_default();
    let mut words = call.split(' ').filter(|word| !word.is_empty());
    words.next() == Some("mktemp")
        && words.all(|word| {
            let flag = matches!(word, "-d" | "-t" | "-dt" | "-p" | "--directory");
            let plain = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
            flag || (!is_flag(word) && word.chars().all(plain))
        })
}

/// `/tmp/list.$$`: the number of the shell is not known, but is one word.
fn is_path_with_pid(text: &str) -> bool {
    text.starts_with('/')
        && text
            .replace("$$", "")
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

/// Whether a pipe feeds `command`, or a group that it stands in.
fn after_pipe(command: Node<'_>) -> bool {
    let mut node = command;
    while let Some(parent) = node.parent() {
        if parent.kind() == "pipeline" {
            // `cat <<'E' | sh`: the grammar puts the rest below the mark.
            let below_mark = parent
                .parent()
                .is_some_and(|above| above.kind() == "heredoc_redirect");
            if below_mark || parent.named_child(0) != Some(node) {
                return true;
            }
        }
        node = parent;
    }
    false
}

/// `text` without the backslashes that the shell drops.
fn unescaped(text: &str, quoted: bool) -> String {
    let mut kept = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            kept.push(c);
            continue;
        }
        match chars.next() {
            Some('\n') => {}
            Some(next) => {
                if quoted && !matches!(next, '$' | '`' | '"' | '\\') {
                    kept.push('\\');
                }
                kept.push(next);
            }
            None => kept.push('\\'),
        }
    }
    kept
}

/// The text of `$'…'`. `None` for an escape that is not known here.
fn decoded(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix("$'")?.strip_suffix('\'')?;
    let mut text = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        let kind = chars.next()?;
        let (base, most, mut digits) = match kind {
            'n' => ('\n', 0, None),
            't' => ('\t', 0, None),
            'r' => ('\r', 0, None),
            'a' => ('\x07', 0, None),
            'b' => ('\x08', 0, None),
            'f' => ('\x0c', 0, None),
            'v' => ('\x0b', 0, None),
            'e' | 'E' => ('\x1b', 0, None),
            '\\' | '\'' | '"' | '?' => (kind, 0, None),
            'x' => (' ', 2, Some((16, String::new()))),
            'u' => (' ', 4, Some((16, String::new()))),
            'U' => (' ', 8, Some((16, String::new()))),
            '0'..='7' => (' ', 2, Some((8, kind.to_string()))),
            _ => return None,
        };
        let Some((radix, digits)) = &mut digits else {
            text.push(base);
            continue;
        };
        for _ in 0..most {
            match chars.peek() {
                Some(c) if c.is_digit(*radix) => digits.push(*c),
                _ => break,
            }
            chars.next();
        }
        text.push(char::from_u32(u32::from_str_radix(digits, *radix).ok()?)?);
    }
    Some(text)
}
