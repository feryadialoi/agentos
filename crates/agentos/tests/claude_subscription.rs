//! The `claude-code` provider type in a configuration, and conversations that
//! move between it and other providers. The program is a small shell script.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agentos::config::{Config, ProviderEntry, ProviderKind, construct_provider};
use agentos::prelude::*;
use agentos::session::SessionStore;
use agentos::session::memory::MemoryStore;
use agentos_core::model::ModelRequest;
use agentos_core::provider::ModelStream;

/// A `claude` that keeps what it was told in `told` and answers with `answer`.
fn program(dir: &Path, answer: &str) -> PathBuf {
    let path = dir.join("claude");
    let events = [
        r#"{"type":"message_start","message":{"usage":{"input_tokens":1}}}"#.to_owned(),
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#
            .to_owned(),
        format!(
            r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{answer}"}}}}"#
        ),
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#
            .to_owned(),
        r#"{"type":"message_stop"}"#.to_owned(),
    ]
    .map(|event| format!("echo '{{\"type\":\"stream_event\",\"event\":{event}}}'\n"))
    .concat();
    let told = dir.join("told");
    // One message is one line. More could come, so it does not read to the end.
    let script = format!("#!/bin/sh\nhead -n 1 > '{}'\n{events}", told.display());
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn entry(command: &Path) -> ProviderEntry {
    ProviderEntry {
        kind: Some(ProviderKind::ClaudeCode),
        command: Some(command.display().to_string()),
        ..ProviderEntry::default()
    }
}

/// Another vendor's model: reads the note once, then answers. Keeps every
/// request it got.
#[derive(Default)]
struct Other(Mutex<Vec<ModelRequest>>);

#[async_trait::async_trait]
impl Provider for Other {
    fn name(&self) -> &str {
        "other"
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let first = {
            let mut requests = self.0.lock().unwrap();
            requests.push(request.clone());
            requests.len() == 1
        };
        let turn = if first {
            MockTurn::ToolUses(vec![(
                "read_file".into(),
                serde_json::json!({ "path": "note.txt" }),
            )])
        } else {
            MockTurn::Text("noted".into())
        };
        MockProvider::new(vec![turn]).complete_stream(request).await
    }
}

fn agent(
    workspace: &Path,
    store: Arc<dyn SessionStore>,
    name: &str,
    provider: Arc<dyn Provider>,
) -> Agent {
    Agent::builder()
        .workspace(workspace)
        .with_default_tools()
        .with_session_store(store)
        .with_named_provider(name, provider)
        .model(format!("{name}/model"))
        .owner_runs(true)
        .build()
        .expect("agent")
}

// spec: claude-subscription.R-027, claude-subscription.R-030
#[tokio::test]
async fn a_conversation_moves_to_the_subscription_and_back() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.txt"), "the code is 7421").unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let other = Arc::new(Other::default());
    let claude = construct_provider("claude", &entry(&program(dir.path(), "from claude"))).unwrap();

    let first = agent(dir.path(), store.clone(), "other", other.clone());
    let session = first
        .run("read the note")
        .await
        .unwrap()
        .session_id
        .unwrap();

    let second = agent(dir.path(), store.clone(), "claude", claude);
    let answer = second.run_resuming(session, "what is the code?").await;
    assert_eq!(answer.unwrap().text(), "from claude");
    let told = std::fs::read_to_string(dir.path().join("told")).unwrap();
    for part in [
        "read the note",
        "You called the tool read_file",
        "the code is 7421",
        "You: noted",
        "what is the code?",
    ] {
        assert!(told.contains(part), "claude was not told {part:?}: {told}");
    }

    first.run_resuming(session, "and now?").await.unwrap();
    let requests = std::mem::take(&mut *other.0.lock().unwrap());
    let last = &requests.last().unwrap().messages;
    let texts: Vec<String> = last.iter().map(Message::text).collect();
    assert_eq!(
        texts,
        [
            "read the note",
            "",
            "",
            "noted",
            "what is the code?",
            "from claude",
            "and now?"
        ]
    );
    assert!(matches!(last[1].content[0], ContentBlock::ToolUse { .. }));
    assert!(matches!(
        last[2].content[0],
        ContentBlock::ToolResult { .. }
    ));

    // An answer of Claude is stored like any other: one plain text block.
    let stored = store.load_messages(session).await.unwrap();
    let shape = |at: usize| serde_json::to_value(&stored[at].content).unwrap();
    assert_eq!(
        shape(5),
        serde_json::json!([{ "type": "text", "text": "from claude" }])
    );
    assert_eq!(
        shape(3),
        serde_json::json!([{ "type": "text", "text": "noted" }])
    );
}

// spec: claude-subscription.R-001
#[tokio::test]
async fn an_entry_makes_the_subscription_a_model_and_a_fallback_model() {
    let dir = tempfile::tempdir().unwrap();
    let program = program(dir.path(), "from claude");
    let config = format!(
        r#"{{ "model": "max/opus", "providers": {{
            "max": {{ "type": "claude-code", "command": "{}" }} }} }}"#,
        program.display()
    );
    std::fs::write(dir.path().join("agentos.jsonc"), config).unwrap();
    let config = Config::load(dir.path()).expect("config");
    let entry = &config.providers.expect("providers")["max"];
    assert_eq!(entry.kind, Some(ProviderKind::ClaudeCode));
    assert_eq!(ProviderEntry::default().claude_command(), "claude");

    let claude = construct_provider("max", entry).unwrap();
    assert_eq!(claude.name(), "max");
    let as_model = Agent::builder()
        .workspace(dir.path())
        .with_named_provider("max", claude.clone())
        .model("max/opus")
        .owner_runs(true)
        .build()
        .unwrap();
    assert_eq!(as_model.run("hi").await.unwrap().text(), "from claude");

    let failing = MockTurn::Raw(vec![Err(ProviderError::Auth("no credit".into()))]);
    let as_fallback = Agent::builder()
        .workspace(dir.path())
        .with_mock_provider(vec![failing])
        .with_named_provider("max", claude)
        .model("mock/model")
        .fallback_models(["max/opus"])
        .owner_runs(true)
        .build()
        .unwrap();
    assert_eq!(as_fallback.run("hi").await.unwrap().text(), "from claude");
}

#[test]
fn an_entry_refuses_settings_it_would_ignore() {
    let with = |change: fn(&mut ProviderEntry)| {
        let mut entry = entry(Path::new("claude"));
        change(&mut entry);
        construct_provider("claude", &entry)
            .err()
            .map(|e| e.to_string())
    };
    assert_eq!(with(|_| {}), None);
    for refused in [
        with(|entry| entry.api_key_env = Some("ANTHROPIC_API_KEY".into())),
        with(|entry| entry.base_url = Some("https://example.com".into())),
    ] {
        let reason = refused.expect("refused");
        assert!(reason.contains("takes no"), "{reason}");
    }
    let elsewhere = ProviderEntry {
        kind: Some(ProviderKind::Openai),
        command: Some("claude".into()),
        ..ProviderEntry::default()
    };
    assert!(construct_provider("openai", &elsewhere).is_err());
}

// spec: claude-subscription.R-028, claude-subscription.R-029
#[tokio::test]
async fn without_an_entry_the_program_is_never_started() {
    let dir = tempfile::tempdir().unwrap();
    program(dir.path(), "from claude");
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let other = Arc::new(Other::default());
    std::fs::write(dir.path().join("note.txt"), "x").unwrap();

    // Building a provider does not touch the program either: this one does
    // not exist, and only a request notices.
    let missing = construct_provider("claude", &entry(Path::new("/nonexistent/claude")));
    assert!(missing.is_ok());

    // The same setup without the entry, and another `model`.
    let agent = agent(dir.path(), store, "other", other);
    assert_eq!(agent.run("hi").await.unwrap().text(), "noted");
    assert!(!dir.path().join("told").exists(), "the program ran");
}
