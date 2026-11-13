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

    let router = axum::Router::new()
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
                    ("".to_owned(), "4242".to_owned(), "operator-A".to_owned()),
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
            "token": "tok",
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
                    ("".to_owned(), "4242".to_owned(), "operator-A".to_owned()),
                    ("".to_owned(), "7777".to_owned(), "operator-B".to_owned()),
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
    assert!(callback("i-list").contains("kit (global)"));
    assert!(callback("i-list").contains("Kit description"));
    assert!(callback("i-unbound").contains("not bound"));
    assert!(callback("i-offlist").contains("not enabled in this channel"));
    assert!(callback("i-unknown").contains("Unknown skill"));
    assert!(callback("i-run").contains("Starting skill"));
    assert!(callback("i-complete").contains("\"value\":\"kit\""));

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
                user_bindings: vec![("".to_owned(), "4242".to_owned(), "operator-A".to_owned())],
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
                user_bindings: vec![("".to_owned(), "4343".to_owned(), "operator-B".to_owned())],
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
                user_bindings: vec![("".to_owned(), "4444".to_owned(), "operator-C".to_owned())],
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
        // asks for approval under the default policy.
        .with_default_tools()
        .with_mock_provider(vec![
            MockTurn::ToolUses(vec![("shell".into(), json!({ "command": "pwd" }))]),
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
