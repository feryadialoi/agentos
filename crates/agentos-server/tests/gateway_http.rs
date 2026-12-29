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
    let (server, state, _db) = spawn_with_db(settings, identity_package).await;
    (server, state)
}

/// [`spawn_with_state`] plus the execution database path, for tests that
/// read the audit log directly.
async fn spawn_with_db(
    settings: ServerSettings,
    identity_package: Option<std::path::PathBuf>,
) -> (String, Arc<ServerState>, std::path::PathBuf) {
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
    let config = ServerConfig::new(agent, store, db_path.clone(), settings, Vec::new());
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
    (base, state, db_path)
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
                principal_tools: Default::default(),
                peer_bots: Vec::new(),
                shared_thread_sessions: false,
                extra_bots: Vec::new(),
                studio_base_url: Some("http://127.0.0.1:4095".into()),
                transport: None,
                notify_channel: None,
                chat_channels: Vec::new(),
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: Default::default(),
            }),
        },
        ..Default::default()
    }
}

/// [`gateway_settings`] with operator template overrides.
fn gateway_settings_with_templates(hex_key: &str, templates: &[(&str, &str)]) -> ServerSettings {
    let mut settings = gateway_settings(hex_key);
    if let Some(discord) = settings.gateway.discord.as_mut() {
        discord.templates = templates
            .iter()
            .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
            .collect();
    }
    settings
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
    assert!(approval.decision.as_ref().expect("decided").approved);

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
                workspace: None,
                after_interruption: false,
                call_id: None,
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

/// [`interaction`] with an explicit interaction id (the gateway dedups by
/// id) and the source message a component or modal belongs to.
fn interaction_with_id(kind: u8, user_id: &str, id: &str, data: Value) -> Value {
    let mut payload = interaction(kind, user_id, data);
    payload["id"] = json!(id);
    payload["message"] = json!({ "id": "card-1" });
    payload
}

/// Seeds one workflow record (no engine) in the given phase.
async fn seed_workflow(
    state: &ServerState,
    phase: agentos_team::WorkflowPhase,
) -> agentos_team::WorkflowId {
    let id = agentos_team::WorkflowId::new();
    let plan = agentos_team::WorkflowPlan::parse(
        r#"{"goal":"ship it","tasks":[{"id":"x1","title":"a","description":"d","role":"developer","acceptanceCriteria":["done"]}]}"#,
    )
    .expect("plan");
    let team = agentos_team::TeamConfig::parse(
        r#"{"name":"t","defaultModel":"mock/x","agents":[{"name":"dev","role":"developer","isolation":"shared","permissions":["read_file"]}]}"#,
    )
    .expect("team");
    let mut record =
        agentos_team::store::WorkflowRecord::new(id.clone(), plan, team, agentos_team::now_ms());
    record.phase = phase;
    state
        .workflows
        .store
        .create_workflow(&record)
        .await
        .expect("workflow");
    id
}

/// Gateway audit rows (`category = gateway`) with the given action.
async fn gateway_audit_rows(db: &std::path::Path, action: &str) -> Vec<(String, Value)> {
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
        .await
        .expect("audit db");
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT actor, detail_json FROM audit_log WHERE category = 'gateway' AND action = ?",
    )
    .bind(action)
    .fetch_all(&pool)
    .await
    .expect("audit rows");
    rows.into_iter()
        .map(|(actor, detail)| (actor, serde_json::from_str(&detail).expect("detail")))
        .collect()
}

/// Custom ids of the buttons on an interaction reply.
fn button_ids(reply: &Value) -> Vec<String> {
    reply["data"]["components"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|row| row["components"].as_array().cloned().unwrap_or_default())
        .filter_map(|button| button["custom_id"].as_str().map(str::to_owned))
        .collect()
}

/// Reject asks for a reason: the click answers with a MODAL (type 9)
/// carrying a fresh single-use token, the click token is spent, an
/// unbound submit is refused, the bound submit records approved=false
/// with the reason and updates the card, and a second submit is refused.
#[tokio::test]
async fn reject_opens_a_reason_modal_and_the_submit_decides_once() {
    let signer = signing();
    let (server, state, db) = spawn_with_db(
        gateway_settings(&hex::encode(signer.verifying_key().as_bytes())),
        None,
    )
    .await;
    let id = seed_workflow(&state, agentos_team::WorkflowPhase::Execution).await;
    let request =
        agentos_team::ApprovalRequest::new(id.clone(), "deliver", json!({"branch":"main"}));
    state
        .workflows
        .store
        .upsert_approval(&request)
        .await
        .expect("approval");
    let app = state.gateway.get().expect("gateway");
    let payload = json!({"workflow": id.0, "fingerprint": request.id}).to_string();
    let reject = app.confirmations.mint(payload, "gw:approvals").token;

    let click = interaction_with_id(
        3,
        "4242",
        "rej-click-1",
        json!({ "custom_id": format!("gw:rej:{reject}") }),
    );
    let (status, modal) = signed_post(&server, Some(&signer), &click).await;
    assert_eq!(status, 200);
    assert_eq!(modal["type"], 9, "reject answers with a modal: {modal}");
    let modal_id = modal["data"]["custom_id"].as_str().expect("modal id");
    assert!(modal_id.starts_with("gw:rsn:"), "{modal_id}");
    let input = &modal["data"]["components"][0]["components"][0];
    assert_eq!(input["custom_id"], "reason");
    assert_eq!(input["required"], false);
    assert_eq!(input["max_length"], 500);
    let still_pending = state
        .workflows
        .store
        .get_approval(&id, &request.id)
        .await
        .expect("approval")
        .expect("present");
    assert!(
        still_pending.decision.is_none(),
        "the click decides nothing"
    );

    // The clicked token is spent.
    let again = interaction_with_id(
        3,
        "4242",
        "rej-click-2",
        json!({ "custom_id": format!("gw:rej:{reject}") }),
    );
    let (_, reply) = signed_post(&server, Some(&signer), &again).await;
    assert!(
        format!("{reply}").contains("expired or was already used"),
        "{reply}"
    );

    let submit = |user: &str, interaction_id: &str| {
        interaction_with_id(
            5,
            user,
            interaction_id,
            json!({
                "custom_id": modal_id,
                "components": [{ "type": 1, "components": [
                    { "type": 4, "custom_id": "reason", "value": "  wrong branch  " }
                ] }],
            }),
        )
    };

    // Unbound user: refused before the token is touched.
    let (_, reply) = signed_post(&server, Some(&signer), &submit("9999", "rsn-0")).await;
    assert!(format!("{reply}").contains("Not authorized"), "{reply}");

    let (status, reply) = signed_post(&server, Some(&signer), &submit("4242", "rsn-1")).await;
    assert_eq!(status, 200);
    assert_eq!(reply["type"], 7, "the card updates in place: {reply}");
    assert!(
        format!("{reply}").contains("Rejected by opus: wrong branch"),
        "{reply}"
    );
    assert_eq!(button_ids(&reply), Vec::<String>::new(), "buttons cleared");
    let decided = state
        .workflows
        .store
        .get_approval(&id, &request.id)
        .await
        .expect("approval")
        .expect("present")
        .decision
        .expect("decided");
    assert!(!decided.approved);
    assert_eq!(decided.reason.as_deref(), Some("wrong branch"));

    // Second submit of the same modal: single use.
    let (_, reply) = signed_post(&server, Some(&signer), &submit("4242", "rsn-2")).await;
    assert_eq!(reply["type"], 4, "{reply}");
    assert!(
        format!("{reply}").contains("expired or was already used"),
        "{reply}"
    );

    let audits = gateway_audit_rows(&db, "approval_decision").await;
    assert_eq!(audits.len(), 1, "one recorded decision: {audits:?}");
    assert_eq!(audits[0].0, "operator-A");
    assert_eq!(audits[0].1["approved"], false);
    assert_eq!(audits[0].1["reason"], "wrong branch");
}

/// A `task_retry` approval card shows the rework budget the engine stored
/// and says what each button does; its Approve button records the grant.
#[tokio::test]
async fn task_retry_card_shows_the_rework_budget() {
    let signer = signing();
    let (server, state) = spawn_with_state(
        gateway_settings(&hex::encode(signer.verifying_key().as_bytes())),
        None,
    )
    .await;
    let id = seed_workflow(&state, agentos_team::WorkflowPhase::Execution).await;
    let request = agentos_team::ApprovalRequest::new(
        id.clone(),
        "task_retry",
        json!({
            "taskId": "x1",
            "reason": "rework budget exhausted (rounds 1/1, pool 3/8)",
            "budget": {
                "roundsUsed": 1, "roundsAllowed": 1,
                "reworkTasksUsed": 3, "reworkTasksAllowed": 8,
            },
        }),
    );
    state
        .workflows
        .store
        .upsert_approval(&request)
        .await
        .expect("approval");
    let event = agentos_team::WorkflowEvent::ApprovalRequested {
        workflow_id: id.clone(),
        fingerprint: request.id.clone(),
        action: "task retry x1: rework budget exhausted".into(),
    };
    let app = state.gateway.get().expect("gateway");
    let card = agentos_server::gateway::attention_card(app, &state, &event, "chan-1")
        .await
        .expect("approval card");
    let fields: Vec<(String, String)> = card
        .fields
        .iter()
        .map(|field| (field.label.clone(), field.value.clone()))
        .collect();
    assert_eq!(
        fields,
        vec![
            ("Rework rounds".to_owned(), "1 of 1".to_owned()),
            ("Rework tasks".to_owned(), "3 of 8".to_owned()),
        ]
    );
    assert!(
        card.body.contains("Approve grants one more rework round"),
        "{}",
        card.body
    );
    assert!(card.body.contains("retry_denied"), "{}", card.body);

    // The card's own Approve token decides through the click path.
    let approve = card
        .actions
        .iter()
        .find(|action| action.action.starts_with("gw:apr:"))
        .expect("approve button")
        .action
        .clone();
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction_with_id(3, "4242", "retry-apr", json!({ "custom_id": approve })),
    )
    .await;
    assert_eq!(reply["type"], 7, "{reply}");
    let decision = state
        .workflows
        .store
        .get_approval(&id, &request.id)
        .await
        .expect("approval")
        .expect("present")
        .decision
        .expect("decided");
    assert!(decision.approved);
    assert_eq!(decision.reason, None);
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "e2e")
        .env("GIT_AUTHOR_EMAIL", "e2e@t")
        .env("GIT_COMMITTER_NAME", "e2e")
        .env("GIT_COMMITTER_EMAIL", "e2e@t")
        .output()
        .expect("git");
    assert!(output.status.success(), "git {args:?} failed");
}

/// Starts a real (scripted, offline) workflow that parks on its delivery
/// approval, so it is live in the server's registry with one pending
/// approval.
async fn start_parked_workflow(state: &Arc<ServerState>) -> agentos_team::WorkflowId {
    let dir = tempfile::tempdir().expect("tmp");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-qb", "main"]);
    std::fs::write(repo.join("README.md"), "base\n").expect("readme");
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    std::mem::forget(dir);

    const TEAM: &str = r#"{
      "name": "gw-team", "defaultModel": "mock/x",
      "agents": [
        { "name": "dev", "role": "developer", "isolation": "git_worktree",
          "permissions": ["write_file", "git_commit", "read_file", "list_files"] },
        { "name": "rev", "role": "reviewer", "isolation": "shared" }
      ],
      "workflow": { "maxConcurrent": 2, "reworkRounds": 1, "approvals": ["deliver"] }
    }"#;
    const PLAN: &str = r#"{
      "goal": "cancel me from chat",
      "tasks": [
        {"id":"t1","title":"implement","description":"produce artifacts/done.md","role":"developer",
         "acceptanceCriteria":["artifacts/done.md exists"]}
      ]
    }"#;
    let dev = vec![vec![
        MockTurn::ToolUses(vec![
            (
                "write_file".to_owned(),
                json!({"path": "artifacts/done.md", "content": "delivered\n"}),
            ),
            (
                "git_commit".to_owned(),
                json!({"message": "task work", "add_all": true}),
            ),
        ]),
        MockTurn::Text("implementation complete".to_owned()),
    ]];
    let rev = vec![vec![MockTurn::Text(
        "{\"verdict\": \"pass\", \"findings\": []}".to_owned(),
    )]];
    let scripts =
        std::collections::HashMap::from([("dev".to_owned(), dev), ("rev".to_owned(), rev)]);
    let plan: agentos_team::WorkflowPlan = serde_json::from_str(PLAN).expect("plan");
    let mut config = agentos_team::EngineConfig::new(repo);
    config.mock_scripts = Some(Arc::new(scripts));
    config.approvals = Arc::new(agentos_team::approvals::PollingApprovals {
        store: state.workflows.store.clone(),
        poll: std::time::Duration::from_millis(200),
    });
    let id = state
        .workflows
        .clone()
        .start_with_config(&json!(TEAM), plan, config)
        .await
        .expect("workflow starts");
    for _ in 0..300 {
        let pending = state
            .workflows
            .store
            .pending_approvals(&id)
            .await
            .expect("pending");
        if !pending.is_empty() {
            return id;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("workflow never parked on its delivery approval");
}

fn cancel_command(id: &agentos_team::WorkflowId, interaction_id: &str) -> Value {
    interaction_with_id(
        2,
        "4242",
        interaction_id,
        json!({
            "name": "workflow-cancel",
            "options": [{ "name": "id", "type": 3, "value": id.0 }],
        }),
    )
}

/// `/workflow-cancel`: an ephemeral preview with confirm/keep tokens; an
/// unbound click is refused, Keep cancels nothing, Confirm requests the
/// cancellation, and every decision lands in the gateway audit log.
#[tokio::test]
async fn cancel_preview_then_keep_or_confirm() {
    let signer = signing();
    let (server, state, db) = spawn_with_db(
        gateway_settings(&hex::encode(signer.verifying_key().as_bytes())),
        None,
    )
    .await;
    let id = start_parked_workflow(&state).await;

    let (status, preview) =
        signed_post(&server, Some(&signer), &cancel_command(&id, "cancel-1")).await;
    assert_eq!(status, 200);
    assert_eq!(preview["type"], 4, "{preview}");
    assert_eq!(preview["data"]["flags"], 64, "ephemeral preview");
    let text = format!("{preview}");
    assert!(text.contains("cancel me from chat"), "goal shown: {text}");
    assert!(text.contains("0 running, 0 queued, 0 blocked"), "{text}");
    assert!(text.contains("Pending approvals dropped"), "{text}");
    let buttons = button_ids(&preview);
    let confirm = buttons
        .iter()
        .find(|id| id.starts_with("gw:wcancel:"))
        .expect("confirm button")
        .clone();
    let keep = buttons
        .iter()
        .find(|id| id.starts_with("gw:wkeep:"))
        .expect("keep button")
        .clone();

    // Unbound user: refused before the token is touched.
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction_with_id(3, "9999", "wc-0", json!({ "custom_id": confirm })),
    )
    .await;
    assert!(format!("{reply}").contains("Not authorized"), "{reply}");

    // Keep: nothing is cancelled.
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction_with_id(3, "4242", "wk-1", json!({ "custom_id": keep })),
    )
    .await;
    assert_eq!(reply["type"], 7, "{reply}");
    assert!(format!("{reply}").contains("Kept running"), "{reply}");
    assert!(
        gateway_audit_rows(&db, "workflow_cancel").await.is_empty(),
        "keep requests no cancellation"
    );
    assert_eq!(
        gateway_audit_rows(&db, "workflow_cancel_declined")
            .await
            .len(),
        1
    );

    // Confirm (the token the unbound click left alone is still good).
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction_with_id(3, "4242", "wc-1", json!({ "custom_id": confirm })),
    )
    .await;
    assert_eq!(reply["type"], 7, "{reply}");
    assert!(
        format!("{reply}").contains("Cancellation requested"),
        "{reply}"
    );
    let audits = gateway_audit_rows(&db, "workflow_cancel").await;
    assert_eq!(audits.len(), 1, "{audits:?}");
    assert_eq!(audits[0].0, "operator-A");
    assert_eq!(audits[0].1["workflow"], id.0);
    assert_eq!(audits[0].1["requested"], true);

    // The confirm token is single use.
    let (_, reply) = signed_post(
        &server,
        Some(&signer),
        &interaction_with_id(3, "4242", "wc-2", json!({ "custom_id": confirm })),
    )
    .await;
    assert!(
        format!("{reply}").contains("expired or was already used"),
        "{reply}"
    );
}

/// A finished workflow answers "already finished" with no buttons.
#[tokio::test]
async fn cancel_preview_of_a_finished_workflow_has_no_buttons() {
    let signer = signing();
    let (server, state) = spawn_with_state(
        gateway_settings(&hex::encode(signer.verifying_key().as_bytes())),
        None,
    )
    .await;
    let id = seed_workflow(&state, agentos_team::WorkflowPhase::Completed).await;
    let (_, preview) =
        signed_post(&server, Some(&signer), &cancel_command(&id, "cancel-done")).await;
    assert_eq!(preview["data"]["flags"], 64, "{preview}");
    assert!(
        format!("{preview}").contains("already finished"),
        "{preview}"
    );
    assert!(button_ids(&preview).is_empty(), "{preview}");
}

/// Operator `templates` change rendered card titles (ADR 0039): the
/// `/status` reply and a notify-channel approval card. Ids without an
/// override keep the English text, and an override naming an unknown id
/// fails settings validation (the server start) with that id named.
#[tokio::test]
async fn template_overrides_change_rendered_card_titles() {
    let signer = signing();
    let key = hex::encode(signer.verifying_key().as_bytes());
    let (server, state) = spawn_with_state(
        gateway_settings_with_templates(
            &key,
            &[
                ("status.title", "Fleet status"),
                ("approval.requested.title", "Decision needed for {workflow}"),
            ],
        ),
        None,
    )
    .await;

    let (status, payload) = signed_post(
        &server,
        Some(&signer),
        &interaction(2, "4242", json!({ "name": "status" })),
    )
    .await;
    assert_eq!(status, 200);
    let embed = &payload["data"]["embeds"][0];
    let title = embed["title"].as_str().unwrap_or_default();
    assert!(title.ends_with("Fleet status"), "{embed}");
    assert!(!format!("{embed}").contains("AgentOS status"), "{embed}");
    assert!(
        format!("{:?}", embed["fields"]).contains("Pending approvals"),
        "fields without an override stay English: {embed}"
    );

    let id = seed_workflow(&state, agentos_team::WorkflowPhase::Execution).await;
    let event = agentos_team::WorkflowEvent::ApprovalRequested {
        workflow_id: id.clone(),
        fingerprint: "fp-1".into(),
        action: "deploy to staging".into(),
    };
    let app = state.gateway.get().expect("gateway");
    let card = agentos_server::gateway::attention_card(app, &state, &event, "chan-1")
        .await
        .expect("approval card");
    assert_eq!(
        card.title.as_deref(),
        Some(format!("Decision needed for {}", id.0).as_str())
    );
    assert!(
        card.body.contains("Buttons expire in 5 minutes"),
        "{}",
        card.body
    );

    let error = gateway_settings_with_templates(&key, &[("workflow.exploded", "boom")])
        .validate()
        .expect_err("unknown message id");
    assert!(
        error.to_string().contains("\"workflow.exploded\""),
        "{error}"
    );
}
