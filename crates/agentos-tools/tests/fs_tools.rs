use std::os::unix::fs::symlink;
use std::path::Path;

use agentos_core::tool::{Tool, ToolContext, ToolError};
use agentos_tools::ListFilesTool;
use agentos_tools::ReadFileTool;
use tokio_util::sync::CancellationToken;

fn ctx() -> ToolContext {
    ToolContext {
        workspace: std::path::PathBuf::default(),
        cancellation: CancellationToken::new(),
    }
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dirs");
    }
    std::fs::write(path, content).expect("write file");
}

#[tokio::test]
async fn read_file_returns_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("src/main.rs"), "fn main() {}\n");

    let tool = ReadFileTool::new(dir.path()).expect("tool");
    let out = tool
        .execute(&serde_json::json!({"path": "src/main.rs"}), &ctx())
        .await
        .expect("read");
    assert_eq!(out.content, "fn main() {}\n");
    assert_eq!(
        out.metadata
            .and_then(|m| m.get("path").cloned())
            .and_then(|p| p.as_str().map(String::from)),
        Some("src/main.rs".to_owned())
    );
}

#[tokio::test]
async fn read_file_rejects_path_traversal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ReadFileTool::new(dir.path()).expect("tool");
    let err = tool
        .execute(&serde_json::json!({"path": "../../etc/passwd"}), &ctx())
        .await
        .expect_err("traversal must be rejected");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("escapes workspace")));
}

#[tokio::test]
async fn read_file_rejects_symlink_escape() {
    let dir = tempfile::tempdir().expect("workspace tempdir");
    let outside = tempfile::tempdir().expect("outside tempdir");
    write(&outside.path().join("secret.txt"), "top secret");
    symlink(
        outside.path().join("secret.txt"),
        dir.path().join("link.txt"),
    )
    .expect("symlink");

    let tool = ReadFileTool::new(dir.path()).expect("tool");
    let err = tool
        .execute(&serde_json::json!({"path": "link.txt"}), &ctx())
        .await
        .expect_err("symlink escape must be rejected");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("escapes workspace")));
}

#[tokio::test]
async fn read_file_rejects_binary_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2, 0, 3]).expect("write binary");

    let tool = ReadFileTool::new(dir.path()).expect("tool");
    let err = tool
        .execute(&serde_json::json!({"path": "blob.bin"}), &ctx())
        .await
        .expect_err("binary files must be rejected");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("binary")));
}

#[tokio::test]
async fn read_file_rejects_invalid_input() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ReadFileTool::new(dir.path()).expect("tool");
    // Missing required `path` field.
    let err = tool
        .execute(&serde_json::json!({}), &ctx())
        .await
        .expect_err("missing field must be rejected");
    assert!(matches!(err, ToolError::InvalidInput(_)));
}

#[tokio::test]
async fn list_files_walks_workspace() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("a.txt"), "a");
    write(&dir.path().join("src/b.rs"), "b");
    write(&dir.path().join("target/debug/artifact"), "x");
    write(&dir.path().join(".git/config"), "git");

    let tool = ListFilesTool::new(dir.path()).expect("tool");
    let out = tool
        .execute(&serde_json::json!({}), &ctx())
        .await
        .expect("list");
    let listed: Vec<&str> = out.content.lines().collect();
    assert_eq!(listed, vec!["a.txt", "src/b.rs"]);
}

#[tokio::test]
async fn list_files_respects_subdirectory() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("a.txt"), "a");
    write(&dir.path().join("src/b.rs"), "b");

    let tool = ListFilesTool::new(dir.path()).expect("tool");
    let out = tool
        .execute(&serde_json::json!({"path": "src"}), &ctx())
        .await
        .expect("list");
    assert_eq!(out.content, "b.rs");
}
