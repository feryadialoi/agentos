//! `agentos run --output-format json`, as another program reads it.

use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde_json::{Value, json};

/// Says "hello", or refuses a key it does not know.
async fn model(headers: HeaderMap) -> axum::response::Response {
    if headers["authorization"] != "Bearer good" {
        return (StatusCode::UNAUTHORIZED, "who are you").into_response();
    }
    let events = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,",
        "\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\n",
        "data: [DONE]\n\n",
    );
    ([("content-type", "text/event-stream")], events).into_response()
}

async fn run(folder: &std::path::Path, key: &str, arguments: &[&str]) -> (Vec<Value>, bool) {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_agentos"))
        .args(["run", "--output-format", "json"])
        .args(arguments)
        .current_dir(folder)
        .env("HOME", folder)
        .env("AGENTOS_USER_CONFIG", "")
        .env("RUST_LOG", "off")
        .env("TEST_KEY", key)
        .env_remove("AGENTOS_DATABASE_URL")
        .env_remove("AGENTOS_MODEL")
        .output()
        .await
        .unwrap();
    let printed = String::from_utf8(output.stdout).unwrap();
    let lines = printed.lines().map(|line| {
        serde_json::from_str(line).unwrap_or_else(|_| panic!("not an event: {line:?}"))
    });
    (lines.collect(), output.status.success())
}

// spec: harness-scoreboard.R-009
#[tokio::test]
async fn every_line_is_an_event_and_the_last_one_is_the_result() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(axum::routing::post(model));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let dir = tempfile::tempdir().unwrap();
    let config = json!({
        "model": "test/any",
        "providers": { "test": {
            "type": "openai-compatible", "baseURL": format!("http://{address}/v1"),
            "apiKeyEnv": "TEST_KEY",
        } },
    });
    std::fs::write(dir.path().join("agentos.jsonc"), config.to_string()).unwrap();
    // Not read: AGENTOS_USER_CONFIG is empty. Its permissions would clash.
    let global = dir.path().join(".config/agentos");
    std::fs::create_dir_all(&global).unwrap();
    std::fs::write(global.join("agentos.jsonc"), "not a configuration").unwrap();

    let (events, ok) = run(dir.path(), "good", &["hi"]).await;
    assert!(ok, "{events:?}");
    assert!(events.iter().any(|event| event["type"] == "run_started"));
    let result = events.last().unwrap();
    assert_eq!(
        (&result["type"], &result["text"]),
        (&json!("result"), &json!("hello"))
    );
    let usage = json!({ "input_tokens": 11, "output_tokens": 7, "cached_input_tokens": 4 });
    assert_eq!(result["usage"], usage);

    // The session it names can be continued.
    let session = result["session_id"].as_str().unwrap();
    let (events, ok) = run(dir.path(), "good", &["--session", session, "again"]).await;
    assert!(ok);
    assert_eq!(events.last().unwrap()["session_id"], session);

    let (events, ok) = run(dir.path(), "bad", &["hi"]).await;
    let result = events.last().unwrap();
    assert!(!ok && result["error"].is_string());
    assert_eq!(result["error_kind"], "account", "{result}");
}
