//! Deterministic test double speaking the MCP stdio protocol.
//!
//! Implements: `initialize`, `notifications/initialized`, `tools/list`
//! (one `echo` tool), `tools/call` (echoes the text argument). Builds as a
//! binary so tests can spawn it via `CARGO_BIN_EXE_fake-mcp-server`.

use std::io::{BufRead, Write};
use std::process::exit;

use serde_json::{Value, json};

fn main() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();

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

        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "0.1.0"},
            }),
            "tools/list" => json!({
                "tools": [{
                    "name": "echo",
                    "description": "Echoes its text argument.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"],
                    },
                }],
            }),
            "tools/call" => {
                let name = value
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if name != "echo" {
                    if let Some(id) = id {
                        let _ = writeln!(
                            out,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": -32602, "message": "unknown tool"},
                            })
                        );
                        let _ = out.flush();
                    }
                    continue;
                }
                let text = value
                    .pointer("/params/arguments/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let is_error = !text.is_empty() && text == "boom";
                json!({
                    "content": [{"type": "text", "text": format!("echo: {text}")}],
                    "isError": is_error,
                })
            }
            _ => {
                if method.starts_with("notifications/") {
                    continue;
                }
                // Unknown method -> protocol error only if it expected a reply.
                if let Some(id) = id {
                    let _ = writeln!(
                        out,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": -32601, "message": "method not found"},
                        })
                    );
                    let _ = out.flush();
                }
                continue;
            }
        };

        if let Some(id) = id {
            let _ = writeln!(
                out,
                "{}",
                json!({"jsonrpc": "2.0", "id": id, "result": result})
            );
            let _ = out.flush();
        }
    }
}
