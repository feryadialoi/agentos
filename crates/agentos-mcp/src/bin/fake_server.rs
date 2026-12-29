//! Deterministic test double speaking the MCP stdio protocol.
//!
//! Implements: `initialize`, `notifications/initialized`, `tools/list`
//! (one `echo` tool), `tools/call`. Echo requests carry an optional
//! `delay_ms` argument and are answered from their own thread, so responses
//! may legitimately go out of order — this exercises the client's
//! id-multiplexed reader, which must route by id rather than arrival order.
//! Extra unregistered-but-callable tools aid hardening tests:
//! - `hang`: never responds (for RPC timeout / child-kill tests).
//! - `huge`: returns a 512 KiB text block (for tool-output cap tests).
//! - `flood`: emits a single stdout line larger than the client's 4 MiB
//!   line cap (for bounded-read tests).
//!
//! - `die`: the process exits without answering (connection-drop tests).
//! - `rich`: returns image, audio, resource and link blocks beside text.
//!
//! Environment switches:
//! - `FAKE_MCP_LIST_ALL=1`: `tools/list` also announces `die`, `rich`.
//! - `FAKE_MCP_READ_ONLY=1`: marks `echo` as read-only.
//! - `FAKE_MCP_INSTRUCTIONS=<text>`: the server's instructions.
//! - `FAKE_MCP_CANCEL_LOG=<path>`: appends the params of every
//!   `notifications/cancelled` it receives to the file, one JSON line each.
//! - `FAKE_MCP_REQUIRE_FILE=<path>`: exits at startup unless the file
//!   exists, standing in for a server that is down until an operator fixes
//!   something.
//!
//! Builds as a binary so tests can spawn it via `CARGO_BIN_EXE_fake-mcp-server`.

use std::io::{BufRead, Write};
use std::process::exit;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

fn main() {
    if let Ok(required) = std::env::var("FAKE_MCP_REQUIRE_FILE") {
        if !std::path::Path::new(&required).exists() {
            exit(3);
        }
    }
    let stdin = std::io::stdin();
    let out: Arc<Mutex<std::io::Stdout>> = Arc::new(Mutex::new(std::io::stdout()));

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => exit(1),
        };
        let value: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let id = value.get("id").cloned();
        let method = value.get("method").and_then(Value::as_str).unwrap_or("");

        if method == "tools/call" {
            // Answering from a thread lets one slow request delay its reply
            // without blocking later requests, producing out-of-order
            // responses against the client's multiplexer.
            let out = out.clone();
            std::thread::spawn(move || handle_tool_call(value, id, out));
            continue;
        }

        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "0.1.0"},
                "instructions": std::env::var("FAKE_MCP_INSTRUCTIONS").unwrap_or_default(),
            }),
            "tools/list" => {
                let mut tools = vec![json!({
                    "name": "echo",
                    "description": "Echoes its text argument.",
                    "annotations": {
                        "readOnlyHint": std::env::var_os("FAKE_MCP_READ_ONLY").is_some(),
                    },
                    "inputSchema": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"],
                    },
                })];
                if std::env::var_os("FAKE_MCP_LIST_ALL").is_some() {
                    for (name, description) in [
                        ("die", "Exits the server without answering."),
                        ("rich", "Returns non-text content blocks."),
                    ] {
                        tools.push(json!({
                            "name": name,
                            "description": description,
                            "inputSchema": {"type": "object"},
                        }));
                    }
                }
                json!({ "tools": tools })
            }
            _ => {
                if method == "notifications/cancelled" {
                    record_cancellation(&value);
                }
                if method.starts_with("notifications/") {
                    continue;
                }
                // Unknown method -> protocol error only if it expected a reply.
                if let Some(id) = id {
                    say(
                        &out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "method not found"},
                        }),
                    );
                }
                continue;
            }
        };

        if let Some(id) = id {
            say(&out, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
        }
    }
}

/// Appends the params of a received `notifications/cancelled` as one JSON
/// line to `FAKE_MCP_CANCEL_LOG`, when that variable is set.
fn record_cancellation(value: &Value) {
    let Ok(path) = std::env::var("FAKE_MCP_CANCEL_LOG") else {
        return;
    };
    let params = value.get("params").cloned().unwrap_or(Value::Null);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{params}");
    }
}

fn handle_tool_call(value: Value, id: Option<Value>, out: Arc<Mutex<std::io::Stdout>>) {
    let name = value
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or("");
    match name {
        "die" => exit(9),
        "rich" => {
            if let Some(id) = id {
                say(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [
                                {"type": "text", "text": "caption"},
                                {"type": "image", "mimeType": "image/png", "data": "QUJDRA=="},
                                {"type": "audio", "mimeType": "audio/wav", "data": "QUJDRA=="},
                                {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "inline body"}},
                                {"type": "resource", "resource": {"uri": "file:///b.bin", "mimeType": "application/zip", "blob": "QUJDRA=="}},
                                {"type": "resource_link", "uri": "file:///c.txt", "name": "c"},
                                {"type": "mystery"},
                            ],
                        },
                    }),
                );
            }
        }
        "hang" => {
            // Never responds: callers must time out and kill the child.
            loop {
                std::thread::park();
            }
        }
        "flood" => {
            if let Some(id) = id {
                say(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "x".repeat(8 * 1024 * 1024)}],
                        },
                    }),
                );
            }
        }
        "huge" => {
            if let Some(id) = id {
                say(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "x".repeat(512 * 1024)}],
                            "isError": false,
                        },
                    }),
                );
            }
        }
        "echo" => {
            let delay_ms = value
                .pointer("/params/arguments/delay_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            let text = value
                .pointer("/params/arguments/text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let is_error = !text.is_empty() && text == "boom";
            if let Some(id) = id {
                say(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": format!("echo: {text}")}],
                            "isError": is_error,
                        },
                    }),
                );
            }
        }
        _ => {
            if let Some(id) = id {
                say(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32602, "message": "unknown tool"},
                    }),
                );
            }
        }
    }
}

fn say(out: &Arc<Mutex<std::io::Stdout>>, value: &Value) {
    let mut out = out.lock().expect("stdout lock poisoned");
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}
