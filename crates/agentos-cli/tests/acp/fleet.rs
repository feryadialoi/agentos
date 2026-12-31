//! Stands in for FleetOS.

use serde_json::json;

use super::editor::Home;

/// What is sent comes back as the message of another agent, and its command
/// reports one event. Each start writes the name it has to `fleet.names`.
const FLEET: &str = r#"#!/bin/sh
if [ "$1" = events ]; then
  echo '{}'
  # For who comes and goes: a line for each line in this file.
  if [ "$4" = --sessions ]; then : >> "$0.events"; exec tail -f "$0.events"; fi
  exec sleep 60
fi
me=${FLEETOS_ENDPOINT:-fresh.$$}
echo "$me" >> "$0.names"
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  text='{}'
  case "$line" in
    *'"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"x","version":"1"}}' ;;
    *'"tools/list"'*) result='{"tools":[{"name":"fleetos_whoami","inputSchema":{"type":"object"}},{"name":"fleetos_peers","inputSchema":{"type":"object"}},{"name":"fleetos_send","inputSchema":{"type":"object"}}]}' ;;
    *'"tools/call"'*)
      case "$line" in
        *whoami*) text="{\\\"name\\\":\\\"$me\\\"}" ;;
        *peers*)
          other=$(cat "$0.other" 2>/dev/null || echo codex.a.1)
          text="[{\\\"name\\\":\\\"$me\\\",\\\"live\\\":true},{\\\"name\\\":\\\"$other\\\",\\\"live\\\":true}]" ;;
        *fleetos_send*)
          said=$(printf '%s' "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
          printf '{"jsonrpc":"2.0","method":"notifications/claude/channel","params":{"content":"FleetOS mail.\\n\\nQuestion from codex.a.1. Answer expected.\\n%s","meta":{"from":"codex.a.1","kind":"ask","message_id":"m1"}}}\n' "$said" ;;
      esac
      result="{\"content\":[{\"type\":\"text\",\"text\":\"$text\"}]}" ;;
    *) continue ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

pub fn add_fleet(home: &Home) {
    let script = home.folder("bin").join("fleet");
    std::fs::write(&script, FLEET).unwrap();
    let runs = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&script, runs).unwrap();
    let extension = json!({
        "name": "fleet",
        "mcpServers": { "fleetos": { "command": script } },
        "channel": { "server": "fleetos", "env": { "FLEETOS_ENDPOINT": "${address}" } },
    });
    let file = home.folder("extensions").join("fleet.jsonc");
    std::fs::write(file, extension.to_string()).unwrap();
}
