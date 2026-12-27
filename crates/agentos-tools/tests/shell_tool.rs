use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agentos_core::tool::{Tool, ToolContext, ToolError};
use agentos_tools::ShellTool;
use agentos_tools::shell::ShellConfig;
use tokio_util::sync::CancellationToken;

fn ctx() -> ToolContext {
    ToolContext {
        workspace: PathBuf::default(),
        cancellation: CancellationToken::new(),
        approval: None,
        caller: None,
        owner: false,
    }
}

#[tokio::test]
async fn shell_runs_command_and_captures_output() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ShellTool::new(dir.path()).expect("tool");
    let out = tool
        .execute(&serde_json::json!({"command": "echo hello-shell"}), &ctx())
        .await
        .expect("execute");
    assert!(out.content.contains("hello-shell"));
    assert!(out.content.contains("exit_code: 0"));
}

#[tokio::test]
async fn shell_reports_nonzero_exit_as_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ShellTool::new(dir.path()).expect("tool");
    let err = tool
        .execute(
            &serde_json::json!({"command": "echo bad >&2; exit 3"}),
            &ctx(),
        )
        .await
        .expect_err("non-zero exit must be an error");
    match err {
        ToolError::Execution(msg) => {
            assert!(msg.contains("exit code 3"));
            assert!(msg.contains("bad"));
        }
        other => panic!("expected Execution error, got {other:?}"),
    }
}

#[tokio::test]
async fn shell_rejects_cwd_outside_workspace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ShellTool::new(dir.path()).expect("tool");
    let err = tool
        .execute(
            &serde_json::json!({"command": "echo hi", "cwd": "../../tmp"}),
            &ctx(),
        )
        .await
        .expect_err("cwd escape must be rejected");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("escapes workspace")));
}

#[tokio::test]
async fn shell_filters_environment() {
    // Edition 2024 makes env mutation unsafe; tests are single-threaded here.
    unsafe { std::env::set_var("AGENTOS_TEST_SECRET", "hunter2") };
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ShellTool::with_config(
        dir.path(),
        ShellConfig {
            env_passthrough: vec!["AGENTOS_TEST_ALLOWED".into()],
            ..ShellConfig::default()
        },
    )
    .expect("tool");
    unsafe { std::env::set_var("AGENTOS_TEST_ALLOWED", "ok") };

    let out = tool
        .execute(
            &serde_json::json!({"command": "echo \"s=$AGENTOS_TEST_SECRET a=$AGENTOS_TEST_ALLOWED\""}),
            &ctx(),
        )
        .await
        .expect("execute");
    assert!(
        out.content.contains("s= a="),
        "secret must be filtered: {}",
        out.content
    );
    assert!(
        out.content.contains("a=ok"),
        "passthrough must be inherited: {}",
        out.content
    );
}

#[tokio::test]
async fn shell_kills_on_timeout() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ShellTool::with_config(
        dir.path(),
        ShellConfig {
            default_timeout: Duration::from_secs(1),
            ..ShellConfig::default()
        },
    )
    .expect("tool");
    let started = std::time::Instant::now();
    let err = tool
        .execute(&serde_json::json!({"command": "sleep 30"}), &ctx())
        .await
        .expect_err("must time out");
    assert!(err.to_string().contains("time limit of 1 s"), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout should not wait for the full sleep"
    );
}

#[tokio::test]
async fn shell_respects_cancellation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = Arc::new(ShellTool::new(dir.path()).expect("tool"));
    let token = CancellationToken::new();
    let ctx = ToolContext {
        workspace: PathBuf::default(),
        cancellation: token.clone(),
        approval: None,
        caller: None,
        owner: false,
    };
    let handle = tokio::spawn(async move {
        tool.execute(&serde_json::json!({"command": "sleep 30"}), &ctx)
            .await
    });
    token.cancel();
    let err = handle.await.expect("join").expect_err("must be cancelled");
    assert!(matches!(err, ToolError::Cancelled));
}

#[tokio::test]
async fn shell_output_truncated() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ShellTool::with_config(
        dir.path(),
        ShellConfig {
            max_output_bytes: 64,
            ..ShellConfig::default()
        },
    )
    .expect("tool");
    let out = tool
        .execute(
            &serde_json::json!({"command": "printf '%0.sX' $(seq 1 1000)"}),
            &ctx(),
        )
        .await
        .expect("execute");
    assert!(out.content.contains("truncated"));
}

// spec: coding-harness.R-005
#[tokio::test]
async fn long_output_keeps_its_start_and_its_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = ShellConfig {
        max_output_bytes: 4000,
        ..ShellConfig::default()
    };
    let tool = ShellTool::with_config(dir.path(), config).expect("tool");
    // About 230 KB. The command goes on after the limit: it used to be cut
    // off from its output there, which kills it at the next line it prints.
    let command = "echo FIRST; seq 1 40000; echo 'error: the reason'; echo ok > finished.txt";
    let out = tool
        .execute(&serde_json::json!({ "command": command }), &ctx())
        .await
        .expect("execute");
    assert!(dir.path().join("finished.txt").exists(), "it was killed");
    assert!(out.content.contains("FIRST\n1\n2\n"), "{}", out.content);
    assert!(out.content.contains("\n40000\nerror: the reason"));
    let missing = out
        .content
        .lines()
        .find(|line| line.contains("bytes left out"))
        .expect("a line that says what is missing");
    // 6 + 228894 + 18 bytes printed, 4000 kept.
    assert!(missing.contains("224918 bytes left out"), "{missing}");
    let (start, end) = out.content.split_once(missing).expect("split");
    let end = end.split("\nstderr:").next().unwrap_or_default();
    assert!((900..1100).contains(&start.len()), "{}", start.len());
    assert!((2900..3100).contains(&end.len()), "{}", end.len());
}

// spec: coding-harness.R-006
#[tokio::test]
async fn a_command_stopped_by_its_time_limit_returns_what_it_printed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ShellTool::new(dir.path()).expect("tool");
    let command = "echo 'Compiling 41 of 300'; echo 'warning: slow' >&2; sleep 30";
    let started = std::time::Instant::now();
    let error = tool
        .execute(
            &serde_json::json!({ "command": command, "timeout_secs": 1 }),
            &ctx(),
        )
        .await
        .expect_err("must time out")
        .to_string();
    assert!(started.elapsed() < Duration::from_secs(5));
    for part in ["time limit of 1 s", "Compiling 41 of 300", "warning: slow"] {
        assert!(error.contains(part), "missing {part:?} in {error}");
    }
}

/// True while `pid` names a live (non-zombie) process.
fn process_alive(pid: u32) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

/// Starts `command` (which writes the pid to watch into `pid`), drops the
/// tool future once the pid is known, and returns that pid.
async fn drop_shell_future_and_read_pid(
    command: &str,
    config: ShellConfig,
) -> (tempfile::TempDir, u32) {
    let dir = tempfile::tempdir().expect("tempdir");
    let tool = ShellTool::with_config(dir.path(), config).expect("tool");
    let pid_file = dir.path().join("pid");
    let input = serde_json::json!({ "command": command });
    let context = ctx();
    let fut = tool.execute(&input, &context);
    let pid = tokio::select! {
        _ = fut => panic!("command must still be running"),
        pid = async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = text.trim().parse::<u32>() {
                        return pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        } => pid,
    };
    // The select above dropped the tool future, as the executor does when
    // its cancel or timeout branch wins.
    (dir, pid)
}

async fn assert_gone_soon(pid: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while process_alive(pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "process {pid} still running after the tool future was dropped"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn dropping_the_future_kills_the_command() {
    let (_dir, pid) =
        drop_shell_future_and_read_pid("echo $$ > pid; exec sleep 300", ShellConfig::default())
            .await;
    assert_gone_soon(pid).await;
}

#[tokio::test]
async fn dropping_the_future_kills_grandchildren() {
    let (_dir, pid) =
        drop_shell_future_and_read_pid("sleep 300 & echo $! > pid; wait", ShellConfig::default())
            .await;
    assert_gone_soon(pid).await;
}

#[tokio::test]
async fn dropping_the_future_kills_seatbelt_grandchildren() {
    if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
        eprintln!("sandbox-exec not present; skipping seatbelt test");
        return;
    }
    let config = ShellConfig {
        sandbox: agentos_tools::SandboxPreference::Seatbelt,
        ..ShellConfig::default()
    };
    let (_dir, pid) =
        drop_shell_future_and_read_pid("sleep 300 & echo $! > pid; wait", config).await;
    assert_gone_soon(pid).await;
}

/// A command that starts in the state directory reads its databases by bare
/// file name (`cat sessions.sqlite3`), which no file-name check can refuse.
#[tokio::test]
async fn shell_cannot_start_in_or_enter_the_state_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join(".agentos/knowledge")).expect("dirs");
    std::fs::write(dir.path().join(".agentos/sessions.sqlite3"), "rows").expect("db");
    let tool = ShellTool::new(dir.path()).expect("tool");

    for cwd in [".agentos", "./.agentos", ".agentos/"] {
        let err = tool
            .execute(
                &serde_json::json!({"command": "cat sessions.sqlite3", "cwd": cwd}),
                &ctx(),
            )
            .await
            .expect_err(cwd);
        assert!(err.to_string().contains("state directory"), "{cwd}: {err}");
    }
    for command in [
        "cd .agentos && cat sessions.sqlite3",
        "cd /workspace/.agentos/; cat coding.sqlite3",
        "cd .agentos/ && ls",
    ] {
        let input = serde_json::json!({ "command": command });
        assert!(tool.validate_input(&input).is_err(), "{command}");
    }

    // Workspace content under the state directory stays reachable.
    let out = tool
        .execute(
            &serde_json::json!({"command": "ls", "cwd": ".agentos/knowledge"}),
            &ctx(),
        )
        .await
        .expect("knowledge is workspace content");
    assert!(out.content.contains("exit_code: 0"));
    tool.validate_input(&serde_json::json!({ "command": "cd .agentos/knowledge && ls" }))
        .expect("knowledge is workspace content");
}

#[tokio::test]
async fn shell_refuses_internal_hosts_only_when_the_guard_is_on() {
    let dir = tempfile::tempdir().expect("tempdir");
    let guarded = ShellTool::with_config(
        dir.path(),
        ShellConfig {
            block_internal_hosts: true,
            ..ShellConfig::default()
        },
    )
    .expect("tool");
    for command in [
        "curl http://127.0.0.1:4096/api",
        "curl http://169.254.169.254/latest/meta-data/",
        "curl http://memoryos:8080/health",
        "curl http://worker:4097/mcp",
        "wget http://mac-relay:4098/mcp",
        "curl http://10.1.2.3/",
    ] {
        let input = serde_json::json!({ "command": command });
        let error = guarded
            .validate_input(&input)
            .expect_err("internal host must be refused before approval");
        assert!(matches!(error, ToolError::InvalidInput(_)), "{command}");
    }
    for command in [
        "curl https://example.com/",
        "ls worker/",
        "echo done",
        "git log --oneline",
    ] {
        guarded
            .validate_input(&serde_json::json!({ "command": command }))
            .unwrap_or_else(|error| panic!("{command} should pass: {error}"));
    }

    // Default config (local use): unchanged.
    let open = ShellTool::new(dir.path()).expect("tool");
    open.validate_input(&serde_json::json!({ "command": "curl http://localhost:3000" }))
        .expect("local use is not restricted");
}
