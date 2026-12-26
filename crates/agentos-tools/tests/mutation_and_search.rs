use std::path::Path;

use agentos_core::tool::{Tool, ToolContext, ToolError};
use agentos_tools::{EditFileTool, GlobTool, GrepTool, WriteFileTool};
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
async fn write_file_creates_and_overwrites() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = WriteFileTool::new(dir.path()).expect("tool");

    let out = tool
        .execute(
            &serde_json::json!({"path": "src/new/main.rs", "content": "fn main() {}\n"}),
            &ctx(),
        )
        .await
        .expect("write");
    assert!(out.content.contains("wrote"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/new/main.rs")).expect("read"),
        "fn main() {}\n"
    );

    // Overwrite (default).
    tool.execute(
        &serde_json::json!({"path": "src/new/main.rs", "content": "// new\n"}),
        &ctx(),
    )
    .await
    .expect("overwrite");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/new/main.rs")).expect("read"),
        "// new\n"
    );
    // No temp file residue in the created directory.
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("src/new"))
        .expect("dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("agentos-tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");
}

#[tokio::test]
async fn write_file_respects_overwrite_guard_and_rejects_bad_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("a.txt"), "keep");
    let tool = WriteFileTool::new(dir.path()).expect("tool");

    let err = tool
        .execute(
            &serde_json::json!({"path": "a.txt", "content": "rewrite", "allow_overwrite": false}),
            &ctx(),
        )
        .await
        .expect_err("must refuse overwrite");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("already exists")));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).expect("read"),
        "keep"
    );

    let err = tool
        .execute(
            &serde_json::json!({"path": "b.txt", "content": "binary\u{0}junk"}),
            &ctx(),
        )
        .await
        .expect_err("binary content must be rejected");
    assert!(matches!(err, ToolError::InvalidInput(_)));

    let err = tool
        .execute(
            &serde_json::json!({"path": "../../outside.txt", "content": "x"}),
            &ctx(),
        )
        .await
        .expect_err("traversal must be rejected");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("escapes workspace")));
}

#[tokio::test]
async fn edit_file_replaces_exact_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("code.rs"), "fn a() {}\nfn b() {}\n");
    let tool = EditFileTool::new(dir.path()).expect("tool");

    let out = tool
        .execute(
            &serde_json::json!({"path": "code.rs", "old_string": "fn b() {}", "new_string": "fn c() { /* new */ }"}),
            &ctx(),
        )
        .await
        .expect("edit");
    assert!(out.content.contains("1 replacement"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("code.rs")).expect("read"),
        "fn a() {}\nfn c() { /* new */ }\n"
    );

    // Ambiguous match refused.
    write(&dir.path().join("dup.rs"), "x\nx\n");
    let err = tool
        .execute(
            &serde_json::json!({"path": "dup.rs", "old_string": "x", "new_string": "y"}),
            &ctx(),
        )
        .await
        .expect_err("ambiguous edit must be refused");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("2 times")));

    // replace_all works.
    let out = tool
        .execute(&serde_json::json!({"path": "dup.rs", "old_string": "x", "new_string": "y", "replace_all": true}), &ctx())
        .await
        .expect("replace_all");
    assert!(out.content.contains("2 replacement"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("dup.rs")).expect("read"),
        "y\ny\n"
    );

    // Not-found error.
    let err = tool
        .execute(
            &serde_json::json!({"path": "dup.rs", "old_string": "zzzz", "new_string": "y"}),
            &ctx(),
        )
        .await
        .expect_err("missing text must error");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("not found")));
}

#[tokio::test]
async fn grep_finds_matches_respecting_binary_and_skips() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("src/lib.rs"), "let answer = 42;\n");
    write(
        &dir.path().join("docs/readme.md"),
        "the answer is ATTITUDE\n",
    );
    write(&dir.path().join("target/bin/result"), "let answer = 42;\n"); // skipped dir
    std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2]).expect("binary");

    let tool = GrepTool::new(dir.path()).expect("tool");
    let out = tool
        .execute(&serde_json::json!({"pattern": "answer.*4[2]"}), &ctx())
        .await
        .expect("grep");
    assert_eq!(out.content, "src/lib.rs:1: let answer = 42;");

    let out = tool
        .execute(
            &serde_json::json!({"pattern": "ANSWER", "ignore_case": true}),
            &ctx(),
        )
        .await
        .expect("grep ic");
    assert!(out.content.contains("docs/readme.md"), "{}", out.content);

    let out = tool
        .execute(
            &serde_json::json!({"pattern": "answer", "path": "docs"}),
            &ctx(),
        )
        .await
        .expect("grep subdir");
    assert!(out.content.contains("readme"));
    assert!(!out.content.contains("src/"));
}

#[tokio::test]
async fn glob_matches_recursive_patterns() {
    let dir = tempfile::tempdir().expect("tempdir");
    write(&dir.path().join("src/a.rs"), "a");
    write(&dir.path().join("src/deep/b.rs"), "b");
    write(&dir.path().join("docs/c.md"), "c");
    write(&dir.path().join("target/d.rs"), "d"); // skipped

    let tool = GlobTool::new(dir.path()).expect("tool");
    let out = tool
        .execute(&serde_json::json!({"pattern": "src/**/*.rs"}), &ctx())
        .await
        .expect("glob");
    let mut found: Vec<&str> = out.content.lines().collect();
    found.sort();
    assert_eq!(found, vec!["src/a.rs", "src/deep/b.rs"]);

    let out = tool
        .execute(&serde_json::json!({"pattern": "*.rs"}), &ctx())
        .await
        .expect("glob shallow");
    assert_eq!(
        out.content, "(no matches)",
        "shallow * must not cross dirs: {}",
        out.content
    );
}
