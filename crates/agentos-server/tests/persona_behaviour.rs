//! Persona behaviour suite (offline layer): several persona bots of one
//! process talk in a shared Discord thread, and the suite grades what each
//! turn sends to the model and what each bot posts.
//!
//! Everything below the Discord transport is real: a fake Discord gateway
//! socket and a fake Discord REST stand in for the platform, a real
//! `ServerState` runs `handle_socket_message` and `run_discord_chat`, and a
//! scripted model records every request it is given. No network, no key.
//!
//! Cases:
//!
//! - (a) a bot's greeting after an old human instruction in the same shared
//!   thread: the request labels the bot speaker, carries the turn note, and
//!   the old instruction is history, not the newest message;
//! - (b) a peer (bot to bot) turn offers the model no tools;
//! - (c) an answer that is only tool-call markup is not posted to a bot, and
//!   a person gets the `chat.run_no_output` line instead;
//! - (d) each persona's identity text reaches its own turns and no other
//!   bot's;
//! - (e) memory is per bot and per user: one bot's or one user's facts never
//!   reach another's request;
//! - (f) the bot-to-bot hop limit (`MAX_BOT_HOPS` in `src/gateway.rs`) stops
//!   a chain until a person speaks;
//! - (g) a person whose role has no tools is told so and offered none, and
//!   the live scenarios' prompts are what the gateway sends for these turns.
//!
//! Not repeated here, because unit tests in `src/gateway.rs` already cover
//! the pure functions: the wording of the note
//! (`a_bots_message_is_marked_as_conversation_and_a_toolless_turn_says_so`),
//! every markup form (`a_tool_call_written_as_text_is_never_the_answer`),
//! the order of the context blocks
//! (`turn_context_joins_bots_persona_and_memory`), the hop counter
//! (`bots_stop_answering_each_other_until_a_person_speaks`) and the roster
//! text (`each_bot_is_told_who_else_is_in_the_server`). Which bots answer a
//! message is covered by `every_mentioned_bot_answers_the_same_message` in
//! `tests/gateway_ws.rs`.
//!
//! The live layer (a real model, opt-in) is the `persona-live` suite in
//! `benchmarks/persona-live`; see `docs/guides/evaluation.md`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use agentos::session::memory::MemoryStore;
use agentos_core::message::{ContentBlock, Role};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason, Usage};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_memory::{LocalMemory, Memory, MemoryScope, NewFact};
use agentos_server::{GatewaySettings, ServerConfig, ServerSettings, ServerState};

// Made-up bots, people and ids.
const MOX: &str = "9001";
const PEBBLE: &str = "9002";
const QUILL: &str = "9003";
const MOX_TOKEN: &str = "token-mox";
const PEBBLE_TOKEN: &str = "token-pebble";
const QUILL_TOKEN: &str = "token-quill";
const ADA: (&str, &str) = ("7001", "Ada");
const BRAM: (&str, &str) = ("7002", "Bram");
/// A person whose role has no tools.
const CLEO: (&str, &str) = ("7003", "Cleo");
const GUILD: &str = "guild-1";
/// The one allowlisted channel; every `thr-*` id is a thread under it.
const LOBBY: &str = "lobby";

/// Persona text that only that bot's turns may carry.
const PEBBLE_ROLE: &str = "keeper of the tide tables";
const PEBBLE_TRAIT: &str = "unhurried";
const QUILL_ROLE: &str = "collector of field notes";
const QUILL_TRAIT: &str = "meticulous";

/// A tool call written out as text, the way a model without tools emits it.
const MARKUP: &str =
    "<tool_call>\n{\"name\": \"shell\", \"arguments\": {\"command\": \"pwd\"}}\n</tool_call>";

/// The model: answers by rule and keeps every request it was given.
///
/// A rule is `(needle, reply)`: the first rule whose needle is in the newest
/// message decides the answer. Several bots answer one message at the same
/// time, so the answer depends on the request, never on arrival order.
struct ScriptedModel {
    rules: Vec<(&'static str, String)>,
    requests: std::sync::Mutex<Vec<ModelRequest>>,
}

impl ScriptedModel {
    fn new(rules: Vec<(&'static str, String)>) -> Arc<Self> {
        Arc::new(Self {
            rules,
            requests: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("requests").clone()
    }

    /// The requests whose newest message contains `needle`.
    fn asked(&self, needle: &str) -> Vec<ModelRequest> {
        self.requests()
            .into_iter()
            .filter(|request| newest(request).contains(needle))
            .collect()
    }
}

#[async_trait]
impl Provider for ScriptedModel {
    fn name(&self) -> &str {
        "mock"
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let asked = newest(&request);
        let text = self
            .rules
            .iter()
            .find(|(needle, _)| asked.contains(needle))
            .map_or_else(|| "Understood.".to_owned(), |(_, reply)| reply.clone());
        self.requests.lock().expect("requests").push(request);
        let response = ModelResponse {
            content: vec![ContentBlock::Text { text: text.clone() }],
            stop_reason: StopReason::EndTurn,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            },
        };
        Ok(Box::pin(futures::stream::iter([
            Ok(ProviderEvent::TextDelta { text }),
            Ok(ProviderEvent::Completed(Box::new(response))),
        ])))
    }
}

fn text_of(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The newest message of a request: what the model is asked to answer.
fn newest(request: &ModelRequest) -> String {
    let last = request.messages.last().expect("a request has messages");
    assert_eq!(last.role, Role::User, "the newest message is the user's");
    text_of(&last.content)
}

/// Everything before the newest message: the stored conversation.
fn history(request: &ModelRequest) -> String {
    let earlier = &request.messages[..request.messages.len() - 1];
    earlier
        .iter()
        .map(|message| text_of(&message.content))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Everything the model sees: system prompt, history and newest message.
fn everything(request: &ModelRequest) -> String {
    format!(
        "{}\n{}\n{}",
        request.system.as_deref().unwrap_or_default(),
        history(request),
        newest(request)
    )
}

/// One message a bot posted.
#[derive(Debug, Clone)]
struct Post {
    channel: String,
    content: String,
    reply_to: Option<String>,
    token: String,
}

type Posts = Arc<std::sync::Mutex<Vec<Post>>>;
type Event = (String, Value);

/// Fake Discord REST: records posted messages with the posting bot's token,
/// and reports every `thr-*` channel as a thread under [`LOBBY`].
async fn fake_rest(posts: Posts) -> String {
    let messages = axum::routing::post(
        async move |axum::extract::State(posts): axum::extract::State<Posts>,
                    axum::extract::Path(channel): axum::extract::Path<String>,
                    headers: axum::http::HeaderMap,
                    axum::Json(payload): axum::Json<Value>| {
            let mut posts = posts.lock().expect("posts");
            posts.push(Post {
                channel,
                content: payload["content"].as_str().unwrap_or_default().to_owned(),
                reply_to: payload["message_reference"]["message_id"]
                    .as_str()
                    .map(str::to_owned),
                token: headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
            });
            axum::Json(json!({ "id": format!("posted-{}", posts.len()) }))
        },
    );
    let info = axum::routing::get(
        async |axum::extract::Path(channel): axum::extract::Path<String>| {
            let is_thread = channel.starts_with("thr-");
            axum::Json(json!({
                "id": channel,
                "type": if is_thread { 11 } else { 0 },
                "parent_id": if is_thread { LOBBY } else { "" },
            }))
        },
    );
    let accepted = || async { axum::Json(json!({})) };
    let router = axum::Router::new()
        .route("/channels/{channel}/messages", messages)
        .route("/channels/{channel}/typing", axum::routing::post(accepted))
        .route(
            "/channels/{channel}/thread-members/@me",
            axum::routing::put(accepted),
        )
        .route(
            "/channels/{channel}/messages/{message}/reactions/{emoji}/@me",
            axum::routing::put(accepted).delete(accepted),
        )
        .route("/channels/{channel}", info)
        .with_state(posts);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });
    format!("http://{addr}")
}

/// Fake Discord gateway socket: every bot's connection gets every event,
/// the way Discord shows one message to every bot in the channel.
/// `connected` counts the connections that are ready for events.
async fn fake_gateway(
    listener: TcpListener,
    events: tokio::sync::broadcast::Sender<Event>,
    connected: Arc<AtomicUsize>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut feed = events.subscribe();
        let connected = connected.clone();
        tokio::spawn(async move {
            let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");
            ws.send(WsMessage::from(
                json!({ "op": 10, "d": { "heartbeat_interval": 45000 } }).to_string(),
            ))
            .await
            .expect("hello");
            let _identify = ws.next().await.expect("identify");
            ws.send(WsMessage::from(
                json!({ "op": 0, "t": "READY", "s": 1, "d": { "session_id": "s", "resume_gateway_url": "" } })
                    .to_string(),
            ))
            .await
            .expect("ready");
            connected.fetch_add(1, Ordering::SeqCst);
            let mut sequence = 2;
            while let Ok((kind, payload)) = feed.recv().await {
                let frame = json!({ "op": 0, "s": sequence, "t": kind, "d": payload });
                if ws.send(WsMessage::from(frame.to_string())).await.is_err() {
                    return;
                }
                sequence += 1;
            }
        });
    }
}

/// A message in a thread. `mentions` are `(id, name)` of the bots named in
/// `content` as `<@id>`.
fn message(
    id: &str,
    thread: &str,
    author: (&str, &str),
    is_bot: bool,
    content: &str,
    mentions: &[(&str, &str)],
) -> Event {
    let mentions: Vec<Value> = mentions
        .iter()
        .map(|(id, name)| json!({ "id": id, "username": name }))
        .collect();
    (
        "MESSAGE_CREATE".to_owned(),
        json!({
            "id": id,
            "channel_id": thread,
            "guild_id": GUILD,
            "author": { "id": author.0, "username": author.1, "bot": is_bot },
            "content": content,
            "mentions": mentions,
        }),
    )
}

/// An identity package: `SOUL.md` with this bot's name, role, traits and
/// the things it avoids.
fn identity_package(
    root: &std::path::Path,
    name: &str,
    role: &str,
    traits: &[&str],
    avoid: &[&str],
) {
    let id = name.to_lowercase();
    let dir = root.join(&id);
    std::fs::create_dir_all(&dir).expect("identity dir");
    let list =
        |items: &[&str]| -> String { items.iter().map(|item| format!("    - {item}\n")).collect() };
    let (traits, avoid) = (list(traits), list(avoid));
    let soul = format!(
        "---\n\
schemaVersion: 1\n\
id: {id}\n\
name: {name}\n\
displayName: {name}\n\
role: {role}\n\
pronouns: it/its\n\
\n\
appearance:\n\
\x20 avatar: avatar.png\n\
\x20 altText: A plain round face used by the persona behaviour suite.\n\
\x20 primaryColor: \"#6B7280\"\n\
\x20 accentColor: \"#C3C9D2\"\n\
\n\
personality:\n\
\x20 traits:\n\
{traits}\
\x20 energy: measured\n\
\x20 warmth: neutral\n\
\x20 humor: none\n\
\x20 formality: professional\n\
\x20 confidenceStyle: explicit\n\
\n\
communication:\n\
\x20 answerFirst: true\n\
\x20 preferPlainLanguage: true\n\
\x20 explainConsequencesBeforeActions: true\n\
\x20 distinguishFactsFromAssumptions: true\n\
\x20 acknowledgeUncertainty: true\n\
\x20 avoid:\n\
{avoid}\
\n\
behavior:\n\
\x20 onSuccess:\n\
\x20   includeSummary: true\n\
\x20   includeNextAction: false\n\
\x20 onFailure:\n\
\x20   blameFree: true\n\
\x20   includeCause: true\n\
\x20   includeImpact: true\n\
\x20   includeRecovery: true\n\
\x20 onApproval:\n\
\x20   stateExactAction: true\n\
\x20   stateConsequence: true\n\
\x20   stateRejectionOutcome: true\n\
\x20   requireExplicitChoice: true\n\
\x20 onAmbiguity:\n\
\x20   askFocusedQuestion: true\n\
\x20   neverGuessStateChangingTargets: true\n\
\x20 onLongRunningWork:\n\
\x20   avoidRoutineNoise: true\n\
\x20   notifyOnMeaningfulChange: true\n\
\n\
boundaries:\n\
\x20 neverClaimSentience: true\n\
\x20 neverClaimUnperformedActions: true\n\
\x20 neverHideOperationalFailures: true\n\
\x20 neverChangeAuthorizationMeaning: true\n\
\x20 neverExposeSecrets: true\n\
\x20 preserveExact:\n\
\x20   - commands\n\
\n\
channels:\n\
\x20 cli:\n\
\x20   useEmoji: false\n\
\x20   maximumDetail: compact\n\
---\n\
\n\
# {name}\n\
\n\
A made-up persona for the persona behaviour suite.\n"
    );
    std::fs::write(dir.join("SOUL.md"), soul).expect("SOUL.md");
    // A package must declare an avatar; the repository's own one will do.
    let avatar =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../identities/orbi/avatar.png");
    std::fs::copy(avatar, dir.join("avatar.png")).expect("avatar");
}

/// The tests share process-wide state (the transport env vars), so they run
/// one at a time.
async fn one_at_a_time() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

/// One running deployment: the main bot Mox and the persona bots Pebble and
/// Quill, sharing each thread's conversation with the people in it.
struct Deployment {
    state: Arc<ServerState>,
    model: Arc<ScriptedModel>,
    posts: Posts,
    events: tokio::sync::broadcast::Sender<Event>,
    _workspace: tempfile::TempDir,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

impl Deployment {
    async fn start(rules: Vec<(&'static str, String)>, memory: Option<Arc<dyn Memory>>) -> Self {
        let turn = one_at_a_time().await;
        let posts: Posts = Arc::default();
        let rest = fake_rest(posts.clone()).await;
        let socket = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = socket.local_addr().expect("addr").port();
        // Read once per bot when the server starts; `one_at_a_time` keeps
        // another test from changing them in between.
        unsafe { std::env::set_var("AGENTOS_DISCORD_API_URL", &rest) };
        unsafe {
            std::env::set_var(
                "AGENTOS_DISCORD_GATEWAY_URL",
                format!("ws://127.0.0.1:{port}"),
            )
        };
        let (events, _) = tokio::sync::broadcast::channel(64);
        let connected = Arc::new(AtomicUsize::new(0));
        tokio::spawn(fake_gateway(socket, events.clone(), connected.clone()));

        let workspace = tempfile::tempdir().expect("workspace");
        let identities = workspace.path().join("identities");
        identity_package(
            &identities,
            "Mox",
            "harbour master",
            &["brisk"],
            &["waffle"],
        );
        // The persona the live scenarios (`benchmarks/persona-live`) use.
        identity_package(
            &identities,
            "Pebble",
            PEBBLE_ROLE,
            &[PEBBLE_TRAIT, "dry-witted", "fond of sea metaphors"],
            &["false certainty", "corporate jargon"],
        );
        identity_package(
            &identities,
            "Quill",
            QUILL_ROLE,
            &[QUILL_TRAIT],
            &["false certainty"],
        );

        let settings = ServerSettings {
            gateway: GatewaySettings {
                discord: Some(agentos_server::DiscordGatewaySettings {
                    application_id: Some(MOX.into()),
                    bot_token: Some(MOX_TOKEN.into()),
                    channel_allowlist: vec![LOBBY.to_owned()],
                    user_bindings: vec![
                        (String::new(), ADA.0.to_owned(), "member".to_owned()),
                        (String::new(), BRAM.0.to_owned(), "member".to_owned()),
                        (String::new(), CLEO.0.to_owned(), "guest".to_owned()),
                    ],
                    // A member is granted tools explicitly (an unlisted
                    // member gets none); a guest may chat but gets no tools.
                    principal_tools: [
                        (
                            "member".to_owned(),
                            vec!["read_file".to_owned(), "shell".to_owned()],
                        ),
                        ("guest".to_owned(), Vec::new()),
                    ]
                    .into(),
                    shared_thread_sessions: true,
                    extra_bots: vec![
                        agentos_server::config::ExtraBotSettings {
                            application_id: PEBBLE.into(),
                            bot_token: Some(PEBBLE_TOKEN.into()),
                            identity_package: Some(identities.join("pebble")),
                        },
                        agentos_server::config::ExtraBotSettings {
                            application_id: QUILL.into(),
                            bot_token: Some(QUILL_TOKEN.into()),
                            identity_package: Some(identities.join("quill")),
                        },
                    ],
                    transport: Some("ws".into()),
                    ..Default::default()
                }),
            },
            ..Default::default()
        };

        let model = ScriptedModel::new(rules);
        let store: Arc<MemoryStore> = Arc::new(MemoryStore::new());
        let agent = agentos::Agent::builder()
            .name("server")
            .workspace(workspace.path())
            .model("mock/text")
            // Built-in tools on, so a person's turn has tools to offer and a
            // peer turn visibly has none.
            .with_default_tools()
            .with_provider(model.clone())
            .with_session_store(store.clone())
            .build()
            .expect("agent");
        let db_path = workspace.path().join(".agentos").join("executions.sqlite3");
        let mut config = ServerConfig::new(agent, store, db_path, settings, Vec::new())
            .with_identity_package(identities.join("mox"));
        if let Some(memory) = memory {
            config = config.with_memory(memory);
        }
        let state = ServerState::start(config).await.expect("state");
        eventually("the three bots to connect", || {
            (connected.load(Ordering::SeqCst) == 3).then_some(())
        })
        .await;
        Self {
            state,
            model,
            posts,
            events,
            _workspace: workspace,
            _turn: turn,
        }
    }

    fn say(&self, event: Event) {
        self.events.send(event).expect("the bots are connected");
    }

    fn posts(&self) -> Vec<Post> {
        self.posts.lock().expect("posts").clone()
    }

    /// The replies to message `id`, as the posting bots' tokens.
    fn repliers(&self, id: &str) -> Vec<String> {
        self.posts()
            .into_iter()
            .filter(|post| post.reply_to.as_deref() == Some(id))
            .map(|post| post.token)
            .collect()
    }

    /// Waits until `count` bots have replied to message `id`.
    async fn replied(&self, id: &str, count: usize) {
        eventually(&format!("{count} replies to {id}"), || {
            (self.repliers(id).len() >= count).then_some(())
        })
        .await;
    }

    /// Waits until the model has been asked `count` times about `needle`.
    async fn asked(&self, needle: &str, count: usize) -> Vec<ModelRequest> {
        eventually(&format!("{count} requests about {needle:?}"), || {
            let asked = self.model.asked(needle);
            (asked.len() >= count).then_some(asked)
        })
        .await
    }

    async fn stop(self) {
        self.state.shutdown().await;
    }
}

/// Polls until `found` returns something, or fails after about 10 s.
async fn eventually<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(value) = found() {
            return value;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

const BOTS: [(&str, &str); 3] = [(MOX, "Mox"), (PEBBLE, "Pebble"), (QUILL, "Quill")];

/// Cases (a), (b) and (c, bot half). The regression this suite exists for:
/// a person asked for `pwd`, later one bot greeted the others, and the
/// others answered the old `pwd` request, one of them with a tool call
/// written as text.
#[tokio::test]
async fn a_bot_greeting_is_answered_as_a_greeting_not_as_the_old_instruction() {
    let bots = Deployment::start(
        // The model misbehaves on the greeting the way it did in production.
        vec![("good to see you both", MARKUP.to_owned())],
        None,
    )
    .await;
    let thread = "thr-greeting";

    bots.say(message(
        "greet-1",
        thread,
        ADA,
        false,
        &format!("run pwd and tell me the directory <@{MOX}> <@{PEBBLE}> <@{QUILL}>"),
        &BOTS,
    ));
    let instructed = bots.asked("run pwd", 3).await;
    bots.replied("greet-1", 3).await;
    for request in &instructed {
        assert!(
            newest(request)
                .ends_with("[Ada] run pwd and tell me the directory @Mox @Pebble @Quill"),
            "a person in a shared thread is named: {}",
            newest(request)
        );
        assert!(
            !newest(request).contains("<turn>"),
            "a person's ordinary turn carries no note: {}",
            newest(request)
        );
        assert!(
            !request.tools.is_empty(),
            "a person's turn is offered the tools"
        );
    }

    // Mox greets the other two in the same thread.
    bots.say(message(
        "greet-2",
        thread,
        (MOX, "Mox"),
        true,
        &format!("hello <@{PEBBLE}> <@{QUILL}>, good to see you both"),
        &BOTS[1..],
    ));
    let greeted = bots.asked("good to see you both", 2).await;
    for request in &greeted {
        let newest = newest(request);
        // (a) the speaker is labelled as a bot, the note says so, and the
        // old instruction is in the history, not in the message to answer.
        assert!(
            newest.ends_with("[Mox, a bot] hello @Pebble @Quill, good to see you both"),
            "the bot speaker is labelled: {newest}"
        );
        assert!(
            newest.contains(
                "<turn>\nThe message you are answering was written by Mox, another AI bot"
            ),
            "the turn note names the bot: {newest}"
        );
        assert!(
            newest.contains("Do not resume, repeat or answer earlier requests"),
            "{newest}"
        );
        assert!(
            newest.contains("You have no tools in this turn"),
            "{newest}"
        );
        assert!(
            !newest.contains("run pwd"),
            "the old instruction is not the newest request: {newest}"
        );
        let history = history(request);
        assert!(
            history.contains("[Ada] run pwd and tell me the directory"),
            "the thread's conversation is shared, so the old instruction is history: {history}"
        );
        assert!(
            !history.contains("<turn>") && !history.contains("<persona>"),
            "per-turn context is never stored in the conversation: {history}"
        );
        // (b) a peer turn offers no tools.
        assert!(
            request.tools.is_empty(),
            "a peer turn has no tools: {:?}",
            request
                .tools
                .iter()
                .map(|tool| &tool.name)
                .collect::<Vec<_>>()
        );
    }

    // A later message in the same conversations runs after the greeting's
    // turns, so once it is answered the greeting's turns have ended.
    bots.say(message(
        "greet-3",
        thread,
        ADA,
        false,
        &format!("<@{PEBBLE}> <@{QUILL}> thanks, that is all"),
        &BOTS[1..],
    ));
    bots.replied("greet-3", 2).await;

    // (c) the markup-only answer to a bot is not posted at all.
    let posts = bots.posts();
    assert!(
        bots.repliers("greet-2").is_empty(),
        "no bot answers a bot with tool markup or a filler line: {posts:?}"
    );
    assert!(
        posts.iter().all(|post| !post.content.contains("tool_call")),
        "tool markup is never posted: {posts:?}"
    );
    assert!(
        posts.iter().all(|post| post.channel == thread),
        "every answer stays in the thread: {posts:?}"
    );
    assert_eq!(
        bots.model.requests().len(),
        7,
        "three instructed turns, two greeted turns (Mox does not answer itself), two thanks"
    );
    bots.stop().await;
}

/// Case (c), person half: a person never gets tool markup either. An answer
/// that is nothing else becomes the `chat.run_no_output` line, and words
/// before the markup are kept.
#[tokio::test]
async fn a_person_gets_the_no_output_line_instead_of_tool_markup() {
    let bots = Deployment::start(
        vec![
            ("list the files", MARKUP.to_owned()),
            ("what is the status", format!("Checking now.\n\n{MARKUP}")),
        ],
        None,
    )
    .await;
    let thread = "thr-markup";

    bots.say(message(
        "markup-1",
        thread,
        ADA,
        false,
        &format!("<@{MOX}> list the files"),
        &BOTS[..1],
    ));
    bots.replied("markup-1", 1).await;
    bots.say(message(
        "markup-2",
        thread,
        ADA,
        false,
        &format!("<@{MOX}> what is the status"),
        &BOTS[..1],
    ));
    bots.replied("markup-2", 1).await;

    let posts = bots.posts();
    let reply = |id: &str| -> String {
        posts
            .iter()
            .find(|post| post.reply_to.as_deref() == Some(id))
            .map(|post| post.content.clone())
            .expect("replied")
    };
    assert_eq!(
        reply("markup-1"),
        agentos_gateway::Catalog::english().text("chat.run_no_output"),
        "{posts:?}"
    );
    assert_eq!(reply("markup-2"), "Checking now.", "{posts:?}");
    assert!(
        posts.iter().all(|post| !post.content.contains("tool_call")),
        "{posts:?}"
    );
    bots.stop().await;
}

/// Case (d): one shared agent speaks as three bots. Each persona's identity
/// text is in its own turns and in no other bot's.
#[tokio::test]
async fn each_persona_reaches_only_its_own_turns() {
    let bots = Deployment::start(Vec::new(), None).await;
    let thread = "thr-persona";

    bots.say(message(
        "persona-1",
        thread,
        ADA,
        false,
        &format!("<@{MOX}> <@{PEBBLE}> <@{QUILL}> introduce yourselves"),
        &BOTS,
    ));
    let requests = bots.asked("introduce yourselves", 3).await;
    bots.replied("persona-1", 3).await;

    let with = |needle: &str| -> Vec<&ModelRequest> {
        requests
            .iter()
            .filter(|request| everything(request).contains(needle))
            .collect()
    };
    for (own, other) in [
        ((PEBBLE_ROLE, PEBBLE_TRAIT), (QUILL_ROLE, QUILL_TRAIT)),
        ((QUILL_ROLE, QUILL_TRAIT), (PEBBLE_ROLE, PEBBLE_TRAIT)),
    ] {
        let turns = with(own.0);
        assert_eq!(turns.len(), 1, "one bot speaks as {:?}", own.0);
        let newest = newest(turns[0]);
        assert!(
            newest.contains("<persona>") && newest.contains(own.1),
            "the persona block carries the bot's own identity: {newest}"
        );
        let all = everything(turns[0]);
        assert!(
            !all.contains(other.0) && !all.contains(other.1),
            "another bot's identity text is absent: {all}"
        );
    }
    // The main bot's identity comes from the agent's own instructions, not
    // from a persona block, and it carries neither extra persona.
    let plain: Vec<&ModelRequest> = requests
        .iter()
        .filter(|request| !newest(request).contains("<persona>"))
        .collect();
    assert_eq!(plain.len(), 1, "the main bot has no persona block");
    let all = everything(plain[0]);
    for foreign in [PEBBLE_ROLE, PEBBLE_TRAIT, QUILL_ROLE, QUILL_TRAIT] {
        assert!(!all.contains(foreign), "{foreign:?} leaked: {all}");
    }
    // Each answer is posted by its own bot.
    let mut repliers = bots.repliers("persona-1");
    repliers.sort();
    assert!(
        repliers[0].contains(MOX_TOKEN)
            && repliers[1].contains(PEBBLE_TOKEN)
            && repliers[2].contains(QUILL_TOKEN),
        "{repliers:?}"
    );
    bots.stop().await;
}

fn fact(value: &str) -> NewFact {
    NewFact {
        subject: "user".into(),
        kind: "prefers".into(),
        value: value.into(),
        importance: 0.9,
        expires_at_ms: None,
        supersedes: None,
    }
}

/// Case (e): memory is per bot and per user. The same person's facts with
/// another bot, and another person's facts with the same bot, never reach
/// the request, although the thread's conversation is shared.
#[tokio::test]
async fn memory_stays_with_its_bot_and_its_user() {
    let memory = Arc::new(LocalMemory::in_memory().await.expect("memory"));
    let scope = |bot: &str, user: &str| MemoryScope {
        installation_id: bot.to_owned(),
        principal_id: "member".into(),
        guild_id: Some(GUILD.into()),
        user_id: user.to_owned(),
        conversation: None,
    };
    for (bot, user, value) in [
        (PEBBLE, ADA.0, "drinks oolong"),
        (QUILL, ADA.0, "drinks espresso"),
        (PEBBLE, BRAM.0, "drinks chamomile"),
    ] {
        let saved = memory
            .remember(&scope(bot, user), &fact(value))
            .await
            .expect("remember");
        assert_eq!(saved.status, "active", "{value}");
    }
    let bots = Deployment::start(Vec::new(), Some(memory)).await;
    let thread = "thr-memory";

    bots.say(message(
        "memory-1",
        thread,
        ADA,
        false,
        &format!("<@{PEBBLE}> <@{QUILL}> what do I usually order"),
        &BOTS[1..],
    ));
    let first = bots.asked("what do I usually order", 2).await;
    bots.replied("memory-1", 2).await;
    for (role, own, foreign) in [
        (PEBBLE_ROLE, "oolong", ["espresso", "chamomile"]),
        (QUILL_ROLE, "espresso", ["oolong", "chamomile"]),
    ] {
        let request = first
            .iter()
            .find(|request| newest(request).contains(role))
            .expect("the bot's turn");
        let newest = newest(request);
        assert!(
            newest.contains("<conversation-memory>") && newest.contains(own),
            "the bot recalls its own facts about this user: {newest}"
        );
        let all = everything(request);
        for foreign in foreign {
            assert!(!all.contains(foreign), "{foreign:?} leaked: {all}");
        }
    }

    // Another person, same bot, same thread and so the same conversation.
    bots.say(message(
        "memory-2",
        thread,
        BRAM,
        false,
        &format!("<@{PEBBLE}> and what about my order"),
        &BOTS[1..2],
    ));
    let second = bots.asked("and what about my order", 1).await;
    bots.replied("memory-2", 1).await;
    let all = everything(&second[0]);
    assert!(newest(&second[0]).contains("chamomile"), "{all}");
    assert!(
        history(&second[0]).contains("what do I usually order"),
        "the two people share the thread's conversation: {all}"
    );
    for foreign in ["oolong", "espresso"] {
        assert!(
            !all.contains(foreign),
            "another user's memory ({foreign:?}) leaked through the shared conversation: {all}"
        );
    }
    bots.stop().await;
}

/// Case (f): bots that keep mentioning each other are answered
/// `MAX_BOT_HOPS` times (4, private to `src/gateway.rs`), then ignored until
/// a person speaks.
#[tokio::test]
async fn a_bot_to_bot_chain_stops_at_the_hop_limit() {
    const MAX_BOT_HOPS: usize = 4;
    let bots = Deployment::start(Vec::new(), None).await;
    let thread = "thr-hops";
    // Mox and Pebble take turns mentioning each other.
    let hop = |number: usize| -> Event {
        let (speaker, listener) = if number % 2 == 1 {
            (BOTS[0], BOTS[1])
        } else {
            (BOTS[1], BOTS[0])
        };
        message(
            &format!("hop-{number}"),
            thread,
            speaker,
            true,
            &format!("<@{}> passing note {number} along", listener.0),
            &[listener],
        )
    };

    bots.say(message(
        "hops-start",
        thread,
        ADA,
        false,
        &format!("<@{MOX}> <@{PEBBLE}> say hello to each other"),
        &BOTS[..2],
    ));
    bots.replied("hops-start", 2).await;

    for number in 1..=MAX_BOT_HOPS {
        bots.say(hop(number));
        bots.asked(&format!("passing note {number} along"), 1).await;
        bots.replied(&format!("hop-{number}"), 1).await;
    }
    // Past the limit: nobody answers.
    bots.say(hop(MAX_BOT_HOPS + 1));
    bots.say(hop(MAX_BOT_HOPS + 2));
    // An ignored message leaves nothing to wait for, and each bot reads its
    // own socket: one bot could count the person's message below (which
    // resets the hops) before another counted these two. Each socket
    // delivers in order, so once both bots have answered a message sent
    // after them, in another thread, both have counted them.
    bots.say(message(
        "hops-elsewhere",
        "thr-hops-elsewhere",
        ADA,
        false,
        &format!("<@{MOX}> <@{PEBBLE}> a word in another thread"),
        &BOTS[..2],
    ));
    bots.replied("hops-elsewhere", 2).await;
    // A person speaks, which is answered and resets the count.
    bots.say(message(
        "hops-person",
        thread,
        ADA,
        false,
        &format!("<@{MOX}> <@{PEBBLE}> are you still there"),
        &BOTS[..2],
    ));
    bots.replied("hops-person", 2).await;
    for number in [MAX_BOT_HOPS + 1, MAX_BOT_HOPS + 2] {
        assert!(
            bots.model
                .asked(&format!("passing note {number} along"))
                .is_empty(),
            "hop {number} is past the limit and starts no turn"
        );
        assert!(bots.repliers(&format!("hop-{number}")).is_empty());
    }
    assert_eq!(
        bots.model.asked("passing note").len(),
        MAX_BOT_HOPS,
        "exactly the hops within the limit were answered"
    );

    bots.say(hop(MAX_BOT_HOPS + 3));
    bots.asked(&format!("passing note {} along", MAX_BOT_HOPS + 3), 1)
        .await;
    bots.replied(&format!("hop-{}", MAX_BOT_HOPS + 3), 1).await;
    bots.stop().await;
}

/// The live scenarios as `(id, task.prompt)`.
fn live_scenarios() -> Vec<(String, String)> {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/persona-live");
    let mut scenarios: Vec<(String, String)> = std::fs::read_dir(&dir)
        .expect("benchmarks/persona-live")
        .map(|entry| entry.expect("entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonc")
        })
        .map(|path| {
            let manifest: Value =
                json5::from_str(&std::fs::read_to_string(&path).expect("manifest"))
                    .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            let field = |pointer: &str| -> String {
                manifest
                    .pointer(pointer)
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| panic!("{}: no {pointer}", path.display()))
                    .to_owned()
            };
            (field("/id"), field("/task/prompt"))
        })
        .collect();
    scenarios.sort();
    scenarios
}

/// Case (g), and the link between the two layers. A person whose role has
/// no tools is told so and offered none. And the live scenarios
/// (`benchmarks/persona-live`) are hand-written copies of what the gateway
/// sends: this fails when the roster, persona, note or label wording
/// changes, so the live suite never grades a prompt production no longer
/// sends.
#[tokio::test]
async fn the_live_scenarios_send_what_the_gateway_sends() {
    let bots = Deployment::start(Vec::new(), None).await;
    let thread = "thr-live-shape";

    bots.say(message(
        "shape-1",
        thread,
        CLEO,
        false,
        &format!("<@{PEBBLE}> who are you"),
        &BOTS[1..2],
    ));
    let person = bots.asked("who are you", 1).await.remove(0);
    bots.replied("shape-1", 1).await;
    assert!(person.tools.is_empty(), "a guest's turn has no tools");

    bots.say(message(
        "shape-2",
        thread,
        (MOX, "Mox"),
        true,
        &format!("hello <@{PEBBLE}> <@{QUILL}>, good to see you both"),
        &BOTS[1..],
    ));
    let greeting = bots
        .asked("good to see you both", 2)
        .await
        .iter()
        .map(newest)
        .find(|text| text.contains(PEBBLE_ROLE))
        .expect("Pebble's turn");
    bots.replied("shape-2", 2).await;

    // The scenario files hold no dash: the persona line's dash is a comma
    // there. Nothing else differs.
    let as_written = |text: &str| text.replace(" \u{2014} ", ", ");
    let person = as_written(&newest(&person));
    let (context, said) = person
        .split_once("[Cleo] ")
        .expect("the person is named in a shared thread");
    assert_eq!(said, "who are you");
    assert!(
        context.ends_with(
            "<turn>\nYou have no tools in this turn. Do not attempt or write out a tool call; \
             answer in plain text only.\n</turn>\n\n"
        ),
        "a person without tools is told so, and nothing about a bot: {context}"
    );

    let scenarios = live_scenarios();
    assert!(
        scenarios
            .iter()
            .any(|(id, _)| id == "persona-live-bot-greeting"),
        "{scenarios:?}"
    );
    for (id, prompt) in &scenarios {
        if id == "persona-live-bot-greeting" {
            assert_eq!(
                prompt,
                &as_written(&greeting),
                "{id} is the gateway's turn for a bot's greeting"
            );
        } else {
            let message = prompt.strip_prefix(context).unwrap_or_else(|| {
                panic!("{id} starts with the gateway's context for a person without tools:\n{context}\nbut is:\n{prompt}")
            });
            assert!(
                message.starts_with('[') && message.contains("] "),
                "{id} labels the speaker the way a shared thread does: {message}"
            );
        }
    }
    bots.stop().await;
}
