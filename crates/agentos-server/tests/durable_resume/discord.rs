//! Discord turns and permission cards across restarts. Discord itself is a
//! local stand-in that outlives the servers, as the real one does.

use std::collections::HashMap;
use std::sync::OnceLock;

use agentos_server::{DiscordGatewaySettings, GatewaySettings};
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_tungstenite::tungstenite::Message as Frame;

use super::*;

/// One message in a channel.
#[derive(Debug, Clone)]
struct Post {
    id: String,
    payload: Value,
    deleted: bool,
}

impl Post {
    fn text(&self) -> &str {
        self.payload["content"].as_str().unwrap_or_default()
    }

    /// The custom ids of its buttons.
    fn buttons(&self) -> Vec<String> {
        let rows = self.payload["components"].as_array();
        rows.into_iter()
            .flatten()
            .flat_map(|row| row["components"].as_array().cloned().unwrap_or_default())
            .filter_map(|button| button["custom_id"].as_str().map(str::to_owned))
            .collect()
    }
}

/// What Discord knows of one bot.
#[derive(Default)]
struct Bot {
    posts: Mutex<Vec<Post>>,
    reactions: Mutex<Vec<String>>,
    /// Answers to button clicks.
    clicks: Mutex<Vec<String>>,
    socket: Mutex<Option<UnboundedSender<Value>>>,
    /// Refuses this many posts that say "restarted".
    refuse_notice: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Discord {
    bots: Mutex<HashMap<String, Arc<Bot>>>,
    next: AtomicUsize,
    rest: OnceLock<String>,
    socket: OnceLock<String>,
}

impl Discord {
    fn bot(&self, token: &str) -> Arc<Bot> {
        let mut bots = self.bots.lock().expect("bots");
        bots.entry(token.to_owned()).or_default().clone()
    }
}

/// The one Discord of this process, on a runtime of its own.
fn discord() -> Arc<Discord> {
    static DISCORD: OnceLock<Arc<Discord>> = OnceLock::new();
    let discord = DISCORD.get_or_init(|| {
        let discord = Arc::new(Discord::default());
        let (ready, started) = std::sync::mpsc::channel();
        let served = discord.clone();
        std::thread::spawn(move || {
            runtime().block_on(async move {
                let rest = tokio::net::TcpListener::bind("127.0.0.1:0").await;
                let rest = rest.expect("rest");
                let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await;
                let socket = socket.expect("socket");
                let url = format!("http://{}", rest.local_addr().expect("address"));
                served.rest.set(url).expect("once");
                let url = format!("ws://{}", socket.local_addr().expect("address"));
                served.socket.set(url).expect("once");
                ready.send(()).expect("ready");
                tokio::spawn(sockets(socket, served.clone()));
                axum::serve(rest, rest_api(served)).await.expect("serve");
            });
        });
        started.recv().expect("started");
        discord
    });
    static ENV: std::sync::Once = std::sync::Once::new();
    ENV.call_once(|| unsafe {
        std::env::set_var("AGENTOS_DISCORD_API_URL", discord.rest.get().expect("url"));
        std::env::set_var(
            "AGENTOS_DISCORD_GATEWAY_URL",
            discord.socket.get().expect("url"),
        );
    });
    discord.clone()
}

type Asked = State<Arc<Discord>>;
type Answered = (StatusCode, axum::Json<Value>);

fn asking(discord: &Discord, headers: &HeaderMap) -> Arc<Bot> {
    let token = headers.get("authorization").and_then(|v| v.to_str().ok());
    discord.bot(token.unwrap_or_default().trim_start_matches("Bot "))
}

fn rest_api(discord: Arc<Discord>) -> axum::Router {
    use axum::routing::{get, post, put};
    let ok = async || axum::Json(json!({}));
    axum::Router::new()
        .route("/channels/{channel}/messages", post(create))
        .route(
            "/channels/{channel}/messages/{message}",
            axum::routing::patch(ok).delete(delete),
        )
        .route(
            "/channels/{channel}/messages/{message}/reactions/{emoji}/@me",
            put(react).delete(ok),
        )
        .route("/channels/{channel}/typing", post(ok))
        // Every channel is a direct message.
        .route(
            "/channels/{channel}",
            get(async || axum::Json(json!({ "type": 1 }))),
        )
        .route("/interactions/{id}/{token}/callback", post(clicked))
        .route(
            "/webhooks/{app}/{token}/messages/@original",
            axum::routing::patch(clicked),
        )
        .route("/webhooks/{app}/{token}", post(clicked))
        .with_state(discord)
}

async fn create(
    State(discord): Asked,
    headers: HeaderMap,
    axum::Json(payload): axum::Json<Value>,
) -> Answered {
    let bot = asking(&discord, &headers);
    let text = payload["content"].as_str().unwrap_or_default();
    if text.contains("restarted") && bot.refuse_notice.swap(false, Ordering::SeqCst) {
        return (StatusCode::FORBIDDEN, axum::Json(json!({})));
    }
    let mut posts = bot.posts.lock().expect("posts");
    // The same nonce again returns the message that is there.
    let nonce = &payload["nonce"];
    let same = posts
        .iter()
        .find(|post| !nonce.is_null() && post.payload["nonce"] == *nonce);
    let id = match same {
        Some(post) => post.id.clone(),
        None => {
            let id = format!("post-{}", discord.next.fetch_add(1, Ordering::SeqCst));
            posts.push(Post {
                id: id.clone(),
                payload,
                deleted: false,
            });
            id
        }
    };
    (StatusCode::OK, axum::Json(json!({ "id": id })))
}

async fn delete(
    State(discord): Asked,
    headers: HeaderMap,
    UrlPath((_channel, message)): UrlPath<(String, String)>,
) -> StatusCode {
    let bot = asking(&discord, &headers);
    for post in bot.posts.lock().expect("posts").iter_mut() {
        post.deleted |= post.id == message;
    }
    StatusCode::NO_CONTENT
}

async fn react(
    State(discord): Asked,
    headers: HeaderMap,
    UrlPath((_channel, message, emoji)): UrlPath<(String, String, String)>,
) -> StatusCode {
    let bot = asking(&discord, &headers);
    let mut reactions = bot.reactions.lock().expect("reactions");
    reactions.push(format!("{message} {emoji}"));
    StatusCode::NO_CONTENT
}

/// Interaction answers carry no bot token; the interaction token names the
/// bot instead.
async fn clicked(
    State(discord): Asked,
    UrlPath((_, token)): UrlPath<(String, String)>,
    axum::Json(payload): axum::Json<Value>,
) -> axum::Json<Value> {
    let bot = discord.bot(&token);
    bot.clicks.lock().expect("clicks").push(payload.to_string());
    axum::Json(json!({}))
}

async fn sockets(listener: tokio::net::TcpListener, discord: Arc<Discord>) {
    while let Ok((stream, _)) = listener.accept().await {
        let discord = discord.clone();
        tokio::spawn(async move {
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let hello = json!({ "op": 10, "d": { "heartbeat_interval": 30_000 } });
            if ws.send(Frame::from(hello.to_string())).await.is_err() {
                return;
            }
            let Some(Ok(identify)) = ws.next().await else {
                return;
            };
            let identify: Value =
                serde_json::from_str(identify.to_text().unwrap_or("{}")).unwrap_or_default();
            let token = identify["d"]["token"].as_str().unwrap_or_default();
            let ready = json!({ "op": 0, "t": "READY", "s": 1,
                "d": { "session_id": "s", "resume_gateway_url": "" } });
            if ws.send(Frame::from(ready.to_string())).await.is_err() {
                return;
            }
            let (tx, mut events) = unbounded_channel::<Value>();
            let bot = discord.bot(token);
            *bot.socket.lock().expect("socket") = Some(tx);
            let mut seq = 1;
            loop {
                tokio::select! {
                    event = events.recv() => {
                        let Some(mut event) = event else { return };
                        seq += 1;
                        event["op"] = json!(0);
                        event["s"] = json!(seq);
                        if ws.send(Frame::from(event.to_string())).await.is_err() {
                            return;
                        }
                    }
                    frame = ws.next() => match frame {
                        Some(Ok(_)) => {}
                        _ => return,
                    },
                }
            }
        });
    }
}

/// A world whose server has a Discord bot. Every world has a bot, a person
/// and a channel of its own, because the server keeps some of that per
/// process.
struct Chat {
    world: World,
    bot: Arc<Bot>,
    tag: String,
}

impl Chat {
    fn new(tag: &str, answers: Vec<Answer>) -> Self {
        Self::with(World::new(answers), tag)
    }

    fn with(mut world: World, tag: &str) -> Self {
        world.settings.gateway = gateway(tag);
        // Set before a server reads it.
        let bot = discord().bot(&format!("token-{tag}"));
        Self {
            world,
            bot,
            tag: tag.to_owned(),
        }
    }

    fn start(&self) -> Server {
        *self.bot.socket.lock().expect("socket") = None;
        let server = self.world.start();
        server.until("the bot is connected", async |_| {
            self.bot
                .socket
                .lock()
                .expect("socket")
                .is_some()
                .then_some(())
        });
        server
    }

    fn event(&self, kind: &str, payload: Value) {
        let socket = self.bot.socket.lock().expect("socket");
        let sent = socket
            .as_ref()
            .expect("connected")
            .send(json!({ "t": kind, "d": payload }));
        sent.expect("sent");
    }

    fn say(&self, id: &str, text: &str) {
        self.event("MESSAGE_CREATE", message(&self.tag, id, text));
    }

    fn click(&self, user: &str, button: &str) {
        let n = self.bot.clicks.lock().expect("clicks").len();
        self.event(
            "INTERACTION_CREATE",
            json!({
                "id": format!("click-{n}"),
                "type": 3,
                "token": format!("token-{}", self.tag),
                "channel_id": format!("dm-{}", self.tag),
                "user": { "id": format!("{user}-{}", self.tag), "username": user },
                "data": { "custom_id": button, "component_type": 2 },
            }),
        );
    }

    fn posts(&self) -> Vec<Post> {
        let posts = self.bot.posts.lock().expect("posts");
        posts.iter().filter(|post| !post.deleted).cloned().collect()
    }

    /// What is there to read in the channel, without cards.
    fn texts(&self) -> Vec<String> {
        let posts = self.posts();
        let texts = posts.iter().map(|post| post.text().to_owned());
        texts.filter(|text| !text.is_empty()).collect()
    }

    fn cards(&self) -> Vec<Post> {
        let posts = self.posts();
        posts
            .into_iter()
            .filter(|post| !post.buttons().is_empty())
            .collect()
    }

    /// Waits for a card and returns its button for `kind`. The outbox knows
    /// then that it arrived: a server killed before that sends it again.
    fn button(&self, server: &Server, kind: &str) -> String {
        server.until("a card is posted", async |state| {
            let pool = state.store.sqlite_pool_handle().expect("pool");
            let open = "SELECT COUNT(*) FROM gateway_outbox WHERE state != 'delivered'";
            let open: i64 = sqlx::query_scalar(open)
                .fetch_one(&pool)
                .await
                .expect("outbox");
            if open > 0 {
                return None;
            }
            let card = self.cards().pop()?;
            let prefix = format!("gw:{kind}:");
            card.buttons()
                .into_iter()
                .find(|id| id.starts_with(&prefix))
        })
    }

    /// Waits until the channel shows `text`.
    fn read(&self, server: &Server, text: &str) {
        server.until(&format!("the channel says {text:?}"), async |_| {
            self.texts()
                .iter()
                .any(|line| line.contains(text))
                .then_some(())
        });
    }

    fn ran(&self, server: &Server, times: usize) {
        server.until("the call runs", async |_| {
            (self.world.ran().len() == times).then_some(())
        });
    }

    /// Waits until a message has joined the running turn.
    fn taken(&self, server: &Server, message: &str) {
        let start = format!("{message} ↪");
        server.until("the message is taken", async |_| {
            let reactions = self.bot.reactions.lock().expect("reactions");
            reactions
                .iter()
                .any(|line| line.starts_with(&start))
                .then_some(())
        });
    }

    /// Waits until nothing of a turn is left, then a moment longer for
    /// anything that should not come.
    fn settle(&self, server: &Server) {
        server.until("every turn is over", async |state| {
            quiet(state).await.then_some(())
        });
        std::thread::sleep(Duration::from_millis(150));
    }

    /// The one answer, which must be a reply to message `id`.
    fn only_answer(&self, server: &Server, id: &str) -> String {
        self.settle(server);
        let posts: Vec<_> = self.posts();
        let texts: Vec<_> = posts.iter().filter(|p| !p.text().is_empty()).collect();
        assert_eq!(texts.len(), 1, "{texts:?}");
        let reference = &texts[0].payload["message_reference"]["message_id"];
        assert_eq!(reference, id, "it is a reply: {texts:?}");
        texts[0].text().to_owned()
    }
}

fn message(tag: &str, id: &str, text: &str) -> Value {
    json!({
        "id": format!("{id}-{tag}"),
        "channel_id": format!("dm-{tag}"),
        "author": { "id": format!("ann-{tag}"), "username": "ann" },
        "content": text,
    })
}

fn gateway(tag: &str) -> GatewaySettings {
    let person = |name: &str, principal: &str| {
        (String::new(), format!("{name}-{tag}"), principal.to_owned())
    };
    let tools = vec!["act".to_owned(), "look".to_owned()];
    GatewaySettings {
        discord: Some(DiscordGatewaySettings {
            application_id: Some(format!("app-{tag}")),
            bot_token: Some(format!("token-{tag}")),
            transport: Some("ws".into()),
            busy_input_mode: Some("steer".into()),
            user_bindings: vec![person("ann", "member"), person("bob", "member")],
            principal_tools: [("member".to_owned(), tools)].into_iter().collect(),
            ..Default::default()
        }),
    }
}

/// Whether no turn, run or follow-up is open.
async fn quiet(state: &ServerState) -> bool {
    let pool = state.store.sqlite_pool_handle().expect("pool");
    let open: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM gateway_turns WHERE status IN ('starting', 'running')) \
              + (SELECT COUNT(*) FROM gateway_interrupted_turns) \
              + (SELECT COUNT(*) FROM gateway_inbox \
                   WHERE state IN ('queued', 'claimed', 'steered')) \
              + (SELECT COUNT(*) FROM executions \
                   WHERE status NOT IN ('completed', 'failed', 'cancelled'))",
    )
    .fetch_one(&pool)
    .await
    .expect("open work");
    open == 0
}

fn one_call() -> Vec<Answer> {
    vec![
        Answer::Calls(vec![held("act", "a")]),
        Answer::Text("all done"),
    ]
}

// spec: durable-execution.R-002
// spec: durable-execution.R-023
#[test]
fn a_killed_turn_is_answered_once_as_a_reply() {
    let chat = Chat::new("killed", one_call());
    let server = chat.start();
    chat.say("m1", "go");
    chat.ran(&server, 1);
    // The status line that a killed server leaves behind.
    chat.read(&server, "⏳");
    server.until("the server knows it too", async |state| {
        let pool = state.store.sqlite_pool_handle().expect("pool");
        let status = "SELECT progress_message_id FROM gateway_turns";
        let status: Option<String> = sqlx::query_scalar(status)
            .fetch_one(&pool)
            .await
            .expect("status");
        status
    });
    server.kill();

    let server = chat.start();
    let answer = chat.only_answer(&server, "m1-killed");
    assert_eq!(answer, "all done");
    assert_eq!(chat.world.ran(), ["a"]);
}

// spec: durable-execution.R-023
#[test]
fn a_deploy_during_a_turn_goes_unnoticed() {
    let mut chat = Chat::new("deploy", one_call());
    chat.world.settings.execution.shutdown_grace = Duration::from_secs(20);
    let server = chat.start();
    chat.say("m1", "go");
    chat.ran(&server, 1);
    let open = server.open.clone();
    server.runtime.spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        open.cancel();
    });
    server.stop();
    assert!(chat.texts().is_empty(), "{:?}", chat.texts());

    let server = chat.start();
    assert_eq!(chat.only_answer(&server, "m1-deploy"), "all done");
    assert_eq!(chat.world.last_results(), ["ran a"]);
}

/// The run was over, but its answer had not reached the channel.
// spec: durable-execution.R-023
#[test]
fn an_answer_that_was_not_sent_yet_is_sent_after_the_restart() {
    for (tag, claimed) in [("unsent", false), ("sending", true)] {
        let chat = Chat::new(tag, vec![Answer::Text("all done")]);
        let server = chat.start();
        chat.say("m1", "go");
        chat.read(&server, "all done");
        chat.settle(&server);
        // As if the server had died a moment earlier.
        let pool = server.state.store.sqlite_pool_handle().expect("pool");
        server.runtime.block_on(async {
            let deliveries = if claimed {
                "UPDATE gateway_deliveries SET state = 'reserved'"
            } else {
                "DELETE FROM gateway_deliveries"
            };
            let turn = "UPDATE gateway_turns SET status = 'running'";
            for statement in [deliveries, turn] {
                sqlx::query(statement).execute(&pool).await.expect("undo");
            }
        });
        if !claimed {
            chat.bot.posts.lock().expect("posts").clear();
        }
        server.kill();

        let server = chat.start();
        let answer = chat.only_answer(&server, &format!("m1-{tag}"));
        assert_eq!(answer, "all done", "{tag}");
        assert_eq!(chat.world.requests(), 1, "{tag}");
    }
}

// spec: durable-execution.R-024
#[test]
fn stop_works_on_a_turn_that_went_on() {
    let chat = Chat::new(
        "stop",
        vec![
            Answer::Calls(vec![held("look", "a")]),
            Answer::Text("never"),
        ],
    );
    let server = chat.start();
    chat.say("m1", "go");
    chat.ran(&server, 1);
    server.kill();

    let server = chat.start();
    chat.ran(&server, 2);
    chat.say("m2", "stop");
    chat.settle(&server);
    let texts = chat.texts();
    assert_eq!(texts.len(), 1, "only the reply to stop: {texts:?}");
    assert_eq!(chat.world.requests(), 1);
}

// spec: durable-execution.R-024
// spec: durable-execution.R-025
#[test]
fn follow_ups_from_before_and_after_the_restart_are_read_once() {
    let chat = Chat::new(
        "steer",
        vec![
            Answer::Calls(vec![("look", json!({ "n": "a", "until": "first" }))]),
            Answer::Calls(vec![held("look", "b")]),
            Answer::Text("all done"),
        ],
    );
    let server = chat.start();
    chat.say("m1", "go");
    chat.ran(&server, 1);
    chat.say("m2", "first extra");
    chat.taken(&server, "m2-steer");
    // The run reads it with the result of this call, then calls again.
    std::fs::write(chat.world.root.join("first"), "").expect("first");
    chat.ran(&server, 2);
    server.kill();
    let read = |text: &str| {
        let requests = chat.world.requests.lock().expect("requests");
        let last = requests.last().expect("a request");
        let blocks = last.messages.iter().flat_map(|message| &message.content);
        blocks
            .filter(|block| matches!(block, ContentBlock::Text { text: t } if t.contains(text)))
            .count()
    };
    assert_eq!(read("first extra"), 1);

    let server = chat.start();
    chat.ran(&server, 3);
    chat.say("m3", "second extra");
    chat.taken(&server, "m3-steer");
    server.open.cancel();
    chat.settle(&server);
    assert_eq!(chat.world.requests(), 3, "neither got a turn of its own");

    assert_eq!((read("first extra"), read("second extra")), (1, 1));
    let answers = chat.texts().iter().filter(|t| *t == "all done").count();
    assert_eq!(answers, 1, "{:?}", chat.texts());
}

// spec: durable-execution.R-025
#[test]
fn a_follow_up_the_run_had_not_read_reaches_it_after_the_restart() {
    let chat = Chat::new("unread", one_call());
    let server = chat.start();
    chat.say("m1", "go");
    chat.ran(&server, 1);
    chat.say("m2", "an extra");
    chat.taken(&server, "m2-unread");
    server.kill();

    let server = chat.start();
    chat.settle(&server);
    let requests = chat.world.requests.lock().expect("requests");
    let last = format!("{:?}", requests.last().expect("a request").messages);
    assert_eq!(last.matches("an extra").count(), 1, "{last}");
    assert_eq!(requests.len(), 2, "no turn of its own");
}

/// Kills the server three times during the same call.
fn crash_three_times(chat: &Chat) -> Server {
    let mut server = chat.start();
    chat.say("m1", "go");
    for crash in 1..=3 {
        chat.ran(&server, crash + 1);
        server.kill();
        server = chat.start();
    }
    server
}

// spec: durable-execution.R-026
#[test]
fn a_turn_that_cannot_go_on_says_what_may_have_run() {
    let chat = Chat::new(
        "ended",
        vec![Answer::Calls(vec![
            call("act", "pushed-it"),
            held("look", "a"),
        ])],
    );
    chat.bot.refuse_notice.store(true, Ordering::SeqCst);
    let server = chat.start();
    chat.say("m1", "go");
    chat.ran(&server, 2);
    // `act` ended, but nobody saved how. Its result is saved just after it
    // ran, so wait for that before taking it away.
    let pool = server.state.store.sqlite_pool_handle().expect("pool");
    server.until("the result of `act` is saved", async |_| {
        let saved = "SELECT COUNT(*) FROM run_steps WHERE tool = 'act' AND finished_ms IS NOT NULL";
        let saved: i64 = sqlx::query_scalar(saved)
            .fetch_one(&pool)
            .await
            .expect("steps");
        (saved == 1).then_some(())
    });
    server.runtime.block_on(async {
        let forget = "UPDATE run_steps SET finished_ms = NULL, content = NULL WHERE tool = 'act'";
        sqlx::query(forget).execute(&pool).await.expect("forget");
        let old = "UPDATE run_progress SET crashes = 2, crash_mark = 9";
        sqlx::query(old).execute(&pool).await.expect("crashes");
    });
    server.kill();

    // The first notice is refused, the next start tries again.
    let server = chat.start();
    std::thread::sleep(Duration::from_millis(300));
    assert!(chat.texts().is_empty(), "{:?}", chat.texts());
    server.kill();
    let server = chat.start();
    chat.settle(&server);

    let texts = chat.texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("restarted"), "{texts:?}");
    assert!(
        texts[0].contains("pushed-it"),
        "it names the call: {texts:?}"
    );
    assert!(!texts[0].contains("look"), "reading is no risk: {texts:?}");
}

// spec: durable-execution.R-026
#[test]
fn a_turn_that_keeps_crashing_the_server_ends_with_a_notice() {
    let chat = Chat::new(
        "crashes",
        vec![Answer::Calls(vec![call("act", "x"), held("look", "a")])],
    );
    let server = crash_three_times(&chat);
    chat.settle(&server);
    let texts = chat.texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("restarted"), "{texts:?}");
}

fn asks(tag: &str) -> Chat {
    let chat = Chat::new(
        tag,
        vec![Answer::Calls(vec![call("act", "a")]), Answer::Text("done")],
    );
    chat.world.set_rule(Rule::Ask);
    chat
}

// spec: durable-execution.R-017
#[test]
fn the_buttons_of_a_card_work_after_a_restart() {
    for planned in [true, false] {
        let tag = if planned { "card-stop" } else { "card-kill" };
        let chat = asks(tag);
        let server = chat.start();
        chat.say("m1", "go");
        let allow = chat.button(&server, "pmallow");
        if planned {
            server.stop()
        } else {
            server.kill()
        }

        let server = chat.start();
        // Not everybody may answer it.
        chat.click("bob", &allow);
        server.until("bob is told", async |_| {
            (!chat.bot.clicks.lock().expect("clicks").is_empty()).then_some(())
        });
        assert!(chat.world.ran().is_empty());
        chat.click("ann", &allow);
        assert_eq!(chat.only_answer(&server, &format!("m1-{tag}")), "done");
        assert_eq!(chat.world.ran(), ["a"]);
        assert_eq!(chat.cards().len(), 1, "no second card");
        assert_eq!(chat.world.requests(), 2);
    }
}

/// One run slot, taken by another run: the click comes before the run that
/// asked is back.
// spec: durable-execution.R-017
#[test]
fn a_click_before_the_run_is_back_counts() {
    let mut chat = asks("early");
    chat.world.settings.execution.max_concurrent_runs = 1;
    let server = chat.start();
    // Older than the turn, so it gets the only slot after the restart.
    let other = server.submit();
    let card = server.card(&other);
    chat.say("m1", "go");
    let allow = chat.button(&server, "pmallow");
    server.stop();

    chat.world.set_rule(Rule::Allow);
    chat.world.hold_all = true;
    let server = chat.start();
    drop(card);
    chat.ran(&server, 1);
    chat.world.set_rule(Rule::Ask);
    chat.click("ann", &allow);
    server.until("the click is answered", async |_| {
        (!chat.bot.clicks.lock().expect("clicks").is_empty()).then_some(())
    });
    server.open.cancel();
    assert_eq!(chat.only_answer(&server, "m1-early"), "done");
    assert_eq!(chat.world.ran().len(), 2);
}

/// Marks the waiting card as allowed, as a click does just before the
/// server dies.
fn allowed_just_before(server: &Server) {
    let pool = server.state.store.sqlite_pool_handle().expect("pool");
    let allow = "UPDATE permission_requests SET state = 'allowed_once' WHERE state = 'pending'";
    let done = server
        .runtime
        .block_on(sqlx::query(allow).execute(&pool))
        .expect("allow");
    assert_eq!(done.rows_affected(), 1);
}

// spec: durable-execution.R-018
#[test]
fn an_answer_given_just_before_the_restart_counts_for_that_call() {
    let chat = asks("answered");
    let server = chat.start();
    chat.say("m1", "go");
    chat.button(&server, "pmallow");
    allowed_just_before(&server);
    server.kill();

    let server = chat.start();
    assert_eq!(chat.only_answer(&server, "m1-answered"), "done");
    assert_eq!(chat.world.ran(), ["a"]);
    assert_eq!(chat.cards().len(), 1);
}

// spec: durable-execution.R-018
#[test]
fn an_answer_does_not_count_for_a_call_that_had_started() {
    let chat = Chat::new(
        "started",
        vec![
            Answer::Calls(vec![held("act", "a")]),
            Answer::Calls(vec![held("act", "a")]),
            Answer::Text("done"),
        ],
    );
    chat.world.set_rule(Rule::Ask);
    let server = chat.start();
    chat.say("m1", "go");
    let allow = chat.button(&server, "pmallow");
    chat.click("ann", &allow);
    chat.ran(&server, 1);
    server.kill();

    let server = chat.start();
    server.until("a second card", async |_| {
        (chat.cards().len() == 2).then_some(())
    });
    assert_eq!(chat.world.ran(), ["a"]);
    let deny = chat.button(&server, "pmdeny");
    chat.click("ann", &deny);
    assert_eq!(chat.only_answer(&server, "m1-started"), "done");
    assert_eq!(chat.world.ran(), ["a"]);
}

// spec: durable-execution.R-019
#[test]
fn a_rule_that_denies_now_wins_over_the_card() {
    let chat = asks("denied");
    let server = chat.start();
    chat.say("m1", "go");
    chat.button(&server, "pmallow");
    allowed_just_before(&server);
    server.kill();

    chat.world.set_rule(Rule::Deny);
    let server = chat.start();
    assert_eq!(chat.only_answer(&server, "m1-denied"), "done");
    assert!(chat.world.ran().is_empty());
}

/// A card nobody can use any more must not stay open.
// spec: durable-execution.R-019
#[test]
fn a_waiting_card_of_a_call_that_is_denied_now_is_closed() {
    let chat = asks("closed");
    let server = chat.start();
    chat.say("m1", "go");
    let allow = chat.button(&server, "pmallow");
    server.kill();

    chat.world.set_rule(Rule::Deny);
    let server = chat.start();
    assert_eq!(chat.only_answer(&server, "m1-closed"), "done");
    chat.click("ann", &allow);
    server.until("the click is answered", async |_| {
        (!chat.bot.clicks.lock().expect("clicks").is_empty()).then_some(())
    });
    assert!(chat.world.ran().is_empty());
    let pool = server.state.store.sqlite_pool_handle().expect("pool");
    let states: Vec<(String,)> = server
        .runtime
        .block_on(sqlx::query_as("SELECT state FROM permission_requests").fetch_all(&pool))
        .expect("states");
    assert_eq!(states, [("cancelled".to_owned(),)]);
}

const CHILD_TAG: &str = "DURABLE_CHAT_TAG";
const CHILD_DIR: &str = "DURABLE_CHAT_DIR";
const CHILD_COMMIT: &str = "DURABLE_CHAT_COMMIT";

fn chat_script() -> Vec<Answer> {
    vec![
        Answer::Calls(vec![call("act", "w1"), call("look", "r1")]),
        Answer::Calls(vec![call("act", "w2")]),
        Answer::Text("all done"),
    ]
}

/// The server that gets killed; does nothing when it is run as a test. Its
/// Discord is in the parent.
#[test]
fn killed_chat_child() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let tag = std::env::var(CHILD_TAG).expect("tag");
    let commit = std::env::var(CHILD_COMMIT).expect("commit");
    let mut world = World::at(&dir, chat_script());
    world.settings.gateway = gateway(&tag);
    runtime().block_on(async {
        let sessions = killed_at(&dir, commit.parse().expect("commit"), || true).await;
        let state = world.server(sessions, &CancellationToken::new()).await;
        let pool = state.store.sqlite_pool_handle().expect("pool");
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM executions")
                .fetch_one(&pool)
                .await
                .expect("runs");
            if runs > 0 && quiet(&state).await {
                break;
            }
        }
    });
}

/// SC-001 for Discord: killed at every commit of a turn, the person gets
/// exactly one answer and is never asked to send the message again.
// spec: durable-execution.R-023
#[test]
fn killed_at_every_save_point_a_turn_is_answered_once() {
    let discord = discord();
    let mut all_kills = 0;
    let mut answered = 0;
    for second in [usize::MAX, 12, 20] {
        let (kills, cases) = at_every_commit(|commit| {
            let dir = tempfile::tempdir().expect("tempdir");
            let tag = format!("kill-{second}-{commit}");
            let bot = discord.bot(&format!("token-{tag}"));
            let mut said = false;
            let mut child = |commit: usize| {
                *bot.socket.lock().expect("socket") = None;
                let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
                    .args(["--exact", "discord::killed_chat_child", "--nocapture"])
                    .env(CHILD_DIR, dir.path())
                    .env(CHILD_TAG, &tag)
                    .env(CHILD_COMMIT, commit.to_string())
                    .env("AGENTOS_DISCORD_API_URL", discord.rest.get().expect("url"))
                    .env(
                        "AGENTOS_DISCORD_GATEWAY_URL",
                        discord.socket.get().expect("url"),
                    )
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .expect("child");
                let began = std::time::Instant::now();
                loop {
                    if let Some(status) = child.try_wait().expect("child") {
                        use std::os::unix::process::ExitStatusExt;
                        let killed = status.signal() == Some(libc::SIGKILL);
                        assert!(killed || status.success(), "{tag}: {status}");
                        return !killed;
                    }
                    if !accepted(dir.path()) {
                        // Discord sends a message again that nobody took.
                        let socket = bot.socket.lock().expect("socket").take();
                        if let Some(socket) = socket {
                            let event = json!({
                                "t": "MESSAGE_CREATE",
                                "d": message(&tag, "m1", "go"),
                            });
                            said |= socket.send(event).is_ok();
                            std::mem::forget(socket);
                        }
                    }
                    if began.elapsed() > Duration::from_secs(30) {
                        let _ = child.kill();
                        panic!("{tag}: the turn never ends");
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            };
            if child(commit) {
                return None;
            }
            let mut kills = 1;
            if !child(second) {
                kills += 1;
                assert!(child(usize::MAX));
            }

            let posts = bot.posts.lock().expect("posts");
            let texts: Vec<_> = posts
                .iter()
                .filter(|post| !post.deleted)
                .map(Post::text)
                .collect();
            assert_eq!(texts, ["all done"], "{tag}");
            let ran = ran(&dir.path().join("ran.log"));
            for write in ["w1", "w2"] {
                let times = ran.iter().filter(|n| *n == write).count();
                assert!(times <= 1, "{tag}: {write} ran {times} times");
            }
            Some(kills)
        });
        all_kills += kills;
        answered += cases;
    }
    println!("{all_kills} kills, {answered} turns, each answered once, 0 writes made twice");
    assert!(all_kills >= 100, "only {all_kills} kills");
}

/// Whether a killed server had accepted the message.
fn accepted(dir: &Path) -> bool {
    let path = dir.join("db.sqlite3");
    if !path.exists() {
        return false;
    }
    let count = std::process::Command::new("sqlite3")
        .arg(&path)
        .arg("SELECT COUNT(*) FROM executions")
        .output();
    count.is_ok_and(|output| output.stdout.first().is_some_and(|digit| *digit != b'0'))
}
