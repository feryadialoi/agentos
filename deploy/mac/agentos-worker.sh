#!/bin/bash
# Runs `agentos worker` on this Mac for the VPS AgentOS. launchd starts it (install.sh).
#
# ~/.config/agentos/worker.token  the bearer token, same value as AGENTOS_MAC_WORKER_TOKEN on the VPS
# ~/.config/agentos/worker.repos  one `name=/absolute/path` per line, the repositories jobs may use
set -euo pipefail

config="$HOME/.config/agentos"
export PATH="$HOME/.local/bin:$HOME/.opencode/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
AGENTOS_WORKER_TOKEN="$(cat "$config/worker.token")"
export AGENTOS_WORKER_TOKEN

args=()
while IFS= read -r line; do
    case "$line" in '' | '#'*) continue ;; esac
    args+=(--repo "$line")
done < "$config/worker.repos"

exec agentos worker --listen 127.0.0.1:4097 "${args[@]}"
