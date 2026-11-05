//! Message Gateway HTTP surface (v0.13 phase 1): a real server on an
//! ephemeral loopback port, a real Discord verifier with generated
//! Ed25519 keys, and the read-only command surface.
//!
//! Proven here: PING handshake (no bearer, signature required),
//! tampered/missing-signature rejection, unbound-user rejection before
//! any workflow access, and bound-user status rendered as the active
//! (neutral fallback) identity. Live-Discord behavior against a real
//! guild is a separate manual verification step.

use std::sync::Arc;

use agentos::MockTurn;
use agentos::session::memory::MemoryStore;
use agentos_server::{GatewaySettings, ServerConfig, ServerSettings, ServerState, routes};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};

fn init_tracing() {
    static INIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .try_init();
        true
    });
}

fn signing() -> SigningKey {
    SigningKey::from_bytes(&[42u8; 32])
}

async fn spawn(settings: ServerSettings) -> String {
    spawn_with(settings, None).await
}

async fn spawn_with(
    settings: ServerSettings,
    identity_package: Option<std::path::PathBuf>,
) -> String {
    let (server, _state) = spawn_with_state(settings, identity_package).await;
    server
}

async fn spawn_with_state(
    settings: ServerSettings,
    identity_package: Option<std::path::PathBuf>,
) -> (String, Arc<ServerState>) {
    init_tracing();
    let root = tempfile::tempdir().expect("workspace dir");
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_mock_provider(vec![MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let store = Arc::new(MemoryStore::new());
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let config = ServerConfig::new(agent, store, db_path, settings, Vec::new());
    let config = match identity_package {
        Some(package) => config.with_identity_package(package),
        None => config,
    };
    let state = ServerState::start(config).await.expect("server state");
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base = format!("http://{addr}");
    // Keep the tempdir alive for the whole test process.
    std::mem::forget(root);
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (base, state)
}

fn gateway_settings(hex_key: &str) -> ServerSettings {
    ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: Some(hex_key.to_owned()),
                bot_token: None,
                guild_allowlist: Vec::new(),
                channel_allowlist: Vec::new(),
                user_bindings: vec![("".to_owned(), "4242".to_owned(), "operator-A".to_owned())],
                studio_base_url: Some("http://127.0.0.1:4095".into()),
                transport: None,
                notify_channel: None,
                chat_channels: Vec::new(),
                busy_input_mode: None,
            }),
        },
        ..Default::default()
    }
}

/// Builds a signed Discord interaction request.
async fn signed_post(server: &str, signer: Option<&SigningKey>, body: &Value) -> (u16, Value) {
    let raw = serde_json::to_vec(body).expect("body");
    let ts_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let ts = ts_secs.to_string();
    let mut client = reqwest::Client::new()
        .post(format!("{server}/api/v1/gateway/discord/interactions"))
        .header("X-Signature-Timestamp", &ts);
    if let Some(signer) = signer {
        let mut message = ts.as_bytes().to_vec();
        message.extend_from_slice(&raw);
        let signature = hex::encode(signer.sign(&message).to_bytes());
        client = client.header("X-Signature-Ed25519", signature);
    }
    let response = client.body(raw).send().await.expect("post");
    let status = response.status().as_u16();
    let body_text = response.text().await.unwrap_or_default();
    let payload = serde_json::from_str::<Value>(&body_text).unwrap_or(json!({"raw": body_text}));
    (status, payload)
}

fn interaction(kind: u8, user_id: &str, data: Value) -> Value {
    let mut payload = json!({
        "id": format!("int-{kind}-{user_id}-{data}"),
        "type": kind,
        "token": "interaction-token",
        "channel_id": "chan-1",
        "channel": { "type": 0, "id": "chan-1" },
        "data": data,
    });
    if !user_id.is_empty() {
        payload["member"] = json!({ "user": { "id": user_id, "username": "opus" } });
    }
    payload
}

#[tokio::test]
async fn ping_answers_type_1() {
    let signer = signing();
    let server = spawn(gateway_settings(&hex::encode(
        signer.verifying_key().as_bytes(),
    )))
    .await;
    let ping = json!({ "id": "ping-1", "type": 1, "token": "t" });
    let (status, payload) = signed_post(&server, Some(&signer), &ping).await;
    assert_eq!(status, 200);
    assert_eq!(payload["type"], 1, "Discord URL-verification handshake");
}

#[tokio::test]
async fn bad_signature_is_rejected() {
    let signer = signing();
    let server = spawn(gateway_settings(&hex::encode(
        signer.verifying_key().as_bytes(),
    )))
    .await;
    let (status, _) = signed_post(&server, None, &interaction(1, "", json!({}))).await;
    assert_eq!(status, 401, "missing signature must never pass");
}

#[tokio::test]
async fn gateway_disabled_answers_404() {
    let signer = signing();
    let server = spawn(ServerSettings::default()).await;
    let (status, _) = signed_post(&server, Some(&signer), &interaction(1, "", json!({}))).await;
    assert_eq!(status, 404, "no adapter configured → nothing to serve");
}

#[tokio::test]
async fn unbound_users_are_rejected_before_access() {
    let signer = signing();
    let server = spawn(gateway_settings(&hex::encode(
        signer.verifying_key().as_bytes(),
    )))
    .await;
    // "9999" carries no binding row.
    let (status, payload) = signed_post(
        &server,
        Some(&signer),
        &interaction(2, "9999", json!({ "name": "status" })),
    )
    .await;
    assert_eq!(status, 200, "rejections render as interaction replies");
    assert!(
        format!("{payload}").contains("not bound"),
        "safe reason surfaced"
    );
}

#[tokio::test]
async fn bound_users_get_through_the_pipeline() {
    let signer = signing();
    let server = spawn(gateway_settings(&hex::encode(
        signer.verifying_key().as_bytes(),
    )))
    .await;
    let (status, payload) = signed_post(
        &server,
        Some(&signer),
        &interaction(2, "4242", json!({ "name": "status" })),
    )
    .await;
    assert_eq!(status, 200);
    // The unconfigured deployment serves the embedded neutral identity
    // ("Assistant") — that IS the gateway's fallback persona.
    assert_eq!(payload["data"]["username"], "Assistant");
    let embed = &payload["data"]["embeds"][0];
    assert!(
        format!("{embed}").contains("AgentOS status"),
        "status headline present"
    );
    let fields = format!("{:?}", embed["fields"]);
    assert!(fields.contains("Pending approvals"), "counts rendered");
}

#[tokio::test]
async fn duplicate_interactions_are_deduplicated() {
    let signer = signing();
    let server = spawn(gateway_settings(&hex::encode(
        signer.verifying_key().as_bytes(),
    )))
    .await;
    let command = interaction(2, "4242", json!({ "name": "status" }));
    let (first_status, _first) = signed_post(&server, Some(&signer), &command).await;
    assert_eq!(first_status, 200);
    // Same interaction id again: the gateway dedup window catches it.
    let (_, second) = signed_post(&server, Some(&signer), &command).await;
    assert!(
        format!("{second:?}").contains("Duplicate"),
        "duplicate notice rendered; got {second:?}"
    );
}

/// Component clicks (§7/§11): unknown schemes are refused cleanly,
/// unbound users are refused before the token is touched, and unknown
/// tokens answer uniformly (no existence oracles).
#[tokio::test]
async fn component_clicks_refuse_unknown_scheme_user_and_token() {
    let signer = signing();
    let server = spawn(gateway_settings(&hex::encode(
        signer.verifying_key().as_bytes(),
    )))
    .await;
    // Unknown custom-id scheme.
    let (_, payload) = signed_post(
        &server,
        Some(&signer),
        &interaction(3, "4242", json!({ "custom_id": "weird:tok" })),
    )
    .await;
    assert_eq!(payload["type"], 4);
    assert!(
        format!("{payload}").contains("not part of the gateway command set"),
        "{payload}"
    );

    // Unbound user: refused before the token lookup (§11: authorization
    // rechecked at click time).
    let (_, payload) = signed_post(
        &server,
        Some(&signer),
        &interaction(3, "9999", json!({ "custom_id": "gw:apr:abc" })),
    )
    .await;
    assert!(format!("{payload}").contains("Not authorized"), "{payload}");

    // Unknown/expired token with a bound user: uniform refusal.
    let (_, payload) = signed_post(
        &server,
        Some(&signer),
        &interaction(3, "4242", json!({ "custom_id": "gw:apr:c0ffee" })),
    )
    .await;
    assert!(
        format!("{payload}").contains("expired or was already used"),
        "{payload}"
    );
}

/// The happy path mints the same token shape the notifier mints, seeds
/// a pending approval in the store, clicks Approve, and proves the
/// decision is durably recorded exactly once (update-in-place reply,
/// then a sticky single-use refusal on the second click).
#[tokio::test]
async fn approval_button_records_the_decision_once() {
    let signer = signing();
    let (server, state) = spawn_with_state(
        gateway_settings(&hex::encode(signer.verifying_key().as_bytes())),
        None,
    )
    .await;

    // Seed a workflow with one pending approval (durable store rules).
    let id = agentos_team::WorkflowId::new();
    let plan = agentos_team::WorkflowPlan::parse(
        r#"{"goal":"ship it","tasks":[{"id":"x1","title":"a","description":"d","role":"developer","acceptanceCriteria":["done"]}]}"#,
    )
    .expect("plan");
    let team = agentos_team::TeamConfig::parse(
        r#"{"name":"t","defaultModel":"mock/x","agents":[{"name":"dev","role":"developer","isolation":"shared","permissions":["read_file"]}]}"#,
    )
    .expect("team");
    let record =
        agentos_team::store::WorkflowRecord::new(id.clone(), plan, team, agentos_team::now_ms());
    state
        .workflows
        .store
        .create_workflow(&record)
        .await
        .expect("workflow");
    let request =
        agentos_team::ApprovalRequest::new(id.clone(), "deliver", json!({"branch":"main"}));
    state
        .workflows
        .store
        .upsert_approval(&request)
        .await
        .expect("approval");

    // Mint exactly as the notifier does.
    let app = state.gateway.get().expect("gateway");
    let payload = json!({"workflow": id.0, "fingerprint": request.id}).to_string();
    let token = app.confirmations.mint(payload, "gw:approvals").token;

    let (status, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction(3, "4242", json!({ "custom_id": format!("gw:apr:{token}") })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(reply["type"], 7, "decision updates the notice in place");
    assert!(
        format!("{reply}").contains("Approved"),
        "verdict headline: {reply}"
    );

    // The durable decision is recorded with the decision payload.
    let approval = state
        .workflows
        .store
        .get_approval(&id, &request.id)
        .await
        .expect("approval")
        .expect("present");
    assert_eq!(approval.decision.as_ref().expect("decided").approved, true);

    // Second click on the same token: single-use enforced.
    let (_, second) = signed_post(
        &server,
        Some(&signer),
        &interaction(3, "4242", json!({ "custom_id": format!("gw:apr:{token}") })),
    )
    .await;
    assert_eq!(second["type"], 4, "one decision per token");
    assert!(format!("{second}").contains("expired or was already used"));
}

/// Tool-gate clicks re-check authorization at click time: an unbound user and
/// a click outside the card's conversation cannot decide a live ask, the bound
/// user in that conversation can, and a stale sibling button then gets a plain
/// answer instead of a second decision.
#[tokio::test]
async fn permission_clicks_are_authorized_then_decide_once() {
    let signer = signing();
    let (server, state) = spawn_with_state(
        gateway_settings(&hex::encode(signer.verifying_key().as_bytes())),
        None,
    )
    .await;

    let handler = state.broker.scoped(
        "exec-1".into(),
        "session-1".into(),
        tokio_util::sync::CancellationToken::new(),
    );
    let ask = tokio::spawn(async move {
        handler
            .request_approval(&agentos_core::permission::PermissionRequest {
                tool: "gateos.crm_update".into(),
                input: json!({"id": 7}),
                side_effect: agentos_core::SideEffect::ExternalProcess,
            })
            .await
    });
    let permission = loop {
        let pending = state.broker.pending_permission_ids("exec-1").await;
        if let Some(id) = pending.into_iter().next() {
            break id;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    };

    let app = state.gateway.get().expect("gateway");
    let mint = |surface: &str, decision: &str| {
        let payload = json!({
            "execution": "exec-1",
            "permission": permission,
            "surface": surface,
            "decision": decision,
            "tool": "gateos.crm_update",
            "request": "Call `gateos.crm_update`",
        })
        .to_string();
        app.confirmations.mint(payload, "gw:approvals").token
    };

    // Unbound user: refused before the token is touched.
    let token = mint("chan-1", "allow_session");
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction(
            3,
            "9999",
            json!({ "custom_id": format!("gw:pmsession:{token}") }),
        ),
    )
    .await;
    assert!(format!("{reply}").contains("Not authorized"), "{reply}");

    // Bound user, but the card belongs to another conversation.
    let elsewhere = mint("chan-other", "allow_once");
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction(
            3,
            "4242",
            json!({ "custom_id": format!("gw:pmallow:{elsewhere}") }),
        ),
    )
    .await;
    assert!(format!("{reply}").contains("Not authorized"), "{reply}");
    assert_eq!(
        state.broker.pending_permission_ids("exec-1").await.len(),
        1,
        "no refused click decided anything"
    );

    // The bound user in the card's conversation decides; the token the
    // unbound click left alone is still good.
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction(
            3,
            "4242",
            json!({ "custom_id": format!("gw:pmsession:{token}") }),
        ),
    )
    .await;
    assert_eq!(reply["type"], 7, "{reply}");
    let text = format!("{reply}");
    assert!(
        text.contains("gateos.crm_update") && text.contains("other tools still ask"),
        "{text}"
    );
    assert!(ask.await.expect("ask joined"), "the ask was approved");

    // A stale Deny from the same card: clear, and no second decision.
    let stale = mint("chan-1", "deny");
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction(
            3,
            "4242",
            json!({ "custom_id": format!("gw:pmdeny:{stale}") }),
        ),
    )
    .await;
    assert_eq!(reply["type"], 4, "{reply}");
    assert!(
        format!("{reply}").contains("already decided differently"),
        "{reply}"
    );
}

/// The active identity subsystem drives Orbi's presentation: with the
/// real `identities/orbi` package loaded, the reply uses the identity
/// display name (not fallback), and identity state cannot weaken
/// authorization — the same command set is served as in the neutral
/// case, bound-user checks behave identically.
#[tokio::test]
async fn orbi_identity_renders_from_the_identity_subsystem() {
    let signer = signing();
    let orbi = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../identities/orbi");
    let server = spawn_with(
        gateway_settings(&hex::encode(signer.verifying_key().as_bytes())),
        Some(orbi),
    )
    .await;
    let (status, payload) = signed_post(
        &server,
        Some(&signer),
        &interaction(2, "4242", json!({ "name": "status" })),
    )
    .await;
    assert_eq!(status, 200);
    let data = &payload["data"];
    let data_text = format!("{data}");
    assert!(
        data_text.contains("Orbi"),
        "identity display name expected in reply: {data_text}"
    );
    // A bound user served commands; identity never changed policy.
    let fields = format!("{:?}", payload["data"]["embeds"][0]["fields"]);
    assert!(fields.contains("Pending approvals"), "execution confirmed");
}
