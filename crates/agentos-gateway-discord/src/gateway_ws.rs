//! Discord **gateway WebSocket** transport (v0.13): the bot connects
//! *outbound* to Discord's gateway socket, so no public endpoint URL
//! and no tunnel are needed. This is the transport shared with
//! mainstream Discord bot clients.
//!
//! Scope: handshake (HELLO → IDENTIFY or RESUME), heartbeats with the
//! last sequence number, reconnect after failure with resume state,
//! invalid-session recovery, and event dispatch — only `MESSAGE_CREATE`
//! and `INTERACTION_CREATE` leave this module; anything else is
//! ignored. Command parsing, authorization and delivery stay in the
//! gateway core (unchanged for either transport).
//!
//! `gateway_url` exists for tests (a local `ws://` server standing in
//! for Discord); production uses the constant.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures_util::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::Message;

use agentos_gateway::error::GatewayError;

const DEFAULT_GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";

/// Socket settings. `gateway_url` overrides the default (tests only).
#[derive(Debug, Clone)]
pub struct GatewaySocketConfig {
    pub bot_token: String,
    pub gateway_url: Option<String>,
    /// Live socket state for the health endpoint; written by the loop,
    /// read by anyone holding the `Arc`.
    pub health: Arc<SocketHealth>,
}

/// Observed socket state. Written only by [`run`]; reading it never
/// changes socket behaviour. Timestamps are Unix milliseconds, 0 = never.
#[derive(Debug, Default)]
pub struct SocketHealth {
    connected: AtomicBool,
    last_heartbeat_ack_ms: AtomicU64,
    last_ready_ms: AtomicU64,
    last_resumed_ms: AtomicU64,
    reconnects: AtomicU64,
}

/// A point-in-time copy of [`SocketHealth`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketHealthSnapshot {
    /// The handshake completed and the connection has not died since.
    pub connected: bool,
    pub last_heartbeat_ack_ms: Option<u64>,
    pub last_ready_ms: Option<u64>,
    pub last_resumed_ms: Option<u64>,
    /// Connections lost (or never made) after the first attempt.
    pub reconnects: u64,
}

impl SocketHealth {
    pub fn snapshot(&self) -> SocketHealthSnapshot {
        let stamp = |value: &AtomicU64| Some(value.load(Ordering::Relaxed)).filter(|ms| *ms > 0);
        SocketHealthSnapshot {
            connected: self.connected.load(Ordering::Relaxed),
            last_heartbeat_ack_ms: stamp(&self.last_heartbeat_ack_ms),
            last_ready_ms: stamp(&self.last_ready_ms),
            last_resumed_ms: stamp(&self.last_resumed_ms),
            reconnects: self.reconnects.load(Ordering::Relaxed),
        }
    }

    fn stamp(value: &AtomicU64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        value.store(now, Ordering::Relaxed);
    }
}

/// A dispatched event: the opcode-0 `t` and `d`, plus the sequence `s`.
#[derive(Debug, Clone)]
pub struct GatewayEvent {
    pub kind: String,
    pub sequence: Option<i64>,
    pub payload: serde_json::Value,
}

/// Inbound event consumer; a handler failure must never kill the
/// socket, so the contract is synchronous and infallible.
pub type EventHandler = Arc<dyn Fn(GatewayEvent) + Send + Sync>;

/// Frame opcodes used by this client.
const OPCODE_DISPATCH: u8 = 0;
const OPCODE_HEARTBEAT: u8 = 1;
const OPCODE_IDENTIFY: u8 = 2;
const OPCODE_RESUME: u8 = 6;
const OPCODE_RECONNECT: u8 = 7;
const OPCODE_INVALID_SESSION: u8 = 9;
const OPCODE_HELLO: u8 = 10;
const OPCODE_HEARTBEAT_ACK: u8 = 11;

const INTENTS_GUILDS: i64 = 1 << 9;
const INTENTS_GUILD_MESSAGES: i64 = 1 << 10;
const INTENTS_MESSAGE_CONTENT: i64 = 1 << 15;
pub const REQUIRED_INTENTS: i64 = INTENTS_GUILDS | INTENTS_GUILD_MESSAGES | INTENTS_MESSAGE_CONTENT;

/// Runs the gateway socket loop until `shutdown` fires. Reconnects
/// with resume state on any transport death; only a shutdown returns
/// `Ok`.
pub async fn run(
    config: GatewaySocketConfig,
    handler: EventHandler,
    shutdown: tokio_util::sync::CancellationToken,
) -> Result<(), GatewayError> {
    let identify_url = config
        .gateway_url
        .clone()
        .unwrap_or_else(|| DEFAULT_GATEWAY_URL.to_owned());
    let mut url = identify_url.clone();
    let mut session: Option<(String /* resume url */, String /* session id */)> = None;
    let mut _last_sequence: Option<i64> = None;

    loop {
        if shutdown.is_cancelled() {
            tracing::info!("discord gateway socket shutting down");
            return Ok(());
        }
        let connection = match tokio_tungstenite::connect_async(&url).await {
            Ok((socket, _)) => socket,
            Err(error) => {
                // Transient connect failures (Discord restarts, local
                // dev races) reconnect with the same backoff path.
                tracing::warn!(%error, "discord gateway connect failed; retrying");
                config.health.reconnects.fetch_add(1, Ordering::Relaxed);
                sleep_before_reconnect().await;
                continue;
            }
        };

        let (split_sink, split_stream) = connection.split();
        let mut sink: DynSink = Box::new(split_sink);
        let mut stream: DynStream = Box::new(split_stream);
        match socket_loop(
            &mut sink,
            &mut stream,
            &config,
            &mut session,
            &mut _last_sequence,
            &handler,
            &shutdown,
        )
        .await
        {
            Ok(()) => {
                config.health.connected.store(false, Ordering::Relaxed);
                return Ok(()); // shutdown taken inside
            }
            Err(error) => {
                config.health.connected.store(false, Ordering::Relaxed);
                config.health.reconnects.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(%error, "discord gateway socket dying; reconnecting")
            }
        }
        url = reconnect_url(&identify_url, &session);
        sleep_before_reconnect().await;
    }
}

/// Where the next connection goes. A live session resumes on Discord's
/// `resume_gateway_url`, which arrives without the version and encoding
/// query, so it is added here. Without it, Discord accepted the connection
/// but sent no MESSAGE_CREATE. With no session left (a non-resumable
/// invalid session), the new IDENTIFY goes back to the normal gateway URL.
fn reconnect_url(identify_url: &str, session: &Option<(String, String)>) -> String {
    match session {
        Some((resume, id)) if !resume.is_empty() && !id.is_empty() => {
            if resume.contains('?') {
                resume.clone()
            } else {
                format!("{}/?v=10&encoding=json", resume.trim_end_matches('/'))
            }
        }
        _ => identify_url.to_owned(),
    }
}

/// Bounded random backoff without pulling a rng crate: sub-second jitter.
async fn sleep_before_reconnect() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    tokio::time::sleep(std::time::Duration::from_millis(500 + nanos % 1500)).await;
}

type DynSink = Box<
    dyn futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Send + Unpin,
>;
type DynStream = Box<
    dyn futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Send
        + Unpin,
>;

/// One live connection: control frames, heartbeats, and dispatch.
/// `Ok(())` when shutdown was honored; `Err` on transport death.
#[allow(clippy::too_many_arguments)]
async fn socket_loop(
    sink: &mut DynSink,
    stream: &mut DynStream,
    config: &GatewaySocketConfig,
    session: &mut Option<(String, String)>,
    last_sequence: &mut Option<i64>,
    handler: &EventHandler,
    shutdown: &tokio_util::sync::CancellationToken,
) -> Result<(), GatewayError> {
    let heartbeat_interval =
        handshake(&config.bot_token, sink, stream, session, last_sequence).await?;
    config.health.connected.store(true, Ordering::Relaxed);

    let mut heartbeat = tokio::time::interval(std::cmp::max(
        heartbeat_interval,
        std::time::Duration::from_secs(3),
    ));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                tracing::info!("discord gateway socket shutting down");
                return Ok(());
            }
            _ = heartbeat.tick() => {
                send(sink, &serde_json::json!({
                    "op": OPCODE_HEARTBEAT,
                    "d": last_sequence,
                })).await?;
            }
            message = stream.next() => {
                let Some(Ok(message)) = message else {
                    return Err(GatewayError::Delivery("discord gateway stream ended".into()));
                };
                if let Message::Close(frame) = &message {
                    let reason = frame
                        .as_ref()
                        .map(|close| format!("code={} reason={:?}", close.code, close.reason))
                        .unwrap_or_else(|| "no close frame".into());
                    return Err(GatewayError::Delivery(format!("discord gateway closed: {reason}")));
                }
                let Some(frame) = decode(&message)? else { continue };
                match frame {
                    DecodedFrame::Dispatch { kind, sequence, payload } => {
                        if let Some(sequence) = sequence {
                            *last_sequence = Some(sequence);
                        }
                        match kind.as_str() {
                            "READY" => {
                                SocketHealth::stamp(&config.health.last_ready_ms);
                                *session = Some((
                                    payload
                                        .get("resume_gateway_url")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_owned(),
                                    payload
                                        .get("session_id")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or_default()
                                        .to_owned(),
                                ));
                            }
                            "RESUMED" => {
                                SocketHealth::stamp(&config.health.last_resumed_ms);
                                tracing::info!("discord gateway session resumed");
                            }
                            "MESSAGE_CREATE" | "INTERACTION_CREATE" => {
                                tracing::info!(kind = %kind, "discord gateway event -> pipeline");
                                handler(GatewayEvent { kind, sequence, payload });
                            }
                            _ => {} // presence/typing/guild lifecycle: ignored
                        }
                    }
                    DecodedFrame::Control { opcode, payload } => match opcode {
                        OPCODE_HELLO => {} // already negotiated
                        OPCODE_HEARTBEAT_ACK => {
                            SocketHealth::stamp(&config.health.last_heartbeat_ack_ms);
                        }
                        OPCODE_RECONNECT => {
                            return Err(GatewayError::Delivery(
                                "discord gateway requested reconnect".into(),
                            ));
                        }
                        OPCODE_INVALID_SESSION => {
                            let resumable =
                                payload.get("d").and_then(serde_json::Value::as_bool).unwrap_or(false);
                            if !resumable {
                                *session = None;
                            }
                            return Err(GatewayError::Delivery(
                                "discord gateway invalid session; reconnecting".into(),
                            ));
                        }
                        other => tracing::trace!(opcode = other, "discord gateway control frame"),
                    },
                }
            }
        }
    }
}

/// HELLO (mandatory first frame) → IDENTIFY on a fresh run or RESUME
/// when a session survives; returns the negotiated heartbeat interval.
async fn handshake(
    bot_token: &str,
    sink: &mut DynSink,
    stream: &mut DynStream,
    session: &Option<(String, String)>,
    last_sequence: &Option<i64>,
) -> Result<std::time::Duration, GatewayError> {
    let hello = loop {
        match stream.next().await {
            Some(Ok(message)) => match decode(&message)? {
                Some(DecodedFrame::Control {
                    opcode: OPCODE_HELLO,
                    payload,
                }) => break payload,
                Some(DecodedFrame::Control { .. }) => {} // HEARTBEAT_ACK before hello: harmless
                Some(DecodedFrame::Dispatch { .. }) => {
                    tracing::debug!("discord gateway dispatch before HELLO ignored");
                }
                None => {} // non-text frame
            },
            None => {
                return Err(GatewayError::Delivery(
                    "discord gateway closed before HELLO".into(),
                ));
            }
            Some(Err(error)) => {
                return Err(GatewayError::Delivery(format!(
                    "discord gateway frame: {error}"
                )));
            }
        }
    };
    let interval_ms = hello
        .get("heartbeat_interval")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(45_000)
        .clamp(1_000, 300_000);

    if let Some((_, session_id)) = session.as_ref().filter(|(_, id)| !id.is_empty()) {
        send(
            sink,
            &serde_json::json!({
                "op": OPCODE_RESUME,
                "d": {
                    "token": bot_token,
                    "session_id": session_id,
                    "seq": *last_sequence,
                },
            }),
        )
        .await?;
        return Ok(std::time::Duration::from_millis(interval_ms));
    }

    send(
        sink,
        &serde_json::json!({
            "op": OPCODE_IDENTIFY,
            "d": {
                "token": bot_token,
                "intents": REQUIRED_INTENTS,
                "properties": {
                    "os": "linux",
                    "browser": "agentos-gateway",
                    "device": "agentos-gateway",
                },
            },
        }),
    )
    .await?;
    Ok(std::time::Duration::from_millis(interval_ms))
}

enum DecodedFrame {
    Dispatch {
        kind: String,
        sequence: Option<i64>,
        payload: serde_json::Value,
    },
    Control {
        opcode: u8,
        payload: serde_json::Value,
    },
}

/// Decodes one socket frame; `None` for anything non-JSON (pings).
fn decode(message: &Message) -> Result<Option<DecodedFrame>, GatewayError> {
    let text = match message {
        Message::Text(text) => text.to_string(),
        _ => return Ok(None),
    };
    let parsed: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| GatewayError::Delivery(format!("discord gateway frame: {error}")))?;
    let opcode = parsed
        .get("op")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as u8;
    let body = parsed.get("d").cloned().unwrap_or_default();
    if opcode == OPCODE_DISPATCH {
        return Ok(Some(DecodedFrame::Dispatch {
            kind: parsed
                .get("t")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            sequence: parsed.get("s").and_then(serde_json::Value::as_i64),
            payload: body,
        }));
    }
    Ok(Some(DecodedFrame::Control {
        opcode,
        payload: body,
    }))
}

async fn send(sink: &mut DynSink, payload: &serde_json::Value) -> Result<(), GatewayError> {
    let text = serde_json::to_string(payload)
        .map_err(|error| GatewayError::Delivery(format!("discord gateway encode: {error}")))?;
    sink.send(Message::from(text))
        .await
        .map_err(|error| GatewayError::Delivery(format!("discord gateway send: {error}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// Stand-in Discord gateway: HELLO with a short heartbeat interval
    /// + heartbeat ack, then a READY followed by one MESSAGE_CREATE.
    async fn fake_gateway(port: u16, dispatched: serde_json::Value) {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(stream).await.expect("ws");

        ws.send(Message::from(
            serde_json::json!({ "op": 10, "d": { "heartbeat_interval": 1000 } }).to_string(),
        ))
        .await
        .expect("hello");

        // Consume IDENTIFY (or RESUME) then ack heartbeats.
        if let Some(Ok(Message::Text(text))) = ws.next().await {
            let frame: serde_json::Value = serde_json::from_str(&text).expect("identify frame");
            assert!(
                frame["op"] == 2 || frame["op"] == 6,
                "first client frame must be identify or resume, got {frame}"
            );
            if frame["op"] == 2 {
                assert_eq!(frame["d"]["token"].as_str(), Some("test-token"));
                assert_eq!(frame["d"]["intents"].as_i64(), Some(REQUIRED_INTENTS));
            }
        } else {
            panic!("expected first client frame");
        }
        // READY then the dispatch payload (marked as sequence 2).
        ws.send(Message::from(
            serde_json::json!({
                "op": 0, "t": "READY", "s": 1,
                "d": { "session_id": "sess-7", "resume_gateway_url": "" },
            })
            .to_string(),
        ))
        .await
        .expect("ready");
        ws.send(Message::from(
            serde_json::json!({ "op": 0, "t": "MESSAGE_CREATE", "s": 2, "d": dispatched })
                .to_string(),
        ))
        .await
        .expect("dispatch");
        // Keep the socket open briefly so the client observes both.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }

    #[test]
    fn a_resume_keeps_the_gateway_version_and_a_new_identify_uses_the_normal_url() {
        let session = |url: &str| Some((url.to_owned(), "sess-7".to_owned()));
        assert_eq!(
            reconnect_url(
                DEFAULT_GATEWAY_URL,
                &session("wss://gateway-us-east1-b.discord.gg")
            ),
            "wss://gateway-us-east1-b.discord.gg/?v=10&encoding=json"
        );
        assert_eq!(
            reconnect_url(
                DEFAULT_GATEWAY_URL,
                &session("wss://gateway-us-east1-b.discord.gg/")
            ),
            "wss://gateway-us-east1-b.discord.gg/?v=10&encoding=json"
        );
        assert_eq!(
            reconnect_url(
                DEFAULT_GATEWAY_URL,
                &session("wss://resume.example/?v=10&encoding=json")
            ),
            "wss://resume.example/?v=10&encoding=json"
        );
        // Discord dropped the session: identify again where the first connection went.
        assert_eq!(
            reconnect_url(DEFAULT_GATEWAY_URL, &None),
            DEFAULT_GATEWAY_URL
        );
        assert_eq!(
            reconnect_url(DEFAULT_GATEWAY_URL, &session("")),
            DEFAULT_GATEWAY_URL
        );
    }

    #[tokio::test]
    async fn identify_then_dispatch_reaches_handler() {
        let port = {
            let probe = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
            probe.local_addr().expect("addr").port()
        };
        let dispatched = serde_json::json!({
            "id": "m-1", "channel_id": "chan-1", "guild_id": "gu-1",
            "author": { "id": "4242", "username": "opus" },
            "content": "/status",
        });

        let (sent_tx, mut sent_rx) = tokio::sync::mpsc::unbounded_channel::<GatewayEvent>();
        let sender = sent_tx.clone();
        drop(sent_tx);
        let handler: EventHandler = Arc::new(move |event| {
            let _ = sender.send(event);
        });

        // Spawn the fake Discord gateway server for this port.
        tokio::spawn(async move {
            fake_gateway(port, dispatched).await;
        });

        let shutdown = tokio_util::sync::CancellationToken::new();
        let config = GatewaySocketConfig {
            bot_token: "test-token".into(),
            gateway_url: Some(format!("ws://127.0.0.1:{port}")),
            health: Arc::default(),
        };
        let health = config.health.clone();
        assert_eq!(health.snapshot().last_ready_ms, None);
        let run_handle = tokio::spawn(run(config, handler, shutdown.clone()));

        // The dispatcher must observe READY and MESSAGE_CREATE.
        let mut saw_message = false;
        for _ in 0..3 {
            match tokio::time::timeout(std::time::Duration::from_secs(2), sent_rx.recv()).await {
                Ok(Some(event)) => match event.kind.as_str() {
                    "READY" | "MESSAGE_CREATE" if event.kind == "MESSAGE_CREATE" => {
                        saw_message = true
                    }
                    _ => {}
                },
                _ => break,
            }
        }
        assert!(saw_message, "MESSAGE_CREATE dispatch not observed");
        // READY was processed before the dispatch that followed it.
        // (`connected` is not asserted: the stand-in closes after 300 ms.)
        let observed = health.snapshot();
        assert!(observed.last_ready_ms.is_some(), "{observed:?}");
        shutdown.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run_handle).await;
    }
}
