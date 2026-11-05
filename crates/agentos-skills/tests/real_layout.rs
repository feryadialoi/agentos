//! Skills working the way a chat turn needs them: a nested plugin layout
//! outside the workspace, loaded through the agent loop, with bundled files
//! readable, escapes refused, and the skill still in the request after
//! compaction.

use std::path::Path;
use std::sync::{Arc, Mutex};

use agentos::builder::CompactionChoice;
use agentos::prelude::*;
use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::ModelRequest;
use agentos_core::provider::ModelStream;

const BODY_MARKER: &str = "FOLLOW-THIS-SKILL-MARKER";
const GUIDE_MARKER: &str = "BUNDLED-GUIDE-MARKER";
const SECRET_MARKER: &str = "TOP-SECRET-MARKER";

/// Records every request, then answers from the scripted mock.
struct Recording {
    inner: MockProvider,
    requests: Mutex<Vec<ModelRequest>>,
}

#[async_trait::async_trait]
impl Provider for Recording {
    fn name(&self) -> &str {
        "recording"
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.requests
            .lock()
            .expect("requests")
            .push(request.clone());
        self.inner.complete_stream(request).await
    }
}

/// `<root>/plugin/skills/deep-skill` with the frontmatter real packages use,
/// an invalid sibling, and a plugin symlinked in from elsewhere.
fn real_shape_root(base: &Path) -> std::path::PathBuf {
    let root = base.join("agents-skills");
    let package = root.join("plugin").join("skills").join("deep-skill");
    std::fs::create_dir_all(package.join("references")).expect("package");
    std::fs::create_dir_all(package.join("scripts")).expect("scripts");
    std::fs::write(
        package.join("SKILL.md"),
        format!(
            "---\nname: deep-skill\ndescription: Use for deep work\nlicense: MIT\nmetadata:\n  author: someone\n  version: \"1.0\"\n---\n\n{BODY_MARKER}: read references/guide.md, run scripts/run.sh\n"
        ),
    )
    .expect("skill");
    std::fs::write(
        package.join("references").join("guide.md"),
        format!("{GUIDE_MARKER} guide text"),
    )
    .expect("guide");
    std::fs::write(package.join("scripts").join("run.sh"), "#!/bin/sh\n").expect("script");

    let broken = root.join("plugin").join("skills").join("broken");
    std::fs::create_dir_all(&broken).expect("broken");
    std::fs::write(broken.join("SKILL.md"), "no frontmatter").expect("broken skill");

    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).expect("outside");
    std::fs::write(outside.join("secret.txt"), SECRET_MARKER).expect("secret");
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        outside.join("secret.txt"),
        package.join("references").join("leak.md"),
    )
    .expect("escape link");

    let elsewhere = base.join("elsewhere").join("skills").join("linked-skill");
    std::fs::create_dir_all(&elsewhere).expect("elsewhere");
    std::fs::write(
        elsewhere.join("SKILL.md"),
        "---\nname: linked-skill\ndescription: From a linked plugin\n---\nbody",
    )
    .expect("linked skill");
    #[cfg(unix)]
    std::os::unix::fs::symlink(base.join("elsewhere").join("skills"), root.join("linked"))
        .expect("plugin link");
    root
}

fn load(name: &str) -> MockTurn {
    MockTurn::ToolUses(vec![(
        "load_skill".into(),
        serde_json::json!({ "name": name }),
    )])
}

fn resource(path: &str) -> MockTurn {
    MockTurn::ToolUses(vec![(
        "load_skill".into(),
        serde_json::json!({ "name": "deep-skill", "resource": path }),
    )])
}

fn results(message: &Message) -> Vec<(&str, bool)> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                content, is_error, ..
            } => Some((content.as_str(), *is_error)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn nested_skill_loads_reads_bundled_files_refuses_escapes_and_survives_compaction() {
    let base = tempfile::tempdir().expect("base");
    let root = real_shape_root(base.path());
    let workspace = base.path().join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("big.txt"), "filler ".repeat(600)).expect("filler");

    let tool =
        agentos_skills::LoadSkillTool::new(vec![(agentos_skills::SkillSource::Global, root)]);
    let summary = tool.summary_for_prompt();
    let guide_path = base
        .path()
        .join("agents-skills/plugin/skills/deep-skill/references/guide.md");

    let mut turns = vec![
        load("deep-skill"),
        resource("references/guide.md"),
        resource("../../../../outside/secret.txt"),
        resource("references/leak.md"),
        // ADR 0006 still holds: the workspace tool cannot read the package.
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({ "path": guide_path.display().to_string() }),
        )]),
    ];
    for _ in 0..8 {
        turns.push(MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({ "path": "big.txt" }),
        )]));
    }
    // The guide read has left the context by now, so it may be read again.
    turns.push(resource("references/guide.md"));
    turns.push(MockTurn::Text("done".into()));

    let provider = Arc::new(Recording {
        inner: MockProvider::new(turns),
        requests: Mutex::new(Vec::new()),
    });
    let agent = Agent::builder()
        .name("real-layout")
        .workspace(&workspace)
        .model("recording/real-layout")
        .with_provider(provider.clone())
        .with_default_tools()
        .with_tool(Arc::new(tool))
        .system_prompt(format!("You are a test agent.\n{summary}"))
        .auto_approve_all()
        .max_context_tokens(100_000)
        .with_compaction(CompactionChoice::SlidingWindow)
        .compaction_threshold(800)
        .build()
        .expect("agent");

    let result = agent.run("do the deep work").await.expect("run");
    assert_eq!(result.text(), "done");

    let requests = provider.requests.lock().expect("requests");
    let system = requests[0].system.as_deref().expect("system prompt");
    assert!(system.contains("- deep-skill (global): Use for deep work"));
    assert!(
        system.contains("- linked-skill (global)"),
        "symlinked plugin"
    );
    assert!(!system.contains("broken"), "invalid skill is skipped");

    // Request N answers scripted turn N-1.
    let last_result = |index: usize| results(requests[index].messages.last().expect("message"))[0];
    let (body, failed) = last_result(1);
    assert!(!failed && body.contains(BODY_MARKER));
    assert!(body.contains("Package directory: `"), "{body}");
    assert!(body.contains("scripts/run.sh"), "bundled files are named");
    let (guide, failed) = last_result(2);
    assert!(!failed && guide.contains(GUIDE_MARKER));
    assert!(guide.contains("reference data"), "framed as data: {guide}");
    assert!(last_result(3).1, "traversal refused");
    #[cfg(unix)]
    assert!(last_result(4).1, "symlink escape refused");
    assert!(last_result(5).1, "read_file containment still refuses it");

    let final_messages = &requests.last().expect("final request").messages;
    let flattened = format!("{final_messages:?}");
    assert!(
        flattened.contains("Earlier conversation compacted"),
        "compaction really ran: {flattened}"
    );
    assert!(
        final_messages.len() < requests.len() * 2,
        "history shrank: {} messages",
        final_messages.len()
    );
    // The skill is still there, as the original tool call and tool result.
    let position = final_messages
        .iter()
        .position(|message| {
            results(message)
                .iter()
                .any(|(text, _)| text.contains(BODY_MARKER))
        })
        .expect("skill body survives compaction");
    assert!(
        matches!(
            final_messages[position - 1].content.as_slice(),
            [ContentBlock::ToolUse { name, .. }] if name == "load_skill"
        ),
        "the body keeps its tool call, so it stays tool output"
    );
    assert_eq!(
        final_messages
            .iter()
            .map(Message::text)
            .filter(|text| text.contains(BODY_MARKER))
            .count(),
        0,
        "skill text never becomes a user message"
    );
    let (reread, failed) = results(final_messages.last().expect("last"))[0];
    assert!(
        !failed && reread.contains(GUIDE_MARKER),
        "a bundled read that left the context can repeat: {reread}"
    );

    for request in requests.iter() {
        assert!(
            !format!("{:?}", request.messages).contains(SECRET_MARKER),
            "no escape reaches the model"
        );
    }
}
