#!/usr/bin/env bash
# Tests the config and env conversion in deploy/native/install.sh, the part of the Docker
# migration that can run without root or a server. Run from anywhere:
#   bash deploy/tests/install.test.sh

set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# shellcheck source=deploy/native/install.sh
. "$root/deploy/native/install.sh"

failures=0
expect() {
  local what=$1 want=$2 got=$3
  if [ "$want" != "$got" ]; then
    failures=$((failures + 1))
    printf 'FAIL %s\n  want: %s\n  got:  %s\n' "$what" "$want" "$got"
  fi
}
count() { grep -cF -- "$1" "$2" || true; }

cat > "$work/agentos.jsonc" <<'EOF'
// the Docker config
{
  "identity": { "package": "/usr/share/agentos/identities/orbi" },
  "memory": { "backend": "memoryos", "url": "http://memoryos:8080" },
  "sessions": { "db": "/workspace/.agentos/sessions.sqlite3" },
  "coding": { "workers": [
    { "name": "server", "url": "http://worker:4097/mcp", "token_env": "AGENTOS_WORKER_TOKEN" },
    { "name": "mac", "url": "http://mac-relay:4098/mcp", "token_env": "AGENTOS_MAC_WORKER_TOKEN" }
  ] },
  "server": { "gateway": { "discord": { "bot_token": "SECRET-BOT-TOKEN-VALUE" } } }
}
EOF

rewrite_config "$work/agentos.jsonc" "$work/out.jsonc"
expect "identity path" 1 "$(count '"/usr/local/share/agentos/identities/orbi"' "$work/out.jsonc")"
expect "memoryos url" 1 "$(count 'http://127.0.0.1:8280' "$work/out.jsonc")"
expect "worker url" 1 "$(count 'http://127.0.0.1:4097/mcp' "$work/out.jsonc")"
expect "mac relay url" 1 "$(count 'http://127.0.0.1:4098/mcp' "$work/out.jsonc")"
expect "workspace path" 1 "$(count '/var/lib/agentos/.agentos/sessions.sqlite3' "$work/out.jsonc")"
expect "no Docker names left" 0 "$(grep -cE 'memoryos:8080|worker:4097|mac-relay|/workspace|/usr/share/agentos' "$work/out.jsonc" || true)"
expect "backup directory added" 1 "$(count '"backup": { "directory": "/var/backups/agentos" }' "$work/out.jsonc")"
expect "secret untouched" 1 "$(count 'SECRET-BOT-TOKEN-VALUE' "$work/out.jsonc")"
expect "original untouched" 1 "$(count 'http://memoryos:8080' "$work/agentos.jsonc")"

# MemoryOS on its newer container port 6366 is rewritten too.
sed -e 's#memoryos:8080#memoryos:6366#' "$work/agentos.jsonc" > "$work/port-6366.jsonc"
rewrite_config "$work/port-6366.jsonc" "$work/port-6366.out"
expect "memoryos 6366 url" 1 "$(count 'http://127.0.0.1:8280' "$work/port-6366.out")"
expect "no memoryos name left" 0 "$(count 'memoryos:' "$work/port-6366.out")"

# An existing backup block is left alone.
sed -e 's#^{$#{ "backup": { "directory": "/elsewhere" },#' "$work/agentos.jsonc" > "$work/with-backup.jsonc"
rewrite_config "$work/with-backup.jsonc" "$work/with-backup.out"
expect "existing backup block kept" 0 "$(count '/var/backups/agentos' "$work/with-backup.out")"

# The printed diff names the rewrites and never a secret.
printed=$(print_rewrites "$work/agentos.jsonc")
case "$printed" in *SECRET-BOT-TOKEN-VALUE*) expect "diff hides secrets" hidden shown ;; esac
case "$printed" in *'http://memoryos:8080 => http://127.0.0.1:8280 (1 lines)'*) ;; *) expect "diff names the memoryos rewrite" yes no ;; esac

cat > "$work/.env" <<'EOF'
# compose env
AGENTOS_API_KEY=api-key-value-123
export MEMORYOS_API_KEY=memory-key-value-456
AGENTOS_OPENCODE_GO_API_KEY=model-key-value-789
AGENTOS_WORKER_TOKEN=worker-token-value
AGENTOS_MAC_WORKER_TOKEN=mac-token-value
CLAUDE_CODE_OAUTH_TOKEN=oauth-value
AGENTOS_CONFIG_GID=1000
AGENTOS_TUNNEL_UID=1000
AGENTOS_WORKER_REPOS=agentos=/srv/agentos.git other=https://example.com/o.git
EOF
output=$(split_env "$work/.env" "$work/agentos.env" "$work/worker.env")
case "$output" in
  *value*) expect "split_env prints no values" none "$output" ;;
esac
expect "server keeps its five keys" 5 "$(grep -c '' "$work/agentos.env")"
expect "server has the api key" 1 "$(count 'AGENTOS_API_KEY=api-key-value-123' "$work/agentos.env")"
expect "export prefix removed" 1 "$(count 'MEMORYOS_API_KEY=memory-key-value-456' "$work/agentos.env")"
expect "server has no Docker-only key" 0 "$(count 'AGENTOS_CONFIG_GID' "$work/agentos.env")"
expect "server has no worker-only key" 0 "$(count 'CLAUDE_CODE_OAUTH_TOKEN' "$work/agentos.env")"
expect "worker has the shared token" 1 "$(count 'AGENTOS_WORKER_TOKEN=worker-token-value' "$work/worker.env")"
expect "worker has the model key" 1 "$(count 'AGENTOS_OPENCODE_GO_API_KEY=' "$work/worker.env")"
expect "worker has its oauth token" 1 "$(count 'CLAUDE_CODE_OAUTH_TOKEN=oauth-value' "$work/worker.env")"
expect "worker has no api key of the server" 0 "$(count 'AGENTOS_API_KEY' "$work/worker.env")"

fix_worker_repos "$work/worker.env"
expect "container repo path becomes this checkout" 1 "$(count "agentos=$ROOT/.git other=https://example.com/o.git" "$work/worker.env")"
expect "default agent added" 1 "$(count 'AGENTOS_WORKER_DEFAULT_AGENT=opencode' "$work/worker.env")"

# No repositories in the env: the default one is added.
printf 'AGENTOS_WORKER_TOKEN=t\n' > "$work/bare.env"
fix_worker_repos "$work/bare.env"
expect "default repository added" 1 "$(count "AGENTOS_WORKER_REPOS=agentos=$ROOT/.git" "$work/bare.env")"

expect "env_value strips quotes" "abc" "$(printf 'K="abc"\n' > "$work/q.env"; env_value "$work/q.env" K)"

# The units and the sudoers file are well formed enough to read.
for unit in agentos agentos-worker agentos-mac-relay; do
  grep -q '^ExecStart=' "$root/deploy/native/$unit.service" || expect "$unit has ExecStart" yes no
done
expect "server stop timeout covers the 30 s turn drain" 1 "$(count 'TimeoutStopSec=45' "$root/deploy/native/agentos.service")"
expect "worker has no sudoers rule" 0 "$(grep -c '^agentos-worker' "$root/deploy/native/agentos.sudoers" || true)"

if [ "$failures" -gt 0 ]; then
  echo "$failures failed"
  exit 1
fi
echo "install: all conversions pass"
