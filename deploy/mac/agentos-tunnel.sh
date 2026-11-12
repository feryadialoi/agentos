#!/bin/bash
# Keeps the Mac's worker reachable from the VPS: a reverse SSH forward from a socket in the VPS
# deploy directory to the worker on 127.0.0.1:4097. The VPS `mac-relay` container serves that
# socket to AgentOS. launchd restarts this when the connection drops (install.sh).
set -uo pipefail

host="${AGENTOS_TUNNEL_HOST:-deploy@ssh.feryadi.dev}"
key="${AGENTOS_TUNNEL_KEY:-$HOME/.ssh/gateos_deploy}"
socket="${AGENTOS_TUNNEL_SOCKET:-/home/deploy/agentos/deploy/tunnel/mac-worker.sock}"
ssh_opts=(-i "$key" -o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=30 -o ServerAliveCountMax=3)

# A socket left by a dropped session blocks the next forward; sshd does not replace it.
ssh "${ssh_opts[@]}" "$host" "mkdir -p '$(dirname "$socket")' && rm -f '$socket'" || exit 1
exec ssh "${ssh_opts[@]}" -N -o ExitOnForwardFailure=yes -o StreamLocalBindMask=0177 \
    -R "$socket:127.0.0.1:4097" "$host"
