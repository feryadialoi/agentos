//! Per-role skill allowlists (v0.10 workflow wiring): the loader tool
//! restricted to explicit names hides ungranted skills from discovery
//! and rejects their loads (honest failure).

use agentos_core::tool::{Tool, ToolContext, ToolOutput};
use agentos_skills::{LoadSkillTool, SkillSource};

fn skill_context(workspace: &std::path::Path) -> ToolContext {
    ToolContext {
        workspace: workspace.to_path_buf(),
        cancellation: tokio_util::sync::CancellationToken::new(),
        approval: None,
        caller: None,
        owner: false,
    }
}

/// Fixture workspace with two skills under `.agents/skills`.
#[tokio::test]
async fn allowlist_hides_and_rejects_ungranted_skills() {
    let dir = tempfile::tempdir().expect("tmp");
    let ws = dir.path().join("ws");
    for skill in ["granted-skill", "ungranted-skill"] {
        let skill_dir = ws.join(".agents").join("skills").join(skill);
        std::fs::create_dir_all(&skill_dir).expect("skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {skill}\ndescription: a test skill\n---\nBody of {skill}."),
        )
        .expect("skill file");
    }
    let ctx = skill_context(&ws);

    let allowlisted = LoadSkillTool::with_allowlist(
        vec![(SkillSource::Workspace, ws.join(".agents").join("skills"))],
        vec!["granted-skill".into()],
    );

    let names: Vec<String> = allowlisted
        .metadata()
        .iter()
        .map(|meta| meta.name.clone())
        .collect();
    assert_eq!(
        names,
        vec!["granted-skill".to_owned()],
        "ungranted skill invisible: {names:?}"
    );

    let allowed: ToolOutput = allowlisted
        .execute(&serde_json::json!({"name": "granted-skill"}), &ctx)
        .await
        .expect("granted load");
    assert!(allowed.content.contains("Body of granted-skill"));

    let rejected = allowlisted
        .execute(&serde_json::json!({"name": "ungranted-skill"}), &ctx)
        .await;
    match rejected {
        Err(agentos_core::tool::ToolError::Execution(message)) => {
            assert!(
                message.contains("not granted"),
                "rejection names the allowlist: {message}"
            );
        }
        other => panic!("expected rejection, got {other:?}"),
    }

    // The unrestricted tool still sees both.
    let open = LoadSkillTool::new(vec![(
        SkillSource::Workspace,
        ws.join(".agents").join("skills"),
    )]);
    assert_eq!(open.metadata().len(), 2, "no allowlist = no filtering");
}
