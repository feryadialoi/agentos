//! `agentos run --continue`, with the real program.

use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::response::IntoResponse;
use serde_json::{Value, json};

/// What the model was asked, one entry per request.
type Asked = Arc<Mutex<Vec<String>>>;

async fn model(asked: Asked, body: String) -> axum::response::Response {
    asked.lock().unwrap().push(body);
    let events = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    ([("content-type", "text/event-stream")], events).into_response()
}

/// Runs in `folder` with one home and one session database for all folders.
async fn run(home: &Path, folder: &Path, arguments: &[&str]) -> (bool, String) {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_agentos"))
        .arg("run")
        .args(arguments)
        .current_dir(folder)
        .env("HOME", home)
        .env("AGENTOS_USER_CONFIG", "")
        .env("RUST_LOG", "off")
        .env("TEST_KEY", "good")
        .env_remove("AGENTOS_DATABASE_URL")
        .env_remove("AGENTOS_MODEL")
        .output()
        .await
        .unwrap();
    let said = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8_lossy(&said).into_owned(),
    )
}

// spec: agentos-code.R-027
#[tokio::test]
async fn a_run_goes_on_with_the_last_conversation_of_its_own_folder() {
    let asked = Asked::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let answer = {
        let asked = asked.clone();
        move |body: String| model(asked.clone(), body)
    };
    let app = axum::Router::new().fallback(axum::routing::post(answer));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let home = tempfile::tempdir().unwrap();
    let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let config = json!({
        "model": "test/any",
        "sessions": { "db": home.path().join("shared.sqlite3") },
        "providers": { "test": {
            "type": "openai-compatible", "baseURL": format!("http://{address}/v1"),
            "apiKeyEnv": "TEST_KEY",
        } },
    });
    for folder in [&one, &two] {
        std::fs::write(folder.path().join("agentos.jsonc"), config.to_string()).unwrap();
    }
    let last_asked = || {
        let asked = asked.lock().unwrap();
        let body: Value = serde_json::from_str(asked.last().unwrap()).unwrap();
        body["messages"].to_string()
    };

    // Nothing to go on with is an error, and the model is not asked.
    let (ok, said) = run(home.path(), one.path(), &["-c", "again"]).await;
    assert!(!ok && said.contains("no earlier conversation"), "{said}");
    assert!(asked.lock().unwrap().is_empty());

    assert!(run(home.path(), one.path(), &["the apple"]).await.0);
    // Newer in the same database: of another folder, and of a program.
    assert!(run(home.path(), two.path(), &["the pear"]).await.0);
    let by_program = ["--output-format", "json", "the plum"];
    assert!(run(home.path(), one.path(), &by_program).await.0);

    let (ok, said) = run(home.path(), one.path(), &["--continue", "and now"]).await;
    assert!(ok, "{said}");
    let messages = last_asked();
    assert!(messages.contains("the apple") && messages.contains("and now"));
    assert!(!messages.contains("the pear") && !messages.contains("the plum"));

    // It stays the last one.
    assert!(run(home.path(), one.path(), &["-c", "once more"]).await.0);
    let messages = last_asked();
    assert!(messages.contains("the apple") && messages.contains("and now"));
}
