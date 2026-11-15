//! Read-only gateway administration endpoints over a real server:
//! settings (secrets redacted), health, the gateway audit read API, and
//! the test message that goes through the outbox. A fake Discord REST
//! stands in for the platform.
//!
//! Not covered here: the WebSocket transport fields of the health
//! report (the socket would dial Discord); the socket bookkeeping is
//! unit-tested in `agentos-gateway-discord/src/gateway_ws.rs`.

use std::sync::Arc;

use agentos::MockTurn;
use agentos::session::memory::MemoryStore;
use agentos_server::quiet_hours::QuietHours;
use agentos_server::{
    DiscordGatewaySettings, GatewaySettings, ServerConfig, ServerSettings, ServerState, routes,
};
use serde_json::{Value, json};

type Posted = Arc<std::sync::Mutex<Vec<Value>>>;

const BOT_TOKEN: &str = "BOTTOKEN.secret-value-never-shown-7f3a";
const PUBLIC_KEY: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

/// Fake Discord REST: message create answers 200 with an id.
async fn fake_rest(posted: Posted) -> String {
    let route = axum::routing::post(
        async move |axum::extract::Path(channel_id): axum::extract::Path<String>,
                    axum::Json(payload): axum::Json<Value>| {
            let mut posted = posted.lock().expect("posted");
            posted.push(json!({ "channel_id": channel_id, "payload": payload }));
            axum::Json(json!({ "id": format!("m-{}", posted.len()) }))
        },
    );
    let router = axum::Router::new().route("/channels/{channel_id}/messages", route);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });
    format!("http://{addr}")
}

async fn spawn(discord: Option<DiscordGatewaySettings>) -> (String, Arc<ServerState>) {
    spawn_with(discord, false).await
}

/// `backup` turns on SQLite snapshots of the execution database into
/// `<workspace>/.agentos/backups`.
async fn spawn_with(
    discord: Option<DiscordGatewaySettings>,
    backup: bool,
) -> (String, Arc<ServerState>) {
    let root = tempfile::tempdir().expect("workspace dir");
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_mock_provider(vec![MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let settings = ServerSettings {
        gateway: GatewaySettings { discord },
        ..Default::default()
    };
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let mut config = ServerConfig::new(
        agent,
        Arc::new(MemoryStore::new()),
        db_path.clone(),
        settings,
        Vec::new(),
    );
    if backup {
        config = config.with_backup(agentos_server::backup::BackupSettings {
            enabled: true,
            directory: root.path().join(".agentos").join("backups"),
            interval: std::time::Duration::from_secs(6 * 3600),
            keep: 14,
            sources: vec![agentos_server::backup::BackupSource {
                name: "sessions".into(),
                path: db_path,
            }],
        });
    }
    let state = ServerState::start(config).await.expect("server state");
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    std::mem::forget(root);
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (base, state)
}

async fn get(server: &str, path: &str) -> (u16, String) {
    let response = reqwest::get(format!("{server}{path}")).await.expect("get");
    let status = response.status().as_u16();
    (status, response.text().await.expect("body"))
}

async fn get_json(server: &str, path: &str) -> (u16, Value) {
    let (status, body) = get(server, path).await;
    (status, serde_json::from_str(&body).expect("json body"))
}

async fn post_test_message(server: &str, body: Option<Value>) -> (u16, Value) {
    let mut request = reqwest::Client::new().post(format!("{server}/api/v1/gateway/test-message"));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("post");
    let status = response.status().as_u16();
    (status, response.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn without_a_gateway_settings_and_health_say_not_configured() {
    let (server, state) = spawn(None).await;

    let (status, settings) = get_json(&server, "/api/v1/gateway/settings").await;
    assert_eq!(status, 200);
    assert_eq!(settings, json!({ "configured": false }));
    let (status, health) = get_json(&server, "/api/v1/gateway/health").await;
    assert_eq!(status, 200);
    assert_eq!(health, json!({ "configured": false }));

    let (status, body) = post_test_message(&server, None).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "gateway_not_configured");

    // The audit read works without a gateway; only `gateway` is served.
    state
        .executions
        .audit("gateway", "local", None, None, "status", Some(&json!({})))
        .await
        .expect("audit");
    let (status, page) = get_json(&server, "/api/v1/audit").await;
    assert_eq!(status, 200);
    assert_eq!(page["items"].as_array().map(Vec::len), Some(1));
    let (status, body) = get_json(&server, "/api/v1/audit?category=permission").await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], "bad_request");
}

/// One test: the REST stand-in is injected through a process-global env
/// var that every gateway server in this binary reads at start.
#[tokio::test]
async fn configured_gateway_settings_health_audit_and_test_message() {
    let posted: Posted = Arc::default();
    let rest = fake_rest(posted.clone()).await;
    // SAFETY: set before any gateway server reads it; the other test in
    // this binary configures no gateway and never reads it.
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest) };

    let full = DiscordGatewaySettings {
        application_id: Some("app-1".into()),
        public_key: Some(PUBLIC_KEY.into()),
        bot_token: Some(BOT_TOKEN.into()),
        guild_allowlist: vec!["guild-1".into()],
        channel_allowlist: vec!["chan-allowed".into()],
        user_bindings: vec![
            (String::new(), "u-1".into(), "alice".into()),
            ("app-1".into(), "u-2".into(), "bob".into()),
        ],
        principal_tools: Default::default(),
        peer_bots: Vec::new(),
        shared_thread_sessions: false,
        extra_bots: Vec::new(),
        studio_base_url: Some("http://studio.local".into()),
        notify_channel: Some("chan-notify".into()),
        chat_channels: vec!["chan-chat".into()],
        busy_input_mode: Some("steer".into()),
        transport: None,
        // 00:00 to 00:01 UTC: closed for all but one minute a day.
        quiet_hours: Some(QuietHours::new(0, 1, 0)),
        locale: None,
        templates: Default::default(),
    };
    let (server, state) = spawn(Some(full)).await;

    // 1. Settings: effective values, secrets only as configured flags.
    let (status, raw) = get(&server, "/api/v1/gateway/settings").await;
    assert_eq!(status, 200);
    assert!(!raw.contains(BOT_TOKEN), "bot token leaked: {raw}");
    assert!(!raw.contains("BOTTOKEN"), "bot token prefix leaked: {raw}");
    assert!(!raw.contains(&PUBLIC_KEY[..16]), "public key leaked: {raw}");
    let settings: Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(settings["configured"], true);
    assert_eq!(settings["install"]["applicationId"], "app-1");
    assert_eq!(settings["install"]["transport"], "interactions");
    assert_eq!(
        settings["install"]["botToken"],
        json!({ "configured": true })
    );
    assert_eq!(
        settings["install"]["publicKey"],
        json!({ "configured": true })
    );
    assert_eq!(settings["access"]["guildAllowlist"], json!(["guild-1"]));
    assert_eq!(
        settings["access"]["channelAllowlist"],
        json!(["chan-allowed"])
    );
    assert_eq!(settings["access"]["chatChannels"], json!(["chan-chat"]));
    assert_eq!(settings["access"]["busyInputMode"], "steer");
    assert_eq!(
        settings["access"]["userBindings"],
        json!([
            { "installationId": null, "externalUserId": "u-1", "principal": "alice" },
            { "installationId": "app-1", "externalUserId": "u-2", "principal": "bob" },
        ])
    );
    let notifications = &settings["notifications"];
    assert_eq!(notifications["notifyChannel"], "chan-notify");
    assert_eq!(notifications["quietHours"]["start"], "00:00");
    assert_eq!(notifications["quietHours"]["end"], "00:01");
    assert_eq!(notifications["quietHours"]["utcOffset"], "+00:00");
    assert!(notifications["quietHours"]["openNow"].is_boolean());
    let held: Vec<&str> = notifications["subscriptions"]
        .as_array()
        .expect("subscriptions")
        .iter()
        .filter(|row| row["quietHours"] == "held")
        .filter_map(|row| row["event"].as_str())
        .collect();
    assert_eq!(held, ["workflow_completed", "gate_failed"]);

    // 2. Health: interactions transport has no socket; counts per state.
    let (status, health) = get_json(&server, "/api/v1/gateway/health").await;
    assert_eq!(status, 200);
    assert_eq!(health["configured"], true);
    assert_eq!(health["transport"], "interactions");
    assert!(health["websocket"].is_null());
    assert_eq!(health["commandSync"], json!([]));
    for name in [
        "pending",
        "sending",
        "held",
        "delivered",
        "digested",
        "dead",
    ] {
        assert!(health["outbox"]["counts"][name].is_u64(), "{health}");
    }
    assert_eq!(health["notifier"]["notifyChannelConfigured"], true);
    assert!(health["notifier"]["running"].is_boolean());

    // 3. Test message: validated, queued through the outbox, delivered.
    let too_long = "x".repeat(501);
    let (status, body) = post_test_message(&server, Some(json!({ "text": too_long }))).await;
    assert_eq!(status, 400, "{body}");
    let (status, accepted) =
        post_test_message(&server, Some(json!({ "text": "hello from the test" }))).await;
    assert_eq!(status, 202, "{accepted}");
    let id = accepted["id"].as_i64().expect("row id");
    assert_eq!(accepted["channelId"], "chan-notify");
    let mut delivered = Value::Null;
    for _ in 0..200 {
        let (_, page) = get_json(&server, "/api/v1/gateway/deliveries").await;
        if let Some(row) = page["items"]
            .as_array()
            .and_then(|items| items.iter().find(|row| row["id"] == id))
            .filter(|row| row["state"] == "delivered")
        {
            delivered = row.clone();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(delivered["kind"], "test", "test message never delivered");
    assert_eq!(delivered["severity"], "information");
    assert_eq!(delivered["summary"], "AgentOS test message");
    {
        let posted = posted.lock().expect("posted");
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0]["channel_id"], "chan-notify");
        assert!(
            posted[0]["payload"]
                .to_string()
                .contains("hello from the test"),
            "{}",
            posted[0]
        );
    }

    // 4. Audit: the test message row, then paging with a cursor.
    let (status, page) = get_json(&server, "/api/v1/audit?category=gateway").await;
    assert_eq!(status, 200);
    let first = &page["items"][0];
    assert_eq!(first["action"], "test_message");
    assert_eq!(first["actor"], "local");
    assert_eq!(first["category"], "gateway");
    assert_eq!(
        first["detail"],
        json!({ "channel": "chan-notify", "delivery": id })
    );
    for action in ["a1", "a2", "a3"] {
        state
            .executions
            .audit("gateway", "local", None, None, action, None)
            .await
            .expect("audit");
    }
    state
        .executions
        .audit("permission", "client", None, None, "hidden", None)
        .await
        .expect("audit");
    let (_, page) = get_json(&server, "/api/v1/audit?limit=2").await;
    let actions: Vec<&str> = page["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|row| row["action"].as_str())
        .collect();
    assert_eq!(actions, ["a3", "a2"]);
    let cursor = page["nextBefore"].as_i64().expect("next cursor");
    let (_, page) = get_json(&server, &format!("/api/v1/audit?limit=2&before={cursor}")).await;
    let actions: Vec<&str> = page["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter_map(|row| row["action"].as_str())
        .collect();
    assert_eq!(actions, ["a1", "test_message"]);
    let (_, page) = get_json(&server, "/api/v1/audit?limit=200").await;
    assert!(page["nextBefore"].is_null());
    assert!(
        page["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|row| row["category"] == "gateway")
    );
    let (status, raw) = get(&server, "/api/v1/audit?limit=200").await;
    assert_eq!(status, 200);
    assert!(!raw.contains(BOT_TOKEN));

    // 5. Without a notify channel the test message is refused (409).
    let (server, _state) = spawn(Some(DiscordGatewaySettings {
        application_id: Some("app-2".into()),
        ..Default::default()
    }))
    .await;
    let (status, body) = post_test_message(&server, None).await;
    assert_eq!(status, 409);
    assert_eq!(body["error"]["code"], "notify_channel_missing");
    let (_, settings) = get_json(&server, "/api/v1/gateway/settings").await;
    assert_eq!(
        settings["install"]["botToken"],
        json!({ "configured": false })
    );
    assert!(settings["notifications"]["quietHours"].is_null());
    let (_, health) = get_json(&server, "/api/v1/gateway/health").await;
    assert_eq!(health["notifier"]["running"], false);
    assert_eq!(health["backup"], json!({ "enabled": false }));
}

#[tokio::test]
async fn health_reports_the_sqlite_backups() {
    let (server, state) = spawn_with(
        Some(DiscordGatewaySettings {
            application_id: Some("app-1".into()),
            ..Default::default()
        }),
        true,
    )
    .await;

    // No set exists, so the scheduler writes one at startup.
    let mut backup = Value::Null;
    for _ in 0..200 {
        let (status, health) = get_json(&server, "/api/v1/gateway/health").await;
        assert_eq!(status, 200);
        backup = health["backup"].clone();
        if backup["goodSets"] == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(backup["enabled"], true, "{backup}");
    assert_eq!(backup["sets"], 1, "{backup}");
    assert_eq!(backup["goodSets"], 1, "{backup}");
    assert_eq!(backup["keep"], 14);
    assert_eq!(backup["intervalMs"], 6 * 3600 * 1000);
    assert!(backup["lastSuccessMs"].is_u64(), "{backup}");
    assert!(backup["lastAttemptMs"].is_u64(), "{backup}");
    assert!(backup["lastError"].is_null(), "{backup}");
    assert_eq!(backup["overdue"], false);

    let directory = std::path::PathBuf::from(backup["directory"].as_str().expect("directory"));
    let sets = agentos_server::backup::list_sets(&directory)
        .await
        .expect("sets");
    assert_eq!(sets.len(), 1);
    let reports = agentos_server::backup::verify_set(&sets[0].path)
        .await
        .expect("manifest");
    assert_eq!(reports.len(), 1);
    assert!(
        reports[0].ok && reports[0].name == "sessions",
        "{reports:?}"
    );
    state.shutdown().await;
}
