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
        approval: None,
        caller: None,
        owner: false,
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
async fn read_file_elides_unchanged_re_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let body = "pub fn f() -> u8 { 1 } // padding line\n".repeat(40);
    write(&dir.path().join("src/lib.rs"), &body);

    let tool = ReadFileTool::new(dir.path())
        .expect("tool")
        .with_elide_unchanged(true);

    let first = tool
        .execute(&serde_json::json!({"path": "src/lib.rs"}), &ctx())
        .await
        .expect("first read");
    assert_eq!(first.content, body);

    let second = tool
        .execute(&serde_json::json!({"path": "src/lib.rs"}), &ctx())
        .await
        .expect("second read");
    assert!(second.content.contains("file unchanged"));
    assert!(
        second.content.len() < first.content.len(),
        "elided note must be smaller than the file",
    );
    assert_eq!(
        second
            .metadata
            .and_then(|m| m.get("elided_unchanged").and_then(|e| e.as_bool())),
        Some(true)
    );

    // Change on disk: full content must come back.
    write(&dir.path().join("src/lib.rs"), "pub fn g() -> u8 { 2 }\n");
    let changed = tool
        .execute(&serde_json::json!({"path": "src/lib.rs"}), &ctx())
        .await
        .expect("reload");
    assert_eq!(changed.content, "pub fn g() -> u8 { 2 }\n");
    assert!(!changed.content.contains("file unchanged"));
}

#[tokio::test]
async fn read_file_elision_is_off_by_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("a.txt"), "same bytes");

    let tool = ReadFileTool::new(dir.path()).expect("tool");
    for _ in 0..2 {
        let out = tool
            .execute(&serde_json::json!({"path": "a.txt"}), &ctx())
            .await
            .expect("read");
        assert_eq!(out.content, "same bytes");
    }
}

#[tokio::test]
async fn read_file_elision_supports_two_alternating_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("a.txt"), "A");
    write(&dir.path().join("b.txt"), "B");
    let tool = ReadFileTool::new(dir.path())
        .expect("tool")
        .with_elide_unchanged(true);

    // Ledger is per path: the first read of each returns content, the
    // second read of the same path elides — even interleaved.
    let first_a = tool
        .execute(&serde_json::json!({"path": "a.txt"}), &ctx())
        .await
        .expect("read a");
    let first_b = tool
        .execute(&serde_json::json!({"path": "b.txt"}), &ctx())
        .await
        .expect("read b");
    assert_eq!(first_a.content, "A");
    assert_eq!(first_b.content, "B");

    let second_a = tool
        .execute(&serde_json::json!({"path": "a.txt"}), &ctx())
        .await
        .expect("re-read a");
    let second_b = tool
        .execute(&serde_json::json!({"path": "b.txt"}), &ctx())
        .await
        .expect("re-read b");
    assert!(second_a.content.contains("file unchanged:"));
    assert!(second_b.content.contains("file unchanged:"));
}

#[tokio::test]
async fn read_file_elision_is_per_path_exact() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("x.txt"), "hello");
    let tool = ReadFileTool::new(dir.path())
        .expect("tool")
        .with_elide_unchanged(true);

    let first = tool
        .execute(&serde_json::json!({"path": "x.txt"}), &ctx())
        .await
        .expect("first");
    let second = tool
        .execute(&serde_json::json!({"path": "x.txt"}), &ctx())
        .await
        .expect("second elided");
    assert!(second.content.contains("file unchanged"));

    // Same byte-length, different content: elision must NOT fire.
    write(&dir.path().join("x.txt"), "jello");
    let differs = tool
        .execute(&serde_json::json!({"path": "x.txt"}), &ctx())
        .await
        .expect("reload");
    assert_eq!(differs.content, "jello");
    let _ = first;
}

#[tokio::test]
async fn read_file_truncated_reads_never_elide() {
    // File larger than the cap: truncation means the "in context" head may
    // not represent the whole file — elision must not fire.
    let dir = tempfile::tempdir().expect("tempdir");
    let body = "x".repeat(2_048);
    write(&dir.path().join("big.txt"), &body);

    let tool = ReadFileTool::with_limit(dir.path(), 1_024)
        .expect("tool")
        .with_elide_unchanged(true);

    let first = tool
        .execute(&serde_json::json!({"path": "big.txt"}), &ctx())
        .await
        .expect("first read");
    assert!(first.content.contains("truncated"));

    let second = tool
        .execute(&serde_json::json!({"path": "big.txt"}), &ctx())
        .await
        .expect("second read");
    assert!(
        !second.content.contains("file unchanged"),
        "truncated reads must never elide; got: {}",
        &second.content[..60]
    );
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
