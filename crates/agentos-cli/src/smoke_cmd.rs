//! `agentos smoke`: checks after a deploy that a Discord bot can answer.
//!
//! The main bot posts one message in the configured notify channel that
//! mentions the first extra bot and asks for the word `ok`. The extra bot
//! answers it like any message from a sibling bot (as the `peer`
//! principal, no tools). The command polls the channel, and the thread the
//! extra bot opens from the ping, for that bot's reply.
//!
//! Everything goes through the Discord REST API with the bot tokens of the
//! configuration. It does not use the server's HTTP API, so it works
//! while the API key is unknown to the caller, and it never prints a token.
//!
//! Exit codes: 0 the bot answered (or, with one bot only, the token and
//! channel check passed), 1 it did not, 2 smoke testing is not configured
//! (no notify channel or no main bot token), so a script can tell "not
//! configured" from "failed".

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentos_gateway_discord::{DiscordApi, HttpDiscordApi};
use agentos_server::{DiscordGatewaySettings, ServerSettings};
use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::config_resolve::ResolvedConfig;

pub const EXIT_FAILED: i32 = 1;
pub const EXIT_NOT_CONFIGURED: i32 = 2;
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// A reply this short or shorter is printed; a longer one only by length.
const PRINT_LIMIT: usize = 200;
/// How the status message of a turn that still works starts (`progress.line`
/// in the message catalog). It shows that the bot is up, not that it answers.
const STATUS_MARK: char = '\u{23f3}';

/// What the command will do, decided from the configuration alone.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// The main bot pings `target`, an extra bot, in `channel`.
    Ping {
        token: String,
        channel: String,
        target: String,
    },
    /// One bot only: nobody to ping, so the token and the channel are
    /// checked instead.
    SingleBot { token: String, channel: String },
}

#[derive(Debug, PartialEq, Eq)]
pub struct NotConfigured(pub String);

/// Picks the check. Needs the notify channel (where owner alerts go) and
/// the main bot's token; the target is the first extra bot with a token.
pub fn plan(settings: Option<&DiscordGatewaySettings>) -> Result<Plan, NotConfigured> {
    let discord = settings.ok_or_else(|| {
        NotConfigured("server.gateway.discord is not configured, no bot to test".into())
    })?;
    let channel = discord
        .notify_channel
        .clone()
        .filter(|channel| !channel.is_empty())
        .ok_or_else(|| {
            NotConfigured(
                "no notify channel: set server.gateway.discord.notify_channel to the channel \
                 the smoke test may post in"
                    .into(),
            )
        })?;
    let token = discord
        .bot_token
        .clone()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| NotConfigured("the main bot has no bot_token".into()))?;
    let target = discord
        .extra_bots
        .iter()
        .find(|bot| bot.bot_token.is_some())
        .map(|bot| bot.application_id.clone());
    Ok(match target {
        Some(target) => Plan::Ping {
            token,
            channel,
            target,
        },
        None => Plan::SingleBot { token, channel },
    })
}

#[derive(Debug)]
pub enum Outcome {
    Replied {
        elapsed: Duration,
        length: usize,
        /// The reply itself, only when it is short.
        text: Option<String>,
    },
    TimedOut {
        elapsed: Duration,
    },
    /// The single-bot check passed.
    Checked,
}

/// The message the main bot posts.
pub fn ping_text(target: &str, version: &str) -> String {
    format!("<@{target}> deploy smoke test v{version}: reply with the word ok")
}

/// Runs the plan against Discord (`api` carries the bot token).
pub async fn execute(
    api: Arc<dyn DiscordApi>,
    plan: &Plan,
    version: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<Outcome> {
    match plan {
        Plan::SingleBot { channel, .. } => {
            api.current_user()
                .await
                .map_err(|error| anyhow::anyhow!("the bot token is not accepted: {error}"))?;
            api.channel_info(channel)
                .await
                .map_err(|error| anyhow::anyhow!("the notify channel is not reachable: {error}"))?;
            Ok(Outcome::Checked)
        }
        Plan::Ping {
            channel, target, ..
        } => {
            let posted = api
                .create_message(channel, &json!({ "content": ping_text(target, version) }))
                .await
                .map_err(|error| anyhow::anyhow!("posting the ping failed: {error}"))?;
            let ping_id = posted
                .get("id")
                .and_then(Value::as_str)
                .context("Discord did not return the id of the ping")?
                .to_owned();
            let started = Instant::now();
            loop {
                if let Some(text) = find_reply(api.as_ref(), channel, &ping_id, target).await {
                    let length = text.chars().count();
                    return Ok(Outcome::Replied {
                        elapsed: started.elapsed(),
                        length,
                        text: (length <= PRINT_LIMIT).then_some(text),
                    });
                }
                if started.elapsed() >= timeout {
                    return Ok(Outcome::TimedOut {
                        elapsed: started.elapsed(),
                    });
                }
                tokio::time::sleep(poll).await;
            }
        }
    }
}

/// The text of a message from `target` posted after the ping, in the
/// channel or in the thread the bot opened from the ping (a thread's id is
/// the id of its starter message). A failed lookup counts as "no reply
/// yet": the thread does not exist until the bot opens it.
async fn find_reply(
    api: &dyn DiscordApi,
    channel: &str,
    ping_id: &str,
    target: &str,
) -> Option<String> {
    for surface in [channel, ping_id] {
        let Ok(messages) = api.messages_after(surface, Some(ping_id), 50).await else {
            continue;
        };
        let reply = messages.iter().find(|message| {
            message.pointer("/author/id").and_then(Value::as_str) == Some(target)
                && message
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|content| {
                        let content = content.trim();
                        !content.is_empty() && !content.starts_with(STATUS_MARK)
                    })
        });
        if let Some(reply) = reply {
            return reply
                .get("content")
                .and_then(Value::as_str)
                .map(|content| content.trim().to_owned());
        }
    }
    None
}

/// Name of the thread the deploy checks post in.
const DEPLOY_THREAD_NAME: &str = "Deploy checks";
/// The message that starts the thread, the only one left in the notify
/// channel itself.
const DEPLOY_THREAD_STARTER: &str =
    "Deploy checks: after each release the bots check in the thread below that they can answer.";

/// The thread under the notify channel where the ping goes, so the channel
/// itself does not get two pings per deploy. Reuses `stored` while it is a
/// thread of `notify` that is not locked; otherwise starts a new one from
/// a short starter message. `None` when no thread can be had, and the
/// caller pings in the channel as before.
pub async fn deploy_thread(
    api: &dyn DiscordApi,
    notify: &str,
    stored: Option<&str>,
) -> Option<String> {
    if let Some(id) = stored.filter(|id| !id.is_empty())
        && let Ok(info) = api.channel_info(id).await
        && info.get("parent_id").and_then(Value::as_str) == Some(notify)
        && info
            .pointer("/thread_metadata/locked")
            .and_then(Value::as_bool)
            != Some(true)
    {
        return Some(id.to_owned());
    }
    let starter = api
        .create_message(notify, &json!({ "content": DEPLOY_THREAD_STARTER }))
        .await
        .ok()?;
    let starter_id = starter.get("id").and_then(Value::as_str)?;
    let thread = api
        .start_thread_from_message(notify, starter_id, DEPLOY_THREAD_NAME)
        .await
        .ok()?;
    thread.get("id").and_then(Value::as_str).map(str::to_owned)
}

/// Where the id of the deploy-check thread is kept between deploys.
fn deploy_thread_file(workspace: &std::path::Path) -> PathBuf {
    workspace.join(".agentos").join("smoke-thread")
}

fn client(token: &str) -> Arc<dyn DiscordApi> {
    let api = HttpDiscordApi::new(Some(token.to_owned()));
    Arc::new(match std::env::var("AGENTOS_DISCORD_API_URL") {
        Ok(base_url) => api.with_base_url(base_url),
        Err(_) => api,
    })
}

/// Loads the gateway settings the way `agentos serve --config` does, with
/// the workspace they belong to.
fn load_settings(
    config_flag: Option<PathBuf>,
) -> Result<(PathBuf, Option<DiscordGatewaySettings>)> {
    let resolved = ResolvedConfig::resolve(
        crate::backup_cmd::config_root(config_flag.as_deref())?,
        None,
        None,
        false,
        false,
    )
    .map_err(|error| anyhow::anyhow!(error))?;
    let config = agentos::Config::load(&resolved.workspace).ok();
    let discord = config
        .as_ref()
        .and_then(|config| config.server.as_ref())
        .map(ServerSettings::from_config_section)
        .and_then(|settings| settings.gateway.discord);
    Ok((resolved.workspace, discord))
}

/// Runs the smoke test and returns the process exit code.
pub async fn run(config_flag: Option<PathBuf>, timeout_secs: u64) -> i32 {
    let (workspace, settings) = match load_settings(config_flag) {
        Ok(loaded) => loaded,
        Err(error) => {
            eprintln!("smoke: {error:#}");
            return EXIT_NOT_CONFIGURED;
        }
    };
    let mut plan = match plan(settings.as_ref()) {
        Ok(plan) => plan,
        Err(NotConfigured(why)) => {
            eprintln!("smoke: not configured: {why}");
            return EXIT_NOT_CONFIGURED;
        }
    };
    // The ping goes in the "Deploy checks" thread, not the channel itself.
    if let Plan::Ping { token, channel, .. } = &mut plan {
        let file = deploy_thread_file(&workspace);
        let stored = std::fs::read_to_string(&file).ok();
        match deploy_thread(
            client(token).as_ref(),
            channel,
            stored.as_deref().map(str::trim),
        )
        .await
        {
            Some(thread) => {
                if stored.as_deref().map(str::trim) != Some(thread.as_str())
                    && let Err(error) = std::fs::write(&file, &thread)
                {
                    eprintln!("smoke: could not remember thread {thread}: {error}");
                }
                *channel = thread;
            }
            None => eprintln!(
                "smoke: could not open the deploy-check thread, pinging in the channel itself"
            ),
        }
    }
    let (token, channel) = match &plan {
        Plan::Ping { token, channel, .. } | Plan::SingleBot { token, channel } => (token, channel),
    };
    match &plan {
        Plan::Ping { target, .. } => println!(
            "smoke: the main bot pings bot {target} in channel {channel} and waits up to \
             {timeout_secs}s for its reply"
        ),
        Plan::SingleBot { .. } => println!(
            "smoke: only one bot is configured, so there is no sibling to ping (a bot is not \
             asked to answer itself). Checking that the bot token is accepted and channel \
             {channel} is reachable instead; no model is involved"
        ),
    }
    let outcome = execute(
        client(token),
        &plan,
        // The release CI stamps in, as `agentos --version` shows it.
        agentos_server::VERSION,
        Duration::from_secs(timeout_secs),
        POLL_INTERVAL,
    )
    .await;
    match outcome {
        Ok(Outcome::Replied {
            elapsed,
            length,
            text,
        }) => {
            match text {
                Some(text) => println!(
                    "smoke: ok, a reply arrived after {:.1}s ({length} chars: {text})",
                    elapsed.as_secs_f32()
                ),
                None => println!(
                    "smoke: ok, a reply arrived after {:.1}s ({length} chars)",
                    elapsed.as_secs_f32()
                ),
            }
            0
        }
        Ok(Outcome::Checked) => {
            println!("smoke: ok, token accepted and channel reachable");
            0
        }
        Ok(Outcome::TimedOut { elapsed }) => {
            eprintln!(
                "smoke: FAILED, no reply after {:.1}s. The bot may be down, out of model quota, \
                 or the notify channel may not allow it to read or write there",
                elapsed.as_secs_f32()
            );
            EXIT_FAILED
        }
        Err(error) => {
            eprintln!("smoke: FAILED, {error:#}");
            EXIT_FAILED
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_server::config::ExtraBotSettings;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// Fake Discord REST: records posts and serves scripted messages per
    /// channel (a message appears once `ready_after` has passed).
    #[derive(Default)]
    struct Fake {
        posts: Mutex<Vec<(String, Value, String)>>,
        /// channel id -> (visible after, message)
        scripted: Mutex<HashMap<String, Vec<(Instant, Value)>>>,
        /// Threads started: (channel, starter message id).
        threads: Mutex<Vec<(String, String)>>,
    }

    async fn serve(fake: Arc<Fake>) -> String {
        use axum::extract::{Path, Query, State};
        use axum::http::HeaderMap;
        use axum::routing::{get, post};
        let app = axum::Router::new()
            .route(
                "/channels/{channel}/messages",
                post(
                    async |State(fake): State<Arc<Fake>>,
                           Path(channel): Path<String>,
                           headers: HeaderMap,
                           axum::Json(body): axum::Json<Value>| {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        fake.posts.lock().unwrap().push((channel, body, auth));
                        axum::Json(json!({ "id": "100" }))
                    },
                )
                .get(
                    async |State(fake): State<Arc<Fake>>,
                           Path(channel): Path<String>,
                           Query(query): Query<HashMap<String, String>>| {
                        if channel.starts_with("nothread-") {
                            return (
                                axum::http::StatusCode::NOT_FOUND,
                                axum::Json(json!({ "message": "Unknown Channel" })),
                            );
                        }
                        assert_eq!(query.get("after").map(String::as_str), Some("100"));
                        let now = Instant::now();
                        let visible: Vec<Value> = fake
                            .scripted
                            .lock()
                            .unwrap()
                            .get(&channel)
                            .into_iter()
                            .flatten()
                            .filter(|(at, _)| *at <= now)
                            .map(|(_, message)| message.clone())
                            .collect();
                        (axum::http::StatusCode::OK, axum::Json(json!(visible)))
                    },
                ),
            )
            .route(
                "/channels/{channel}/messages/{message}/threads",
                post(
                    async |State(fake): State<Arc<Fake>>,
                           Path((channel, message)): Path<(String, String)>| {
                        if channel == "nothreads" {
                            return (
                                axum::http::StatusCode::FORBIDDEN,
                                axum::Json(json!({ "message": "Missing Permissions" })),
                            );
                        }
                        fake.threads.lock().unwrap().push((channel, message));
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({ "id": "thread-new" })),
                        )
                    },
                ),
            )
            .route(
                "/users/@me",
                get(async || axum::Json(json!({ "id": "main" }))),
            )
            .route(
                "/channels/{channel}",
                get(async |Path(channel): Path<String>| {
                    if channel == "gone" {
                        (
                            axum::http::StatusCode::NOT_FOUND,
                            axum::Json(json!({ "message": "Unknown Channel" })),
                        )
                    } else if let Some(state) = channel.strip_prefix("thread-") {
                        // `thread-open`, `thread-locked`: threads of `notify`.
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({
                                "id": channel,
                                "parent_id": "notify",
                                "thread_metadata": { "locked": state == "locked" },
                            })),
                        )
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(json!({ "id": channel })),
                        )
                    }
                }),
            )
            .with_state(fake);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    fn api(base: &str) -> Arc<dyn DiscordApi> {
        Arc::new(HttpDiscordApi::new(Some("main-token".into())).with_base_url(base))
    }

    fn script(fake: &Fake, channel: &str, after: Duration, author: &str, content: &str) {
        fake.scripted
            .lock()
            .unwrap()
            .entry(channel.to_owned())
            .or_default()
            .push((
                Instant::now() + after,
                json!({ "id": "101", "author": { "id": author, "bot": true }, "content": content }),
            ));
    }

    fn ping_plan(channel: &str) -> Plan {
        Plan::Ping {
            token: "main-token".into(),
            channel: channel.into(),
            target: "extra".into(),
        }
    }

    const FAST: Duration = Duration::from_millis(40);

    #[tokio::test]
    async fn a_reply_in_the_channel_passes_and_the_ping_names_the_extra_bot() {
        let fake = Arc::new(Fake::default());
        let base = serve(fake.clone()).await;
        script(&fake, "notify", Duration::from_millis(150), "extra", "ok");
        let outcome = execute(
            api(&base),
            &ping_plan("notify"),
            "0.1.2",
            Duration::from_secs(5),
            FAST,
        )
        .await
        .unwrap();
        let Outcome::Replied { length, text, .. } = outcome else {
            panic!("expected a reply, got {outcome:?}");
        };
        assert_eq!((length, text.as_deref()), (2, Some("ok")));
        let posts = fake.posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].0, "notify");
        assert_eq!(
            posts[0].1["content"],
            "<@extra> deploy smoke test v0.1.2: reply with the word ok"
        );
        assert_eq!(posts[0].2, "Bot main-token");
    }

    #[tokio::test]
    async fn a_reply_in_the_thread_opened_from_the_ping_passes_and_a_long_one_is_not_printed() {
        let fake = Arc::new(Fake::default());
        let base = serve(fake.clone()).await;
        // The thread's id is the ping's id ("100").
        script(&fake, "100", Duration::ZERO, "extra", &"o".repeat(300));
        let outcome = execute(
            api(&base),
            &ping_plan("notify"),
            "0.1.2",
            Duration::from_secs(5),
            FAST,
        )
        .await
        .unwrap();
        let Outcome::Replied { length, text, .. } = outcome else {
            panic!("expected a reply, got {outcome:?}");
        };
        assert_eq!((length, text), (300, None));
    }

    #[tokio::test]
    async fn no_reply_times_out() {
        let fake = Arc::new(Fake::default());
        let base = serve(fake).await;
        let started = Instant::now();
        let outcome = execute(
            api(&base),
            &ping_plan("nothread-notify"),
            "0.1.2",
            Duration::from_millis(300),
            FAST,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, Outcome::TimedOut { .. }), "{outcome:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn the_status_message_of_a_turn_is_not_its_answer() {
        let status = "\u{23f3} Thinking… (1s elapsed)";
        let fake = Arc::new(Fake::default());
        let base = serve(fake.clone()).await;
        script(&fake, "notify", Duration::ZERO, "extra", status);
        script(&fake, "100", Duration::from_millis(150), "extra", "ok");
        let outcome = execute(
            api(&base),
            &ping_plan("notify"),
            "0.1.2",
            Duration::from_secs(5),
            FAST,
        )
        .await
        .unwrap();
        let Outcome::Replied { text, .. } = outcome else {
            panic!("expected a reply, got {outcome:?}");
        };
        assert_eq!(text.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn a_reply_from_another_bot_does_not_count() {
        let fake = Arc::new(Fake::default());
        let base = serve(fake.clone()).await;
        script(&fake, "notify", Duration::ZERO, "someone-else", "ok");
        script(&fake, "100", Duration::ZERO, "main", "ok");
        let outcome = execute(
            api(&base),
            &ping_plan("notify"),
            "0.1.2",
            Duration::from_millis(300),
            FAST,
        )
        .await
        .unwrap();
        assert!(matches!(outcome, Outcome::TimedOut { .. }), "{outcome:?}");
    }

    #[tokio::test]
    async fn one_bot_only_checks_the_token_and_the_channel() {
        let fake = Arc::new(Fake::default());
        let base = serve(fake.clone()).await;
        let single = |channel: &str| Plan::SingleBot {
            token: "main-token".into(),
            channel: channel.into(),
        };
        let ok = execute(
            api(&base),
            &single("notify"),
            "0.1.2",
            Duration::from_secs(1),
            FAST,
        )
        .await
        .unwrap();
        assert!(matches!(ok, Outcome::Checked));
        assert!(fake.posts.lock().unwrap().is_empty(), "nothing is posted");
        let error = execute(
            api(&base),
            &single("gone"),
            "0.1.2",
            Duration::from_secs(1),
            FAST,
        )
        .await
        .unwrap_err();
        assert!(format!("{error}").contains("not reachable"), "{error}");
    }

    #[tokio::test]
    async fn the_deploy_thread_is_reused_while_it_lives_and_started_once_otherwise() {
        let fake = Arc::new(Fake::default());
        let base = serve(fake.clone()).await;
        let api = api(&base);
        // A live thread of the notify channel is reused: nothing is posted.
        assert_eq!(
            deploy_thread(api.as_ref(), "notify", Some("thread-open")).await,
            Some("thread-open".into())
        );
        assert!(fake.posts.lock().unwrap().is_empty());
        // None stored, gone, locked or under another channel: a new one,
        // started from one short message in the channel.
        for stored in [None, Some("gone"), Some("thread-locked")] {
            assert_eq!(
                deploy_thread(api.as_ref(), "notify", stored).await,
                Some("thread-new".into()),
                "{stored:?}"
            );
        }
        assert_eq!(
            deploy_thread(api.as_ref(), "other", Some("thread-open")).await,
            Some("thread-new".into())
        );
        let posts = fake.posts.lock().unwrap();
        assert_eq!(posts.len(), 4);
        assert_eq!(posts[0].1["content"], DEPLOY_THREAD_STARTER);
        assert_eq!(
            fake.threads.lock().unwrap()[0],
            ("notify".into(), "100".into())
        );
    }

    #[tokio::test]
    async fn without_thread_rights_the_ping_stays_in_the_channel() {
        let fake = Arc::new(Fake::default());
        let base = serve(fake).await;
        assert_eq!(
            deploy_thread(api(&base).as_ref(), "nothreads", None).await,
            None
        );
    }

    fn discord(channel: Option<&str>, extras: Vec<ExtraBotSettings>) -> DiscordGatewaySettings {
        DiscordGatewaySettings {
            application_id: Some("main".into()),
            bot_token: Some("main-token".into()),
            notify_channel: channel.map(str::to_owned),
            extra_bots: extras,
            ..Default::default()
        }
    }

    fn extra(id: &str, token: Option<&str>) -> ExtraBotSettings {
        ExtraBotSettings {
            application_id: id.into(),
            bot_token: token.map(str::to_owned),
            identity_package: None,
        }
    }

    #[test]
    fn the_plan_follows_the_configuration() {
        assert!(matches!(plan(None), Err(NotConfigured(_))));
        let Err(NotConfigured(why)) = plan(Some(&discord(None, vec![extra("e", Some("t"))])))
        else {
            panic!("a missing notify channel is not configured");
        };
        assert!(why.contains("notify_channel"), "{why}");
        assert_eq!(
            plan(Some(&discord(
                Some("c"),
                vec![
                    extra("skipped", None),
                    extra("e1", Some("t")),
                    extra("e2", Some("t"))
                ]
            ))),
            Ok(Plan::Ping {
                token: "main-token".into(),
                channel: "c".into(),
                target: "e1".into()
            })
        );
        assert_eq!(
            plan(Some(&discord(Some("c"), Vec::new()))),
            Ok(Plan::SingleBot {
                token: "main-token".into(),
                channel: "c".into()
            })
        );
        let mut no_token = discord(Some("c"), Vec::new());
        no_token.bot_token = None;
        assert!(matches!(plan(Some(&no_token)), Err(NotConfigured(_))));
    }

    #[tokio::test]
    async fn without_a_notify_channel_the_command_exits_2() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("agentos.jsonc");
        std::fs::write(
            &config,
            r#"{ "server": { "gateway": { "discord": { "bot_token": "t", "application_id": "1" } } } }"#,
        )
        .unwrap();
        assert_eq!(run(Some(config), 1).await, EXIT_NOT_CONFIGURED);
    }
}
