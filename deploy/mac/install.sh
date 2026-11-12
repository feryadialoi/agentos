#!/bin/bash
# Installs the Mac worker and its tunnel as launchd agents for the current user. Re-run to update.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
config="$HOME/.config/agentos"
agents="$HOME/Library/LaunchAgents"
logs="$HOME/Library/Logs/agentos"
mkdir -p "$config/bin" "$agents" "$logs"
install -m 755 "$here/agentos-worker.sh" "$here/agentos-tunnel.sh" "$config/bin/"

if [ ! -f "$config/worker.token" ]; then
    (umask 077 && openssl rand -hex 32 > "$config/worker.token")
    echo "created $config/worker.token: set the same value as AGENTOS_MAC_WORKER_TOKEN on the VPS"
fi
if [ ! -f "$config/worker.repos" ]; then
    echo "# name=/absolute/path, one per line" > "$config/worker.repos"
    echo "created $config/worker.repos: list the repositories jobs may use"
fi

plist() {
    local label=$1 script=$2
    cat > "$agents/$label.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key><array><string>$config/bin/$script</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>15</integer>
  <key>StandardOutPath</key><string>$logs/$label.log</string>
  <key>StandardErrorPath</key><string>$logs/$label.log</string>
</dict>
</plist>
PLIST
    launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$agents/$label.plist"
}
plist dev.feryadi.agentos-worker agentos-worker.sh
plist dev.feryadi.agentos-tunnel agentos-tunnel.sh
echo "installed; logs in $logs"
