//! Security hardening cases: filesystem containment against traversal
//! and symlink escapes, for read, write, edit and search tools.

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError};
use agentos_tools::{EditFileTool, GrepTool, ListFilesTool, ReadFileTool, WriteFileTool};
use tokio_util::sync::CancellationToken;

struct Fixtures {
    root: std::path::PathBuf,
    _home_hold: tempfile::TempDir,
    secret: std::path::PathBuf,
}

impl Fixtures {
    fn new() -> Self {
        let hold = tempfile::tempdir().expect("outerdir");
        let root = hold.path().join("workspace");
        std::fs::create_dir_all(&root).expect("mkdir");
        let secret = hold.path().join("secret.txt");
        std::fs::write(&secret, "TOP SECRET").expect("secret");
        let symlink = root.join("link.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, &symlink).expect("symlink");
        Self {
            root: root.canonicalize().expect("canonical"),
            _home_hold: hold,
            secret,
        }
    }

    fn ctx(&self) -> ToolContext {
        ToolContext {
            workspace: self.root.clone(),
            cancellation: CancellationToken::new(),
        }
    }
}

#[tokio::test]
async fn read_file_rejects_symlink_escape() {
    let fx = Fixtures::new();
    let tool = ReadFileTool::new(&fx.root).expect("tool");
    let err = tool
        .execute(&serde_json::json!({"path": "link.txt"}), &fx.ctx())
        .await
        .expect_err("symlink escape must not read the secret");
    assert!(matches!(err, ToolError::Execution(_)));
}

#[tokio::test]
async fn write_file_rejects_traversal_and_symlink_target() {
    let fx = Fixtures::new();
    let tool = WriteFileTool::new(&fx.root).expect("tool");

    // lexical traversal
    let err = tool
        .execute(
            &serde_json::json!({"path": "../evil.txt", "content": "x"}),
            &fx.ctx(),
        )
        .await
        .expect_err("traversal rejected");
    assert!(matches!(
        err,
        ToolError::InvalidInput(_) | ToolError::Execution(_)
    ));

    // symlink to outside
    let err = tool
        .execute(
            &serde_json::json!({"path": "link.txt", "content": "x"}),
            &fx.ctx(),
        )
        .await
        .expect_err("symlinked write cannot overwrite outside target");
    assert!(matches!(
        err,
        ToolError::InvalidInput(_) | ToolError::Execution(_)
    ));

    // Secret content untouched by all attempts.
    assert_eq!(
        std::fs::read_to_string(&fx.secret).expect("secret intact"),
        "TOP SECRET"
    );
    assert!(
        !fx.root.join("evil.txt").exists(),
        "no file may be written outside the workspace"
    );
}

#[tokio::test]
async fn edit_file_rejects_symlink_escape() {
    let fx = Fixtures::new();
    let tool = EditFileTool::new(&fx.root).expect("tool");
    let err = tool
        .execute(
            &serde_json::json!({
                "path": "link.txt",
                "old_str": "TOP SECRET",
                "new_str": "LEAKED"
            }),
            &fx.ctx(),
        )
        .await
        .expect_err("symlink escape blocked for edits");
    assert!(matches!(
        err,
        ToolError::InvalidInput(_) | ToolError::Execution(_)
    ));
    assert_eq!(
        std::fs::read_to_string(&fx.secret).expect("secret intact"),
        "TOP SECRET"
    );
}

#[tokio::test]
async fn grep_and_listing_cannot_escape() {
    let fx = Fixtures::new();
    let grep = GrepTool::new(&fx.root).expect("tool");
    // Searching for 'SECRET' must not return (or read) the outside file.
    let hits = grep
        .execute(
            &serde_json::json!({"pattern": "SECRET", "path": "."}),
            &fx.ctx(),
        )
        .await
        .expect("search runs");
    assert!(
        !hits.content.contains("TOP SECRET"),
        "symlink targets must not be read: {}",
        hits.content
    );
    assert!(
        !hits.content.contains("link.txt"),
        "matches in symlink targets must be dropped: {}",
        hits.content
    );

    let list = ListFilesTool::new(&fx.root).expect("tool");
    let listing = list
        .execute(&serde_json::json!({}), &fx.ctx())
        .await
        .expect("listing");
    assert!(
        !listing.content.contains(".."),
        "listing must stay inside the workspace"
    );
}

#[tokio::test]
async fn nested_paths_stay_contained() {
    let fx = Fixtures::new();
    let write = WriteFileTool::new(&fx.root).expect("tool");
    let read = ReadFileTool::new(&fx.root).expect("tool");
    write
        .execute(
            &serde_json::json!({"path": "a/b/c.txt", "content": "fine"}),
            &fx.ctx(),
        )
        .await
        .expect("legitimate nested write");
    read.execute(&serde_json::json!({"path": "a/b/c.txt"}), &fx.ctx())
        .await
        .expect("legitimate nested read");
}

#[tokio::test]
async fn write_side_effect_is_workspace_mutation() {
    let fx = Fixtures::new();
    let tool = WriteFileTool::new(&fx.root).expect("tool");
    // If this regresses to ReadOnly, unattended default policies would
    // run mutating tools freely.
    assert_eq!(tool.side_effect(), SideEffect::MutatesWorkspace);
    assert_eq!(
        EditFileTool::new(&fx.root).expect("tool").side_effect(),
        SideEffect::MutatesWorkspace
    );
}
