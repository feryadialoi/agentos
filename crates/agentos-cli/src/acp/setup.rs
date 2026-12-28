//! Whether the agent can reach a model, and `agentos acp --setup`, the
//! questions an editor shows in a terminal when it cannot.

use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};

use agentos::config::{ProviderEntry, ProviderKind};
use anyhow::{Context as _, Result};
use serde_json::{Value, json};

use crate::config_resolve::ResolvedConfig;

/// What `auth/status` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignIn {
    /// With this provider.
    Ready(String),
    NotNeeded,
    /// Why no model can answer.
    Missing(String),
}

impl SignIn {
    /// Sends no model request, but can start the `claude` program.
    pub fn check(resolved: &ResolvedConfig) -> Self {
        if let Some(why) = missing(resolved) {
            return Self::Missing(why);
        }
        let Some((name, entry)) = provider_of(resolved) else {
            return Self::Missing("the provider of the chosen model is not set up".into());
        };
        let ready = Self::Ready(name.clone());
        if entry.kind == Some(ProviderKind::ClaudeCode) {
            return match crate::claude_code_check(entry.claude_command()) {
                (true, _) => ready,
                (false, why) => Self::Missing(format!("Claude Code: {why}")),
            };
        }
        match crate::resolve_provider_credential(entry) {
            Ok(None) if entry.api_key.is_none() => Self::NotNeeded,
            _ => ready,
        }
    }

    /// The answer to `auth/status`.
    pub fn status(&self) -> Value {
        match self {
            Self::Ready(provider) => json!({
                "state": "authenticated",
                "accounts": [{ "label": provider, "active": true }],
            }),
            Self::NotNeeded => json!({ "state": "not_required" }),
            Self::Missing(_) => json!({ "state": "unauthenticated" }),
        }
    }
}

fn provider_of(resolved: &ResolvedConfig) -> Option<(&String, &ProviderEntry)> {
    let name = resolved.model.as_deref()?.split('/').next()?;
    resolved.providers.get_key_value(name).or_else(|| {
        let mut all = resolved.providers.iter();
        all.next().filter(|_| resolved.providers.len() == 1)
    })
}

/// What the configuration lacks before any model can answer.
pub fn missing(resolved: &ResolvedConfig) -> Option<String> {
    if resolved.providers.is_empty() {
        return Some("no model provider is set up; run `agentos acp --setup` in a terminal".into());
    }
    if resolved.model.is_none() {
        return Some(
            "no model is chosen; set \"model\": \"<provider>/<model>\" in agentos.jsonc".into(),
        );
    }
    let (_, entry) = provider_of(resolved)?;
    if entry.api_key.is_some() {
        return None;
    }
    crate::resolve_provider_credential(entry)
        .err()
        .map(|env| format!("the environment variable {env} with the API key is not set"))
}

struct Choice {
    name: &'static str,
    shown: &'static str,
    kind: &'static str,
}

const CHOICES: [Choice; 4] = [
    Choice {
        name: "claude",
        shown: "Claude plan (Pro, Max or Team), through the claude program",
        kind: "claude-code",
    },
    Choice {
        name: "anthropic",
        shown: "Anthropic API key",
        kind: "anthropic",
    },
    Choice {
        name: "openai",
        shown: "OpenAI API key",
        kind: "openai",
    },
    Choice {
        name: "custom",
        shown: "Another service with an OpenAI-compatible API (OpenRouter, Ollama, ...)",
        kind: "openai-compatible",
    },
];

/// Asks for a provider and a model and writes them for every project.
pub async fn run() -> Result<()> {
    let resolved = ResolvedConfig::resolve(None, None, None, false, false)
        .map_err(|error| anyhow::anyhow!(error))?;
    let file = agentos::Config::user_file().context(
        "there is no user configuration: HOME is not set or AGENTOS_USER_CONFIG is empty",
    )?;
    if !resolved.providers.is_empty() || file.exists() {
        // Written by a person, with their comments: not to be rewritten.
        return match SignIn::check(&resolved) {
            SignIn::Missing(why) => Err(anyhow::anyhow!(
                "{why}\nThe configuration is in {}.",
                files(&resolved.workspace, &file)
            )),
            _ => {
                println!(
                    "AgentOS is set up: it answers with {}.\nThe configuration is in {}.",
                    resolved.model.as_deref().unwrap_or_default(),
                    files(&resolved.workspace, &file)
                );
                Ok(())
            }
        };
    }

    println!("AgentOS needs a model. Where should the answers come from?\n");
    for (number, choice) in CHOICES.iter().enumerate() {
        println!("  {}. {}", number + 1, choice.shown);
    }
    println!();
    let choice = loop {
        let number = ask("Number: ")?.parse::<usize>().unwrap_or_default();
        match number.checked_sub(1).and_then(|at| CHOICES.get(at)) {
            Some(choice) => break choice,
            None => println!("Please type a number from 1 to {}.", CHOICES.len()),
        }
    };
    let mut provider = json!({ "type": choice.kind });
    match choice.kind {
        "claude-code" => {
            let command = agentos_provider::claude_code::DEFAULT_COMMAND;
            let (ready, status) = crate::claude_code_check(command);
            println!("Claude Code: {status}");
            anyhow::ensure!(ready, "sign in there first, then run this again");
        }
        "openai-compatible" => {
            let url = ask("Address of the API (for example http://localhost:11434/v1): ")?;
            anyhow::ensure!(
                url.starts_with("http://") || url.starts_with("https://"),
                "an address starts with http:// or https://"
            );
            provider["baseURL"] = json!(url);
            let key = ask_hidden("API key (empty if it needs none, not shown): ")?;
            if !key.is_empty() {
                provider["apiKey"] = json!(key);
            }
        }
        _ => {
            let key = ask_hidden("API key (not shown while you type): ")?;
            anyhow::ensure!(!key.is_empty(), "no key was given");
            provider["apiKey"] = json!(key);
        }
    }
    let model = choose_model(choice.name, &provider).await?;
    write(&file, choice.name, provider, &model)?;
    println!(
        "\nDone: AgentOS answers with {}/{model}.\nThe configuration is in {}.",
        choice.name,
        file.display()
    );
    Ok(())
}

fn files(workspace: &Path, user: &Path) -> String {
    let loaded = agentos::Config::loaded_files(workspace);
    let names: Vec<String> = loaded.iter().map(|f| f.display().to_string()).collect();
    if names.is_empty() {
        user.display().to_string()
    } else {
        names.join(" and ")
    }
}

/// Lists the models, which also shows that the key works.
async fn choose_model(name: &str, provider: &Value) -> Result<String> {
    let entry: ProviderEntry = serde_json::from_value(provider.clone())?;
    let made = agentos::config::construct_provider(name, &entry)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let models = match made.list_models().await {
        Ok(models) => models,
        Err(agentos_core::provider::ProviderError::Auth(why)) => {
            anyhow::bail!("the service did not accept the key: {why}")
        }
        Err(error) => {
            println!("The models could not be listed ({error}).");
            Vec::new()
        }
    };
    if models.is_empty() {
        let model = ask("Model: ")?;
        anyhow::ensure!(!model.is_empty(), "no model was given");
        return Ok(model);
    }
    println!();
    for (number, model) in models.iter().enumerate() {
        println!("  {}. {model}", number + 1);
    }
    println!();
    loop {
        let said = ask("Model (number or name): ")?;
        let by_number = said.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
        if let Some(model) = by_number.and_then(|at| models.get(at)) {
            return Ok(model.clone());
        }
        if models.contains(&said) {
            return Ok(said);
        }
        println!("{said:?} is not in the list.");
    }
}

fn write(file: &PathBuf, name: &str, provider: Value, model: &str) -> Result<()> {
    let folder = file.parent().context("the configuration has no folder")?;
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    let mut providers = serde_json::Map::new();
    providers.insert(name.to_owned(), provider);
    let config = json!({ "model": format!("{name}/{model}"), "providers": providers });
    let text = format!(
        "// AgentOS configuration for every project (comments are allowed).\n{}\n",
        serde_json::to_string_pretty(&config)?
    );
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // It can hold a key.
        options.mode(0o600);
    }
    options
        .open(file)
        .and_then(|mut out| out.write_all(text.as_bytes()))
        .with_context(|| format!("writing {}", file.display()))
}

fn ask(question: &str) -> Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line)?;
    anyhow::ensure!(read > 0, "nothing was answered");
    Ok(line.trim().to_owned())
}

fn ask_hidden(question: &str) -> Result<String> {
    let _hidden = Hidden::new();
    ask(question)
}

/// Keeps typed text off the screen until it is dropped.
struct Hidden(bool);

impl Hidden {
    fn new() -> Self {
        Self(cfg!(unix) && std::io::stdin().is_terminal() && echo("-echo"))
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        if self.0 {
            echo("echo");
            println!();
        }
    }
}

fn echo(mode: &str) -> bool {
    std::process::Command::new("stty")
        .arg(mode)
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: acp-server.R-025
    #[test]
    fn the_written_configuration_loads_and_only_its_owner_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agentos.jsonc");
        let provider = json!({ "type": "anthropic", "apiKey": "k" });
        write(&file, "anthropic", provider.clone(), "m").unwrap();
        let resolved =
            ResolvedConfig::resolve(Some(dir.path().into()), None, None, false, false).unwrap();
        assert_eq!(
            resolved.providers["anthropic"].api_key.as_deref(),
            Some("k")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(
            write(&file, "anthropic", provider, "m").is_err(),
            "never replaced"
        );
    }
}
