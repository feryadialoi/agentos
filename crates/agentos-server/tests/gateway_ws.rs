//! Message-gateway WebSocket transport (v0.13 phase 2 chat UX): a fake
//! Discord gateway socket + fake Discord REST stand in for the real
//! platform; a real `ServerState` runs the pipeline. Proven here:
//!
//! - socket handshake feeds plain-message commands through the same
//!   authorization + dedup + delivery pipeline as the HTTP endpoint;
//! - threads re-home under their parent channel for the allowlist and
//!   the thread id stays the delivery destination;
//! - replies quote the operator's message (`message_reference`);
//! - the "typing…" indicator fires while handling.

use std::sync::Arc;

use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use agentos::MockTurn;
use agentos::SessionStore;
use agentos::session::memory::MemoryStore;
use agentos_server::{GatewaySettings, ServerConfig, ServerSettings, ServerState};
use serde_json::{Value, json};

fn init_tracing() {
    static INIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .try_init();
        true
    });
}

type DeliveryLog = Arc<std::sync::Mutex<Vec<Value>>>;
type AuxLog = Arc<std::sync::Mutex<Vec<String>>>;

/// Serializes the tests: transport injection uses process-global env
/// vars, so concurrent setups would cross-wire each other.
fn transport_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .expect("lock")
}

/// Captured delivery artifact: channel plus rendered payload.
type Capture = (DeliveryLog, Arc<std::sync::atomic::AtomicU64>);

/// Fake Discord REST: message create, typing indicator, channel info
/// (threads `thr-*` report `parent_id = chan-1`).
async fn fake_rest(deliveries: DeliveryLog, aux: AuxLog) -> String {
    let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));

    let typing_route = {
        let aux = aux.clone();
        axum::routing::post(
            async move |axum::extract::Path(channel_id): axum::extract::Path<String>| {
                aux.lock()
                    .expect("aux")
                    .push(format!("typing:{channel_id}"));
                axum::Json(json!({}))
            },
        )
    };
    let info_route = {
        let aux = aux.clone();
        axum::routing::get(
            async move |axum::extract::Path(channel_id): axum::extract::Path<String>| {
                aux.lock().expect("aux").push(format!("info:{channel_id}"));
                // A slow Discord: work behind this lookup outlasts the
                // interaction window unless the reply was deferred.
                if channel_id.starts_with("slow-") {
                    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                    aux.lock()
                        .expect("aux")
                        .push(format!("info-done:{channel_id}"));
                }
                let is_thread = channel_id.starts_with("thr-");
                axum::Json(json!({
                    "id": channel_id,
                    "type": if is_thread { 11 } else { 0 },
                    "parent_id": if is_thread { "chan-1" } else { "" },
                }))
            },
        )
    };
    let messages_route = axum::routing::post(
        async move |axum::extract::State(capture): axum::extract::State<Capture>,
                    axum::extract::Path(channel_id): axum::extract::Path<String>,
                    headers: axum::http::HeaderMap,
                    axum::Json(payload): axum::Json<Value>| {
            let (deliveries, counter) = capture;
            let id = format!(
                "m-{}",
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            );
            // Which bot posted it: its token is in the authorization header.
            let auth = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            deliveries
                .lock()
                .expect("deliveries")
                .push(json!({ "channel_id": channel_id, "payload": payload, "auth": auth }));
            axum::Json(json!({ "id": id }))
        },
    );

    let patch_route = {
        let aux = aux.clone();
        axum::routing::patch(
            async move |axum::extract::Path((channel_id, message_id)): axum::extract::Path<(
                String,
                String,
            )>,
                        axum::Json(_payload): axum::Json<Value>| {
                aux.lock()
                    .expect("aux")
                    .push(format!("edit:{channel_id}:{message_id}"));
                axum::Json(json!({ "id": message_id }))
            },
        )
    };
    let delete_route = axum::routing::delete(
        async move |axum::extract::Path((_, message_id)): axum::extract::Path<(String, String)>| {
            axum::Json(json!({ "id": message_id }))
        },
    );

    let callback_route = {
        let aux = aux.clone();
        axum::routing::post(
            async move |axum::extract::Path((id, _token)): axum::extract::Path<(
                String,
                String,
            )>,
                        axum::Json(payload): axum::Json<Value>| {
                aux.lock()
                    .expect("aux")
                    .push(format!("callback:{id}:{payload}"));
                axum::Json(json!({}))
            },
        )
    };

    // Deferred interaction answers: the original response edited in place,
    // and follow-up messages.
    let original_route = {
        let aux = aux.clone();
        axum::routing::patch(
            async move |axum::extract::Path((_app, token)): axum::extract::Path<(
                String,
                String,
            )>,
                        headers: axum::http::HeaderMap,
                        axum::Json(payload): axum::Json<Value>| {
                let auth = if headers.contains_key("authorization") {
                    "auth"
                } else {
                    "anon"
                };
                aux.lock()
                    .expect("aux")
                    .push(format!("original:{token}:{auth}:{payload}"));
                axum::Json(json!({ "id": "orig" }))
            },
        )
    };
    let followup_route = {
        let aux = aux.clone();
        axum::routing::post(
            async move |axum::extract::Path((_app, token)): axum::extract::Path<(
                String,
                String,
            )>,
                        axum::Json(payload): axum::Json<Value>| {
                aux.lock()
                    .expect("aux")
                    .push(format!("followup:{token}:{payload}"));
                axum::Json(json!({ "id": "follow" }))
            },
        )
    };

    let router = axum::Router::new()
        .route("/webhooks/{app}/{token}/messages/@original", original_route)
        .route("/webhooks/{app}/{token}", followup_route)
        .route("/channels/{channel_id}/messages", messages_route)
        .route(
            "/channels/{channel_id}/thread-members/@me",
            axum::routing::put(
                async || axum::Json(json!({})), // thread join: member added
            ),
        )
        .route(
            "/channels/{channel_id}/messages/{message_id}",
            patch_route.delete(delete_route),
        )
        .route("/channels/{channel_id}/typing", typing_route)
        .route("/channels/{channel_id}", info_route)
        .route("/interactions/{id}/{token}/callback", callback_route)
        .with_state((deliveries.clone(), counter));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });
    format!("http://{addr}")
}

/// Fake Discord gateway socket: HELLO → IDENTIFY consumption → READY
/// → dispatched events, held open until the runtime ends.
async fn fake_gateway_socket(port: u16, events: Vec<(String, Value)>) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let (stream, _) = listener.accept().await.expect("accept");
    let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
    ws.send(WsMessage::from(
        json!({ "op": 10, "d": { "heartbeat_interval": 5000 } }).to_string(),
    ))
    .await
    .expect("hello");
    let _identified = ws.next().await.expect("identify");
    ws.send(WsMessage::from(
        json!({ "op": 0, "t": "READY", "s": 1, "d": { "session_id": "s", "resume_gateway_url": "" } })
            .to_string(),
    ))
    .await
    .expect("ready");
    for (sequence, (kind, payload)) in (2..).zip(events) {
        ws.send(WsMessage::from(
            json!({ "op": 0, "s": sequence, "t": kind, "d": payload }).to_string(),
        ))
        .await
        .expect("dispatch");
    }
    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
}

fn message_event(content: &str, author: &str, id: &str, channel: &str) -> (String, Value) {
    (
        "MESSAGE_CREATE".to_owned(),
        json!({
            "id": id, "channel_id": channel, "guild_id": "gu-1",
            "author": { "id": author, "username": "u" },
            "content": content,
        }),
    )
}

fn bot_event(content: &str, author: &str, id: &str, channel: &str) -> (String, Value) {
    let (kind, mut payload) = message_event(content, author, id, channel);
    payload["author"]["bot"] = json!(true);
    (kind, payload)
}

fn by_reply_ref_exists(answered: &[Value], id: &str) {
    assert!(
        answered
            .iter()
            .any(|d| d["payload"]["message_reference"]["message_id"] == id),
        "no reply to {id}: {answered:?}"
    );
}

fn dm_event(content: &str, author: &str, id: &str) -> (String, Value) {
    (
        "MESSAGE_CREATE".to_owned(),
        json!({
            "id": id, "channel_id": "dm-1",
            "author": { "id": author, "username": "u" },
            "content": content,
        }),
    )
}

/// A reply to Orbi may carry an automatic mention without an explicit ping.
fn reply_event(author: &str, id: &str, channel: &str) -> (String, Value) {
    (
        "MESSAGE_CREATE".to_owned(),
        json!({
            "id": id, "channel_id": channel, "guild_id": "gu-1",
            "author": { "id": author, "username": "u" },
            "content": "what is blocking?",
            "message_reference": { "message_id": "orbi-m-0" },
            "mentions": [ { "id": "app-1", "username": "Orbi" } ],
        }),
    )
}

/// Discord replies can disable the automatic author ping.
fn reply_without_ping_event(author: &str, id: &str, channel: &str) -> (String, Value) {
    (
        "MESSAGE_CREATE".to_owned(),
        json!({
            "id": id,
            "channel_id": channel,
            "guild_id": "guild-1",
            "content": "following up without a ping",
            "author": { "id": author, "username": "operator", "bot": false },
            "mentions": [],
            "referenced_message": {
                "id": "orbi-message-1",
                "author": { "id": "app-1", "username": "Orbi", "bot": true }
            }
        }),
    )
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serializes process-wide env vars
async fn socket_chat_ux_thread_typing_and_replies() {
    init_tracing();
    let _guard = transport_lock();
    let deliveries: DeliveryLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let aux: AuxLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rest_base = fake_rest(deliveries.clone(), aux.clone()).await;
    let gateway_port = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();

    // Test-only transport injection (documented in gateway.rs).
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest_base) };
    unsafe {
        std::env::set_var(
            "AGENTOS_DISCORD_GATEWAY_URL",
            format!("ws://127.0.0.1:{gateway_port}"),
        )
    };

    let settings = ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: None,
                bot_token: Some("bot-token".into()),
                // The THREAD's parent (chan-1) is allowlisted; the thread
                // itself is not enumerated anywhere.
                guild_allowlist: Vec::new(),
                channel_allowlist: vec!["chan-1".to_owned()],
                user_bindings: vec![
                    ("".to_owned(), "4242".to_owned(), "operator".to_owned()),
                    ("".to_owned(), "5555".to_owned(), "peer".to_owned()),
                    ("".to_owned(), "6666".to_owned(), "peer".to_owned()),
                ],
                principal_tools: Default::default(),
                // 5555 is a peer persona; 6666 is a bound bot that is not.
                peer_bots: vec!["5555".to_owned()],
                shared_thread_sessions: false,
                extra_bots: Vec::new(),
                studio_base_url: None,
                notify_channel: None,
                transport: Some("ws".into()),
                chat_channels: Vec::new(),
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: Default::default(),
            }),
        },
        ..Default::default()
    };

    let root = tempfile::tempdir().expect("workspace");
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_mock_provider(vec![MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let store = Arc::new(MemoryStore::new());
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let _server_state = ServerState::start(ServerConfig::new(
        agent,
        store,
        db_path,
        settings,
        Vec::new(),
    ))
    .await
    .expect("state");

    tokio::spawn(fake_gateway_socket(
        gateway_port,
        vec![
            // A thread message: must inherit the parent's allowlist…
            message_event("/status", "4242", "thr-msg-1", "thr-9"),
            // …a main-channel command…
            message_event("/tasks", "4242", "chan-msg-1", "chan-1"),
            // …an off-list channel: bystander traffic, never answered…
            message_event("/status", "4242", "bad-msg-1", "chan-9"),
            // …and an unbound user in an allowed channel: also silent.
            message_event("/reset", "9999", "stranger-msg-1", "chan-1"),
            // Bots: a peer persona without a mention, and a non-peer bot
            // with one, are both ignored; a peer that mentions is heard.
            bot_event("/status", "5555", "peer-quiet-1", "chan-1"),
            bot_event("<@app-1> /status", "6666", "other-bot-1", "chan-1"),
            bot_event("<@app-1> /status", "5555", "peer-ping-1", "chan-1"),
        ],
    ));

    tokio::time::sleep(std::time::Duration::from_millis(3000)).await;

    let answered = deliveries.lock().expect("deliveries");
    // Typed commands follow chat's boundary: the two in-bounds commands
    // from the bound user and the peer's addressed one, each once.
    assert_eq!(answered.len(), 3, "answers: {answered:?}");
    by_reply_ref_exists(&answered, "peer-ping-1");
    let by_reply_ref = |id: &str| -> Value {
        answered
            .iter()
            .find(|d| d["payload"]["message_reference"]["message_id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("reply reference missing for {id}: {answered:?}"))
    };
    let thread_reply = by_reply_ref("thr-msg-1");
    assert_eq!(thread_reply["channel_id"], "thr-9", "thread destination");
    assert_eq!(
        thread_reply["payload"]["message_reference"]["message_id"],
        "thr-msg-1"
    );
    let channel_reply = by_reply_ref("chan-msg-1");
    assert_eq!(channel_reply["channel_id"], "chan-1");
    assert!(
        answered.iter().all(|d| d["channel_id"] != "chan-9"),
        "off-list channel got a reply: {answered:?}"
    );

    let aux_seen = aux.lock().expect("aux");
    assert!(
        aux_seen.iter().any(|c| c == "info:thr-9"),
        "thread resolution queried channel info: {aux_seen:?}"
    );
    assert!(
        aux_seen.iter().any(|c| c.starts_with("typing:")),
        "typing indicator fired: {aux_seen:?}"
    );
}

fn slash_event(id: &str, user: &str, channel: &str, name: &str, options: Value) -> (String, Value) {
    (
        "INTERACTION_CREATE".into(),
        json!({
            "id": id,
            "type": 2,
            "token": format!("tok-{id}"),
            "channel_id": channel,
            "guild_id": "guild-1",
            "member": { "user": { "id": user, "username": "u" } },
            "data": { "name": name, "options": options },
        }),
    )
}

/// `/skills` lists and `/skill` runs a chat turn on the mention path: the
/// bound user's turn loads the skill and its answer is delivered, while the
/// allowlist and identity binding refuse exactly as they refuse chat.
#[allow(clippy::await_holding_lock)] // the guard serializes process-wide env vars
#[tokio::test]
async fn slash_skill_runs_through_the_chat_path_and_is_authorized_like_chat() {
    init_tracing();
    let _guard = transport_lock();
    let deliveries: DeliveryLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let aux: AuxLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rest_base = fake_rest(deliveries.clone(), aux.clone()).await;
    let gateway_port = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest_base) };
    unsafe {
        std::env::set_var(
            "AGENTOS_DISCORD_GATEWAY_URL",
            format!("ws://127.0.0.1:{gateway_port}"),
        )
    };

    let settings = ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: None,
                bot_token: Some("bot-token".into()),
                guild_allowlist: Vec::new(),
                channel_allowlist: vec!["chan-1".to_owned()],
                user_bindings: vec![
                    ("".to_owned(), "4242".to_owned(), "operator".to_owned()),
                    ("".to_owned(), "7777".to_owned(), "operator".to_owned()),
                ],
                principal_tools: Default::default(),
                peer_bots: Vec::new(),
                shared_thread_sessions: false,
                extra_bots: Vec::new(),
                studio_base_url: None,
                notify_channel: None,
                transport: Some("ws".into()),
                chat_channels: Vec::new(),
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: Default::default(),
            }),
        },
        ..Default::default()
    };

    let root = tempfile::tempdir().expect("workspace");
    let skills = root.path().join("skills");
    let package = skills.join("plugin").join("skills").join("kit");
    std::fs::create_dir_all(&package).expect("package");
    std::fs::write(
        package.join("SKILL.md"),
        "---\nname: kit\ndescription: Kit description\n---\nKit body",
    )
    .expect("skill");
    let skill_tool = agentos_skills::LoadSkillTool::new(vec![(
        agentos_skills::SkillSource::Global,
        skills.clone(),
    )]);
    let store: Arc<MemoryStore> = Arc::new(MemoryStore::new());
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_tool(Arc::new(skill_tool))
        .with_mock_provider(vec![
            MockTurn::ToolUses(vec![("load_skill".into(), json!({ "name": "kit" }))]),
            MockTurn::Text("skill turn answer".into()),
        ])
        .with_session_store(store.clone())
        .build()
        .expect("agent");
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let _server_state = ServerState::start(
        ServerConfig::new(agent, store.clone(), db_path, settings, Vec::new())
            .with_skill_roots(vec![("global".to_owned(), skills)]),
    )
    .await
    .expect("state");

    let kit = || json!([{ "name": "name", "value": "kit" }]);
    tokio::spawn(fake_gateway_socket(
        gateway_port,
        vec![
            slash_event("i-list", "4242", "chan-1", "skills", json!([])),
            slash_event("i-unbound", "9999", "chan-1", "skill", kit()),
            slash_event("i-offlist", "4242", "chan-9", "skill", kit()),
            // Discord answers this channel lookup slowly.
            slash_event("i-slow", "4242", "slow-1", "skill", kit()),
            slash_event(
                "i-unknown",
                "4242",
                "chan-1",
                "skill",
                json!([{ "name": "name", "value": "missing" }]),
            ),
            slash_event(
                "i-run",
                // Chat sessions are cached process-wide by user and channel;
                // this user keeps the turn out of the other tests' stores.
                "7777",
                "chan-1",
                "skill",
                json!([
                    { "name": "name", "value": "kit" },
                    { "name": "request", "value": "ship it" },
                ]),
            ),
            (
                "INTERACTION_CREATE".into(),
                json!({
                    "id": "i-complete",
                    "type": 4,
                    "token": "tok",
                    "channel_id": "chan-1",
                    "guild_id": "guild-1",
                    "member": { "user": { "id": "4242", "username": "u" } },
                    "data": {
                        "name": "skill",
                        "options": [{ "name": "name", "value": "ki", "focused": true }],
                    },
                }),
            ),
        ],
    ));
    tokio::time::sleep(std::time::Duration::from_millis(3000)).await;

    let aux_seen = aux.lock().expect("aux").clone();
    let callback = |id: &str| -> String {
        aux_seen
            .iter()
            .find(|entry| entry.starts_with(&format!("callback:{id}:")))
            .cloned()
            .unwrap_or_else(|| panic!("no callback for {id}: {aux_seen:?}"))
    };
    // `/skill` is acknowledged first (ephemeral) and answered by editing
    // the original response, without the bot token.
    let answer = |id: &str| -> String {
        let callback = callback(id);
        assert!(
            callback.contains("\"type\":5") && callback.contains("\"flags\":64"),
            "{id} is deferred ephemerally: {callback}"
        );
        let original = aux_seen
            .iter()
            .find(|entry| entry.starts_with(&format!("original:tok-{id}:")))
            .cloned()
            .unwrap_or_else(|| panic!("no deferred answer for {id}: {aux_seen:?}"));
        assert!(original.contains(":anon:"), "{original}");
        assert!(!original.contains("flags"), "{original}");
        original
    };
    assert!(callback("i-list").contains("kit (global)"));
    assert!(callback("i-list").contains("Kit description"));
    assert!(answer("i-unbound").contains("not bound"));
    assert!(answer("i-offlist").contains("not enabled in this channel"));
    assert!(answer("i-slow").contains("not enabled in this channel"));
    assert!(answer("i-unknown").contains("Unknown skill"));
    assert!(answer("i-run").contains("Starting skill"));
    assert!(callback("i-complete").contains("\"value\":\"kit\""));
    // The acknowledgement went out before the slow lookup finished.
    let at = |prefix: &str| {
        aux_seen
            .iter()
            .position(|entry| entry.starts_with(prefix))
            .unwrap_or_else(|| panic!("no {prefix}: {aux_seen:?}"))
    };
    assert!(
        at("callback:i-slow:") < at("info-done:slow-1"),
        "{aux_seen:?}"
    );
    assert!(
        at("info-done:slow-1") < at("original:tok-i-slow:"),
        "{aux_seen:?}"
    );

    let answered = deliveries.lock().expect("deliveries");
    let anchors = answered
        .iter()
        .filter(|d| {
            d["payload"]["content"]
                .as_str()
                .is_some_and(|text| text.contains("started skill `kit`"))
        })
        .count();
    assert_eq!(anchors, 1, "refused invocations post nothing: {answered:?}");
    let reply = answered
        .iter()
        .find(|d| format!("{}", d["payload"]).contains("skill turn answer"))
        .unwrap_or_else(|| panic!("the turn answered: {answered:?}"));
    assert!(
        reply["payload"]["message_reference"]["message_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("m-")),
        "the answer quotes the anchor: {reply}"
    );
}

/// Conversation routing rules (handoff §3/§4): DMs answer without a
/// mention, all server channels ignore unmentioned chatter (including
/// replies to Orbi), and shared-channel sessions stay isolated per user.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serializes process-wide env vars
async fn socket_chat_requires_channel_mention_and_joins_threads() {
    init_tracing();
    let _guard = transport_lock();
    let deliveries: DeliveryLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let aux: AuxLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rest_base = fake_rest(deliveries.clone(), aux.clone()).await;
    let gateway_port = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest_base) };
    unsafe {
        std::env::set_var(
            "AGENTOS_DISCORD_GATEWAY_URL",
            format!("ws://127.0.0.1:{gateway_port}"),
        )
    };

    let settings = ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: None,
                bot_token: Some("bot-token".into()),
                guild_allowlist: Vec::new(),
                channel_allowlist: vec!["chan-1".to_owned()],
                user_bindings: vec![("".to_owned(), "4242".to_owned(), "operator".to_owned())],
                principal_tools: Default::default(),
                peer_bots: Vec::new(),
                shared_thread_sessions: false,
                extra_bots: Vec::new(),
                studio_base_url: None,
                notify_channel: None,
                transport: Some("ws".into()),
                chat_channels: vec!["chan-2".to_owned()],
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: Default::default(),
            }),
        },
        ..Default::default()
    };

    let root = tempfile::tempdir().expect("workspace");
    let store: Arc<MemoryStore> = Arc::new(MemoryStore::new());
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_mock_provider(vec![
            MockTurn::Text("dm answer".into()),
            MockTurn::Text("mentioned answer".into()),
            MockTurn::Text("thread started".into()),
            MockTurn::Text("thread follow-up".into()),
            MockTurn::Text("joined thread follow-up".into()),
        ])
        .with_session_store(store.clone())
        .build()
        .expect("agent");
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    // A prior Orbi conversation survives a gateway restart in the store.
    store
        .create_session("discord:thread:thr-joined:4242")
        .await
        .expect("prior thread session");
    let server_state = ServerState::start(ServerConfig::new(
        agent,
        store.clone(),
        db_path,
        settings,
        Vec::new(),
    ))
    .await
    .expect("state");

    tokio::spawn(fake_gateway_socket(
        gateway_port,
        vec![
            // Normal channel, no mention: bystander chatter, ignored.
            message_event("hello there", "4242", "byst-1", "chan-1"),
            // DM: answered without any mention.
            dm_event("hello orbi", "4242", "dm-msg-1"),
            // A configured chat channel still requires an explicit mention.
            message_event("hello orbi", "4242", "chat-msg-1", "chan-2"),
            // A reply's automatic mention is not an explicit ping.
            reply_event("4242", "reply-msg-1", "chan-1"),
            // A reply without a ping is also ignored.
            reply_without_ping_event("4242", "reply-no-ping-1", "chan-1"),
            message_event("<@app-1> hello", "4242", "ping-msg-1", "chan-1"),
            message_event("hello", "4242", "unjoined-msg-1", "thr-new"),
            message_event("<@app-1> start here", "4242", "thread-first-1", "thr-new"),
            message_event("continue", "4242", "thread-next-1", "thr-new"),
            message_event("continue", "4242", "joined-next-1", "thr-joined"),
        ],
    ));

    // The mock agent answers each accepted chat turn.
    tokio::time::sleep(std::time::Duration::from_millis(3500)).await;

    let answered = deliveries.lock().expect("deliveries");
    // Every answered chat turn quoted its own trigger message.
    let answered_ids: Vec<String> = answered
        .iter()
        .filter_map(|d| {
            d["payload"]["message_reference"]["message_id"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    for id in [
        "byst-1",
        "chat-msg-1",
        "reply-msg-1",
        "reply-no-ping-1",
        "unjoined-msg-1",
    ] {
        assert!(
            !answered_ids.iter().any(|seen| seen == id),
            "unaddressed message {id} must be ignored: {answered_ids:?}"
        );
    }
    // Every answered chat turn quotes its own trigger message.
    for (id, surface) in [
        ("dm-msg-1", "dm-1"),
        ("ping-msg-1", "chan-1"),
        ("thread-first-1", "thr-new"),
        ("thread-next-1", "thr-new"),
        ("joined-next-1", "thr-joined"),
    ] {
        assert!(
            answered_ids.iter().any(|seen| seen == id),
            "expected {id} to be answered: {answered_ids:?}"
        );
        let deliveries = answered
            .iter()
            .find(|d| d["payload"]["message_reference"]["message_id"] == id)
            .expect("delivery row");
        assert_eq!(
            deliveries["channel_id"], surface,
            "reply destination for {id}"
        );
    }
    drop(answered);

    // Session isolation: one session per (user, surface) scope, visible
    // as the deterministic durable session titles.
    let titles = store
        .list_sessions()
        .await
        .expect("sessions")
        .into_iter()
        .map(|s| s.title)
        .collect::<Vec<_>>();
    for expected in [
        "discord:dm:4242",
        "discord:channel:chan-1:4242",
        "discord:thread:thr-new:4242",
        "discord:thread:thr-joined:4242",
    ] {
        assert!(
            titles.iter().any(|t| t == expected),
            "expected session title {expected} in {titles:?}"
        );
    }
    drop(server_state);
}

/// Fake gateway socket for several bots: every connection gets the same
/// events, the way Discord shows one message to every bot in the channel.
async fn fake_gateway_socket_for(port: u16, bots: usize, events: Vec<(String, Value)>) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    for _ in 0..bots {
        let (stream, _) = listener.accept().await.expect("accept");
        let events = events.clone();
        tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
            ws.send(WsMessage::from(
                json!({ "op": 10, "d": { "heartbeat_interval": 5000 } }).to_string(),
            ))
            .await
            .expect("hello");
            let _identified = ws.next().await.expect("identify");
            ws.send(WsMessage::from(
                json!({ "op": 0, "t": "READY", "s": 1, "d": { "session_id": "s", "resume_gateway_url": "" } })
                    .to_string(),
            ))
            .await
            .expect("ready");
            // Spaced out so each message is handled before the next arrives,
            // the way a person types them.
            for (sequence, (kind, payload)) in (2..).zip(events) {
                ws.send(WsMessage::from(
                    json!({ "op": 0, "s": sequence, "t": kind, "d": payload }).to_string(),
                ))
                .await
                .expect("dispatch");
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            }
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        });
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serializes process-wide env vars
async fn every_mentioned_bot_answers_the_same_message() {
    init_tracing();
    let _guard = transport_lock();
    let deliveries: DeliveryLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let aux: AuxLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rest_base = fake_rest(deliveries.clone(), aux.clone()).await;
    let gateway_port = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest_base) };
    unsafe {
        std::env::set_var(
            "AGENTOS_DISCORD_GATEWAY_URL",
            format!("ws://127.0.0.1:{gateway_port}"),
        )
    };

    let settings = ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: None,
                bot_token: Some("bot-token".into()),
                guild_allowlist: Vec::new(),
                // Ids no other test uses: chat sessions are cached per
                // process, keyed by surface and user.
                // chan-1 is the parent of the fake REST's thr-* threads.
                channel_allowlist: vec!["chan-both".to_owned(), "chan-1".to_owned()],
                user_bindings: vec![("".to_owned(), "4343".to_owned(), "operator".to_owned())],
                principal_tools: Default::default(),
                peer_bots: Vec::new(),
                shared_thread_sessions: false,
                extra_bots: vec![agentos_server::config::ExtraBotSettings {
                    application_id: "app-2".into(),
                    bot_token: Some("bot-token-2".into()),
                    identity_package: None,
                }],
                studio_base_url: None,
                notify_channel: None,
                transport: Some("ws".into()),
                chat_channels: Vec::new(),
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: Default::default(),
            }),
        },
        ..Default::default()
    };

    let root = tempfile::tempdir().expect("workspace");
    let store: Arc<MemoryStore> = Arc::new(MemoryStore::new());
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_mock_provider(
            (0..7)
                .map(|turn| MockTurn::Text(format!("answer {turn}")))
                .collect(),
        )
        .with_session_store(store.clone())
        .build()
        .expect("agent");
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let server_state = ServerState::start(ServerConfig::new(
        agent,
        store,
        db_path,
        settings,
        Vec::new(),
    ))
    .await
    .expect("state");

    tokio::spawn(fake_gateway_socket_for(
        gateway_port,
        2,
        vec![
            message_event("hi <@app-1> <@app-2>", "4343", "both-1", "chan-both"),
            // In a thread both bots join, then the person turns to app-2,
            // then follows up without a mention.
            message_event("hi <@app-1> <@app-2>", "4343", "thr-both-1", "thr-both"),
            message_event("just you <@app-2>", "4343", "thr-both-2", "thr-both"),
            message_event("and a follow-up", "4343", "thr-both-3", "thr-both"),
        ],
    ));
    tokio::time::sleep(std::time::Duration::from_millis(9000)).await;

    let answered = deliveries.lock().expect("deliveries");
    let replies = |id: &str| -> Vec<String> {
        answered
            .iter()
            .filter(|d| d["payload"]["message_reference"]["message_id"] == id)
            .map(|d| d["auth"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    assert_eq!(
        replies("both-1").len(),
        2,
        "each mentioned bot answers once: {answered:?}"
    );
    assert_eq!(
        replies("thr-both-1").len(),
        2,
        "both bots join the thread: {answered:?}"
    );
    for id in ["thr-both-2", "thr-both-3"] {
        let from = replies(id);
        assert_eq!(from.len(), 1, "only app-2 answers {id}: {answered:?}");
        assert!(
            from[0].contains("bot-token-2"),
            "{id} answered by app-2: {from:?}"
        );
    }
    drop(server_state);
}

#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serializes process-wide env vars
async fn an_extra_bots_permission_card_is_posted_by_that_bot() {
    init_tracing();
    let _guard = transport_lock();
    let deliveries: DeliveryLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let aux: AuxLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rest_base = fake_rest(deliveries.clone(), aux.clone()).await;
    let gateway_port = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest_base) };
    unsafe {
        std::env::set_var(
            "AGENTOS_DISCORD_GATEWAY_URL",
            format!("ws://127.0.0.1:{gateway_port}"),
        )
    };

    let settings = ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: None,
                bot_token: Some("bot-token".into()),
                guild_allowlist: Vec::new(),
                // Ids no other test uses: chat sessions are cached per process.
                channel_allowlist: vec!["chan-card".to_owned()],
                user_bindings: vec![("".to_owned(), "4444".to_owned(), "operator".to_owned())],
                principal_tools: Default::default(),
                peer_bots: Vec::new(),
                shared_thread_sessions: false,
                extra_bots: vec![agentos_server::config::ExtraBotSettings {
                    application_id: "app-2".into(),
                    bot_token: Some("bot-token-2".into()),
                    identity_package: None,
                }],
                studio_base_url: None,
                notify_channel: None,
                transport: Some("ws".into()),
                chat_channels: Vec::new(),
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: Default::default(),
            }),
        },
        ..Default::default()
    };

    let root = tempfile::tempdir().expect("workspace");
    let store: Arc<MemoryStore> = Arc::new(MemoryStore::new());
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        // Built-in tools on, so `shell` exists and, as an external process,
        // asks for approval under the default policy (a command that writes:
        // one that only reads runs without a card).
        .with_default_tools()
        .with_mock_provider(vec![
            MockTurn::ToolUses(vec![(
                "shell".into(),
                json!({ "command": "touch card-check.txt" }),
            )]),
            MockTurn::Text("done".into()),
        ])
        .with_session_store(store.clone())
        .build()
        .expect("agent");
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let server_state = ServerState::start(ServerConfig::new(
        agent,
        store,
        db_path,
        settings,
        Vec::new(),
    ))
    .await
    .expect("state");

    tokio::spawn(fake_gateway_socket_for(
        gateway_port,
        2,
        vec![message_event("<@app-2> pwd", "4444", "card-1", "chan-card")],
    ));
    // The card goes through the outbox worker, which wakes on enqueue; its
    // poll is 15 s, so a card that waited for the poll would miss this.
    for _ in 0..50 {
        let has_card = deliveries
            .lock()
            .expect("deliveries")
            .iter()
            .any(|d| d["payload"]["components"].is_array());
        if has_card {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let answered = deliveries.lock().expect("deliveries");
    let cards: Vec<&Value> = answered
        .iter()
        .filter(|d| d["payload"]["components"].is_array())
        .collect();
    assert_eq!(cards.len(), 1, "one permission card: {answered:?}");
    assert!(
        cards[0]["auth"]
            .as_str()
            .unwrap_or_default()
            .contains("bot-token-2"),
        "the card comes from the bot whose turn asked: {cards:?}"
    );
    drop(server_state);
}

/// Fake gateway socket fed while the test runs, so a click can carry ids
/// that only exist once a card is posted.
async fn fake_gateway_socket_fed(
    port: u16,
    mut events: tokio::sync::mpsc::UnboundedReceiver<(String, Value)>,
) {
    let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
    let (stream, _) = listener.accept().await.expect("accept");
    let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
    ws.send(WsMessage::from(
        json!({ "op": 10, "d": { "heartbeat_interval": 5000 } }).to_string(),
    ))
    .await
    .expect("hello");
    let _identified = ws.next().await.expect("identify");
    ws.send(WsMessage::from(
        json!({ "op": 0, "t": "READY", "s": 1, "d": { "session_id": "s", "resume_gateway_url": "" } })
            .to_string(),
    ))
    .await
    .expect("ready");
    let mut sequence = 2;
    while let Some((kind, payload)) = events.recv().await {
        ws.send(WsMessage::from(
            json!({ "op": 0, "s": sequence, "t": kind, "d": payload }).to_string(),
        ))
        .await
        .expect("dispatch");
        sequence += 1;
    }
}

/// Polls until `found` returns something, or fails after about 10 s.
async fn eventually<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    for _ in 0..100 {
        if let Some(value) = found() {
            return value;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

/// The model asks with `ask_user`; the card is posted in the conversation
/// by the bot running the turn; another user's click is refused; the
/// asker's click answers (deferred, then the card is edited); a second
/// click is told it was already answered; a free-text question is answered
/// through its modal; both answers reach the model as tool results and the
/// turn completes.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serializes process-wide env vars
async fn a_question_card_is_answered_by_a_click_and_the_turn_uses_the_answer() {
    init_tracing();
    let _guard = transport_lock();
    let deliveries: DeliveryLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let aux: AuxLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rest_base = fake_rest(deliveries.clone(), aux.clone()).await;
    let gateway_port = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest_base) };
    unsafe {
        std::env::set_var(
            "AGENTOS_DISCORD_GATEWAY_URL",
            format!("ws://127.0.0.1:{gateway_port}"),
        )
    };

    let settings = ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: None,
                bot_token: Some("bot-token".into()),
                guild_allowlist: Vec::new(),
                // Ids no other test uses: chat sessions are cached per process.
                channel_allowlist: vec!["chan-ask".to_owned()],
                user_bindings: vec![
                    ("".to_owned(), "4545".to_owned(), "operator".to_owned()),
                    ("".to_owned(), "4646".to_owned(), "member-Q".to_owned()),
                ],
                principal_tools: Default::default(),
                peer_bots: Vec::new(),
                shared_thread_sessions: false,
                extra_bots: Vec::new(),
                studio_base_url: None,
                notify_channel: None,
                transport: Some("ws".into()),
                chat_channels: Vec::new(),
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: Default::default(),
            }),
        },
        ..Default::default()
    };

    let root = tempfile::tempdir().expect("workspace");
    let store: Arc<MemoryStore> = Arc::new(MemoryStore::new());
    let questions = Arc::new(agentos_server::questions::QuestionBoard::new());
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_tool(Arc::new(agentos_server::questions::AskUserTool::new(
            questions.clone(),
        )))
        .with_mock_provider(vec![
            MockTurn::ToolUses(vec![(
                "ask_user".into(),
                json!({ "question": "Which colour?", "options": ["Red", "Blue"] }),
            )]),
            MockTurn::ToolUses(vec![(
                "ask_user".into(),
                json!({ "question": "Which shade?" }),
            )]),
            MockTurn::Text("Painting it blue".into()),
        ])
        .with_session_store(store.clone())
        .build()
        .expect("agent");
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let server_state = ServerState::start(
        ServerConfig::new(agent, store.clone(), db_path, settings, Vec::new())
            .with_questions(questions.clone()),
    )
    .await
    .expect("state");

    let (feed, events) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(fake_gateway_socket_fed(gateway_port, events));
    feed.send(message_event(
        "<@app-1> paint it",
        "4545",
        "ask-1",
        "chan-ask",
    ))
    .expect("feed");

    let card = eventually("the question card", || {
        deliveries
            .lock()
            .expect("deliveries")
            .iter()
            .find(|d| d["payload"]["components"].to_string().contains("gw:qa:"))
            .cloned()
    })
    .await;
    assert_eq!(card["channel_id"], "chan-ask", "{card}");
    assert!(
        card["auth"]
            .as_str()
            .unwrap_or_default()
            .contains("bot-token")
    );
    assert!(
        card["payload"]["content"]
            .as_str()
            .is_some_and(|text| text.contains("<@4545>")),
        "the card mentions the person asked: {card}"
    );
    assert_eq!(
        card["payload"]["allowed_mentions"]["users"],
        json!(["4545"])
    );
    assert!(card.to_string().contains("Which colour?"), "{card}");
    let rows = card["payload"]["components"].as_array().expect("rows");
    assert_eq!(rows.len(), 1, "options only, no free-text row: {card}");
    let buttons = rows[0]["components"].as_array().expect("buttons");
    assert_eq!(buttons.len(), 2);
    assert_eq!(buttons[1]["label"], "Blue");
    let red = buttons[0]["custom_id"].as_str().expect("id").to_owned();
    let blue = buttons[1]["custom_id"].as_str().expect("id").to_owned();

    let click = |id: &str, user: &str, custom_id: &str| -> (String, Value) {
        (
            "INTERACTION_CREATE".into(),
            json!({
                "id": id,
                "type": 3,
                "token": format!("tok-{id}"),
                "channel_id": "chan-ask",
                "guild_id": "gu-1",
                "member": { "user": { "id": user, "username": "pat" } },
                "data": { "custom_id": custom_id, "component_type": 2 },
            }),
        )
    };
    let aux_entry = |prefix: String| {
        let aux = aux.clone();
        move || {
            aux.lock()
                .expect("aux")
                .iter()
                .find(|entry| entry.starts_with(&prefix))
                .cloned()
        }
    };

    // Another bound user may not answer for the person asked.
    feed.send(click("c-other", "4646", &blue)).expect("feed");
    let refused = eventually("the refusal", aux_entry("followup:tok-c-other:".into())).await;
    assert!(
        refused.contains("Only the person who was asked"),
        "{refused}"
    );
    assert!(
        refused.contains("\"flags\":64"),
        "the refusal is ephemeral: {refused}"
    );
    assert_eq!(
        questions.pending_count(),
        1,
        "a refused click leaves it live"
    );

    feed.send(click("c-answer", "4545", &blue)).expect("feed");
    let edited = eventually(
        "the answered card",
        aux_entry("original:tok-c-answer:".into()),
    )
    .await;
    assert!(edited.contains("Answered"), "{edited}");
    assert!(edited.contains("pat: Blue"), "{edited}");
    assert!(
        edited.contains("\"components\":[]"),
        "buttons removed: {edited}"
    );
    let acknowledged = aux_entry("callback:c-answer:".into())().expect("acknowledged");
    assert!(acknowledged.contains("\"type\":6"), "{acknowledged}");

    feed.send(click("c-again", "4545", &red)).expect("feed");
    let again = eventually(
        "the second click",
        aux_entry("followup:tok-c-again:".into()),
    )
    .await;
    assert!(again.contains("already answered"), "{again}");

    // A question without options takes a typed answer: its button opens a
    // modal (answered directly, a modal cannot follow a deferral) and the
    // submit is deferred, then edits the card.
    let typed = eventually("the free-text card", || {
        deliveries
            .lock()
            .expect("deliveries")
            .iter()
            .find(|d| d["payload"]["components"].to_string().contains("gw:qtext:"))
            .cloned()
    })
    .await;
    let rows = typed["payload"]["components"].as_array().expect("rows");
    assert_eq!(rows.len(), 1, "only the Answer button: {typed}");
    let answer_button = rows[0]["components"][0]["custom_id"]
        .as_str()
        .expect("id")
        .to_owned();
    feed.send(click("c-open", "4545", &answer_button))
        .expect("feed");
    let modal = eventually("the answer modal", aux_entry("callback:c-open:".into())).await;
    assert!(modal.contains("\"type\":9"), "{modal}");
    let modal_id = answer_button.replace("gw:qtext:", "gw:qmodal:");
    assert!(modal.contains(&modal_id), "{modal}");
    feed.send((
        "INTERACTION_CREATE".into(),
        json!({
            "id": "c-submit",
            "type": 5,
            "token": "tok-c-submit",
            "channel_id": "chan-ask",
            "guild_id": "gu-1",
            "member": { "user": { "id": "4545", "username": "pat" } },
            "data": {
                "custom_id": modal_id,
                "components": [{
                    "type": 1,
                    "components": [{ "type": 4, "custom_id": "answer", "value": " Teal please " }],
                }],
            },
        }),
    ))
    .expect("feed");
    let submitted = eventually(
        "the typed answer",
        aux_entry("original:tok-c-submit:".into()),
    )
    .await;
    assert!(submitted.contains("pat: Teal please"), "{submitted}");
    let acknowledged = aux_entry("callback:c-submit:".into())().expect("acknowledged");
    assert!(acknowledged.contains("\"type\":6"), "{acknowledged}");

    let answered = eventually("the turn's answer", || {
        deliveries
            .lock()
            .expect("deliveries")
            .iter()
            .find(|d| d.to_string().contains("Painting it blue"))
            .cloned()
    })
    .await;
    assert_eq!(answered["channel_id"], "chan-ask");

    let session = store
        .list_sessions()
        .await
        .expect("sessions")
        .into_iter()
        .next()
        .expect("a session");
    let transcript = format!(
        "{:?}",
        store.load_messages(session.id).await.expect("messages")
    );
    assert!(
        transcript.contains("pat (user 4545) chose option 2: \\\"Blue\\\"."),
        "the model got the answer as the tool result: {transcript}"
    );
    assert!(
        transcript.contains("pat (user 4545) answered: Teal please"),
        "the typed answer reached the model: {transcript}"
    );
    drop(server_state);
}

/// The deploy smoke test (`agentos smoke`): the main bot pings an extra bot
/// in the notify channel, which is not on `channel_allowlist`. The extra bot
/// answers once, as itself. Its answer does not mention the main bot, so the
/// main bot stays silent and the two never start a loop. The same ping in a
/// channel that is neither allowlisted nor the notify channel gets no reply.
#[tokio::test]
#[allow(clippy::await_holding_lock)] // the guard serializes process-wide env vars
async fn a_sibling_bots_ping_in_the_notify_channel_is_answered_once_and_not_echoed() {
    init_tracing();
    let _guard = transport_lock();
    let deliveries: DeliveryLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let aux: AuxLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rest_base = fake_rest(deliveries.clone(), aux.clone()).await;
    let gateway_port = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest_base) };
    unsafe {
        std::env::set_var(
            "AGENTOS_DISCORD_GATEWAY_URL",
            format!("ws://127.0.0.1:{gateway_port}"),
        )
    };

    let settings = ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: None,
                bot_token: Some("bot-token".into()),
                guild_allowlist: Vec::new(),
                // The notify channel is deliberately not here.
                channel_allowlist: vec!["chan-smoke-allowed".to_owned()],
                user_bindings: vec![("".to_owned(), "4747".to_owned(), "operator-S".to_owned())],
                principal_tools: Default::default(),
                peer_bots: Vec::new(),
                shared_thread_sessions: false,
                extra_bots: vec![agentos_server::config::ExtraBotSettings {
                    application_id: "app-2".into(),
                    bot_token: Some("bot-token-2".into()),
                    identity_package: None,
                }],
                studio_base_url: None,
                notify_channel: Some("chan-smoke-notify".into()),
                transport: Some("ws".into()),
                chat_channels: Vec::new(),
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: Default::default(),
            }),
        },
        ..Default::default()
    };

    let root = tempfile::tempdir().expect("workspace");
    let store: Arc<MemoryStore> = Arc::new(MemoryStore::new());
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root.path())
        .model("mock/text")
        .with_mock_provider(
            (0..4)
                .map(|turn| MockTurn::Text(format!("ok {turn}")))
                .collect(),
        )
        .with_session_store(store.clone())
        .build()
        .expect("agent");
    let db_path = root.path().join(".agentos").join("executions.sqlite3");
    let server_state = ServerState::start(ServerConfig::new(
        agent,
        store,
        db_path,
        settings,
        Vec::new(),
    ))
    .await
    .expect("state");

    let ping = "<@app-2> deploy smoke test v0.1.2: reply with the word ok";
    tokio::spawn(fake_gateway_socket_for(
        gateway_port,
        2,
        vec![
            bot_event(ping, "app-1", "smoke-1", "chan-smoke-notify"),
            // What the extra bot answered: no mention of the main bot.
            bot_event("ok", "app-2", "smoke-2", "chan-smoke-notify"),
            bot_event(ping, "app-1", "smoke-3", "chan-smoke-elsewhere"),
        ],
    ));

    eventually("the extra bot's reply to the ping", || {
        deliveries
            .lock()
            .expect("deliveries")
            .iter()
            .any(|d| d["payload"]["message_reference"]["message_id"] == "smoke-1")
            .then_some(())
    })
    .await;
    // Time for an echo or a reply to the other channel to show up.
    tokio::time::sleep(std::time::Duration::from_millis(3500)).await;

    let answered = deliveries.lock().expect("deliveries");
    let replies = |id: &str| -> Vec<String> {
        answered
            .iter()
            .filter(|d| d["payload"]["message_reference"]["message_id"] == id)
            .map(|d| d["auth"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let to_ping = replies("smoke-1");
    assert_eq!(to_ping.len(), 1, "one reply to the ping: {answered:?}");
    assert!(
        to_ping[0].contains("bot-token-2"),
        "the extra bot answers: {to_ping:?}"
    );
    assert!(
        replies("smoke-2").is_empty(),
        "nobody answers the answer: {answered:?}"
    );
    assert!(
        replies("smoke-3").is_empty(),
        "a channel that is neither allowlisted nor the notify channel stays closed: {answered:?}"
    );
    drop(answered);
    drop(server_state);
}
