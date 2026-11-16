#!/usr/bin/env bash
# Tests deploy/release-deploy-native.sh against a fake `curl`, `systemctl` and `systemd-run`, so
# no server and no GitHub are needed. Run from the repository root:
#   bash deploy/tests/release-deploy-native.test.sh
#
# The fakes keep their state in files: the version the running server reports, its restart
# count, which units are active, and a log of every call that changes something. The release is
# a real tarball with a real checksum holding a fake `agentos` that knows --version, backup and
# smoke. A scenario name decides how the new release misbehaves.

set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin"

# The fake agentos, with its version baked in: fake_agentos <version> prints the script.
fake_agentos() {
  cat <<FAKE
#!/usr/bin/env bash
set -euo pipefail
state=\$FAKE_STATE
scenario=\$(cat "\$state/scenario")
ver=$1
on_new() { [ "\$ver" = 0.1.2 ]; }
case "\$1" in
  --version) echo "agentos \$ver" ;;
  backup)
    if [ "\$scenario" = no_backup_cmd ]; then exit 2; fi
    if [ "\${2:-}" = --help ]; then exit 0; fi
    echo "backup run on \$ver" >> "\$state/log"
    [ "\$scenario" = backup_fails ] && exit 1
    exit 0
    ;;
  smoke)
    if [ "\$scenario" = no_smoke_cmd ]; then exit 2; fi
    if [ "\$scenario" = smoke_new_only ] && ! on_new; then exit 2; fi
    if [ "\${2:-}" = --help ]; then exit 0; fi
    echo "smoke run on \$ver" >> "\$state/log"
    [ "\$scenario" = smoke_not_configured ] && exit 2
    [ "\$scenario" = smoke_fails_both ] && exit 1
    [ "\$scenario" = smoke_new_only ] && on_new && exit 1
    [ "\$scenario" = smoke_fails_after ] && on_new && exit 1
    [ "\$scenario" = smoke_fails_before ] && ! on_new && exit 1
    if [ "\$scenario" = smoke_flaky_once ] && on_new && [ ! -e "\$state/smoke_flaked" ]; then
      touch "\$state/smoke_flaked"
      exit 1
    fi
    exit 0
    ;;
esac
FAKE
}

cat > "$work/bin/curl" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
state=$FAKE_STATE
scenario=$(cat "$state/scenario")
url=""
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out=$2; shift ;;
    -K) cat > /dev/null ;; # the header goes on stdin
    http*) url=$1 ;;
  esac
  shift
done
ver=$(cat "$state/running_version" 2>/dev/null || echo none)
on_new() { [ "$ver" = 0.1.2 ]; }

case "$url" in
  */releases/tags/*)
    assets='"name": "agentos-linux-x86_64.tar.gz"'
    echo '{
  "assets": [
    {
      "url": "https://api.example.test/repos/o/r/releases/assets/111",
      "id": 111,
      "name": "agentos-linux-x86_64.tar.gz"
    },'
    if [ "$scenario" != no_checksum_asset ]; then
      echo '    {
      "url": "https://api.example.test/repos/o/r/releases/assets/222",
      "id": 222,
      "name": "agentos-linux-x86_64.tar.gz.sha256"
    }'
    else
      echo '    {
      "url": "https://api.example.test/repos/o/r/releases/assets/333",
      "id": 333,
      "name": "notes.txt"
    }'
    fi
    echo '  ]
}'
    ;;
  */releases/assets/111) cp "$state/asset.tgz" "$out" ;;
  */releases/assets/222) cp "$state/asset.sha256" "$out" ;;
  */health/ready)
    if on_new && [ "$scenario" = restarts ]; then echo 1 > "$state/restarts"; fi
    if on_new && [ "$scenario" = wrong_version ]; then ver=0.0.0; fi
    if on_new && [ "$scenario" = dies_later ]; then
      calls=$(($(cat "$state/ready_calls" 2>/dev/null || echo 0) + 1))
      echo "$calls" > "$state/ready_calls"
      [ "$calls" -gt 1 ] && exit 22
    fi
    [ "$ver" = none ] && exit 7
    echo "{\"status\":\"ok\",\"version\":\"$ver\"}"
    ;;
  */api/v1/gateway/health)
    [ "$ver" = none ] && exit 7
    connected=true
    fatal=null
    if on_new && [ "$scenario" = bots_down ]; then connected=false; fi
    if on_new && [ "$scenario" = bot_fatal ]; then fatal=4004; fi
    if [ "$scenario" = bots_down_before ]; then connected=false; fi
    if [ "$scenario" = no_bots ]; then
      echo '{"bots":[],"budgets":{"bots":[]},"checkedAtMs":1,"configured":true}'
    else
      echo "{\"backup\":{\"sets\":1},\"bots\":[{\"applicationId\":\"1\",\"connected\":true,\"fatalCloseCode\":null},{\"applicationId\":\"2\",\"connected\":$connected,\"fatalCloseCode\":$fatal}],\"budgets\":{\"bots\":[],\"day\":\"2026-11-15\"},\"checkedAtMs\":1,\"configured\":true,\"websocket\":{\"connected\":true,\"fatalCloseCode\":null,\"reconnects\":0}}"
    fi
    ;;
esac
exit 0
FAKE

cat > "$work/bin/systemctl" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
state=$FAKE_STATE
scenario=$(cat "$state/scenario")
case "$1" in
  restart)
    shift
    echo "restart $*" >> "$state/log"
    ver=$("$BIN" --version | awk '{print $2}')
    if [ "$scenario" = restart_fails ] && [ "$ver" = 0.1.2 ]; then exit 1; fi
    echo "$ver" > "$state/running_version"
    echo 0 > "$state/restarts"
    for unit in "$@"; do touch "$state/active-$unit"; done
    if [ "$scenario" = worker_down ] && [ "$ver" = 0.1.2 ]; then rm -f "$state/active-agentos-worker"; fi
    ;;
  is-active)
    [ -e "$state/active-${*: -1}" ]
    ;;
  show)
    cat "$state/restarts"
    ;;
esac
exit 0
FAKE

cat > "$work/bin/systemd-run" <<'FAKE'
#!/usr/bin/env bash
# Runs the command after the options, as the real one would in a transient unit.
while [ $# -gt 0 ]; do
  case "$1" in
    -p) echo "$2" >> "$FAKE_STATE/unit_properties"; shift 2 ;;
    -*) shift ;;
    *) break ;;
  esac
done
exec "$@"
FAKE
chmod +x "$work/bin/curl" "$work/bin/systemctl" "$work/bin/systemd-run"

sha_of() {
  if command -v sha256sum > /dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi
}

failures=0

# run <scenario> <previous version or none>: deploys v0.1.2 over it and leaves the result in
# $status, $output and the state directory.
run() {
  local scenario=$1 previous=$2 shipped=0.1.2
  [ "$scenario" = wrong_binary_version ] && shipped=9.9.9
  FAKE_STATE="$work/state-$scenario"
  rm -rf "$FAKE_STATE" "$work/srv"
  mkdir -p "$FAKE_STATE" "$work/srv/etc" "$work/srv/data" "$work/srv/dist"
  echo "$scenario" > "$FAKE_STATE/scenario"
  echo 0 > "$FAKE_STATE/restarts"
  : > "$FAKE_STATE/log"
  echo 'AGENTOS_API_KEY=test-key' > "$work/srv/etc/agentos.env"
  fake_agentos "$shipped" > "$work/srv/dist/agentos"
  chmod +x "$work/srv/dist/agentos"
  tar -czf "$FAKE_STATE/asset.tgz" -C "$work/srv/dist" agentos
  # The checksum file is named like the release's: it holds the name of the archive.
  cp "$FAKE_STATE/asset.tgz" "$work/srv/dist/agentos-linux-x86_64.tar.gz"
  (cd "$work/srv/dist" && sha_of agentos-linux-x86_64.tar.gz > "$FAKE_STATE/asset.sha256")
  [ "$scenario" = bad_checksum ] && echo "0000000000000000000000000000000000000000000000000000000000000000  agentos-linux-x86_64.tar.gz" > "$FAKE_STATE/asset.sha256"
  BIN="$work/srv/agentos"
  if [ "$previous" != none ]; then
    fake_agentos "$previous" > "$BIN"
    chmod +x "$BIN"
    echo "$previous" > "$FAKE_STATE/running_version"
    touch "$FAKE_STATE/active-agentos" "$FAKE_STATE/active-agentos-worker"
  fi
  set +e
  output=$(cd "$work" && FAKE_STATE=$FAKE_STATE BIN=$BIN PATH="$work/bin:$PATH" SUDO="" \
    AGENTOS_ETC="$work/srv/etc" AGENTOS_DATA="$work/srv/data" IDENTITIES_DIR="$work/srv/identities" \
    AGENTOS_URL=http://fake.test GITHUB_API_URL=https://api.example.test GH_TOKEN=test-token \
    CHECK_TIMEOUT="${CHECK_TIMEOUT:-2}" CHECK_INTERVAL=1 SETTLE=0 \
    bash "$root/deploy/release-deploy-native.sh" v0.1.2 2>&1)
  status=$?
  set -e
  if [ -n "${VERBOSE:-}" ]; then
    printf '== %s (previous %s): exit %s\n%s\n-- calls\n' "$scenario" "$previous" "$status" "$output"
    cat "$FAKE_STATE/log"
  fi
}

expect() {
  local what=$1 want=$2 got=$3
  if [ "$want" != "$got" ]; then
    failures=$((failures + 1))
    printf 'FAIL %s\n  want: %s\n  got:  %s\n%s\n' "$what" "$want" "$got" "$output"
  fi
}

running() { FAKE_STATE=$FAKE_STATE "$BIN" --version 2> /dev/null | awk '{print $2}' || echo none; }
logged() { grep -c "$1" "$FAKE_STATE/log" || true; }
said() { printf '%s' "$output" | grep -c "$1" || true; }

run ok 0.1.1
expect "ok: exit" 0 "$status"
expect "ok: running" 0.1.2 "$(running)"
expect "ok: previous binary kept" 0.1.1 "$(FAKE_STATE=$FAKE_STATE "$BIN.previous" --version | awk '{print $2}')"
expect "ok: snapshot taken on the old version" 1 "$(logged 'backup run on 0.1.1')"
expect "ok: both units restarted once" 1 "$(logged 'restart agentos agentos-worker')"
expect "ok: service commands run as agentos in its directory" 1 "$(grep -cx "WorkingDirectory=$work/srv/data" "$FAKE_STATE/unit_properties" | head -n 1 | sed 's/^[2-9]/1/')"
expect "ok: service commands run as agentos with its env file" 1 "$(grep -cx "EnvironmentFile=$work/srv/etc/agentos.env" "$FAKE_STATE/unit_properties" | head -n 1 | sed 's/^[2-9]/1/')"
expect "ok: no --config on the service commands" 0 "$(grep -c -- '--config' "$FAKE_STATE/log" || true)"
expect "ok: identities synced" 1 "$(find "$work/srv/identities" -maxdepth 1 -name orbi -type d 2> /dev/null | wc -l | tr -d ' ')"
expect "ok: token never printed" 0 "$(said 'test-token')"

run first_deploy none
expect "first deploy: exit" 0 "$status"
expect "first deploy: running" 0.1.2 "$(running)"
expect "first deploy: no snapshot without a server" 0 "$(logged 'backup run')"
expect "first deploy: no smoke test on a server that is not running" 1 "$(logged 'smoke run')"

run bad_checksum 0.1.1
expect "bad checksum: exit" 1 "$status"
expect "bad checksum: nothing installed" 0.1.1 "$(running)"
expect "bad checksum: nothing restarted" 0 "$(logged 'restart')"
expect "bad checksum: says so" 1 "$(said 'checksum of agentos-linux-x86_64.tar.gz does not match')"

run no_checksum_asset 0.1.1
expect "release without a checksum file: exit" 1 "$status"
expect "release without a checksum file: nothing installed" 0.1.1 "$(running)"

run wrong_binary_version 0.1.1
expect "binary of another version: exit" 1 "$status"
expect "binary of another version: nothing installed" 0.1.1 "$(running)"
expect "binary of another version: nothing restarted" 0 "$(logged 'restart')"

run no_backup_cmd 0.1.1
expect "old server without the backup command: exit" 0 "$status"
expect "old server without the backup command: running" 0.1.2 "$(running)"

run backup_fails 0.1.1
expect "snapshot fails: exit" 0 "$status"
expect "snapshot fails: the release still deploys" 0.1.2 "$(running)"
expect "snapshot fails: says so" 1 "$(said 'WARNING: the pre-deploy snapshot failed')"

run restart_fails 0.1.1
expect "units do not restart: exit" 1 "$status"
expect "units do not restart: rolled back" 0.1.1 "$(running)"

run wrong_version 0.1.1
expect "wrong version: exit" 1 "$status"
expect "wrong version: rolled back" 0.1.1 "$(running)"
expect "wrong version: both units restarted again" 2 "$(logged 'restart agentos agentos-worker')"

run restarts 0.1.1
expect "server restarted: exit" 1 "$status"
expect "server restarted: rolled back" 0.1.1 "$(running)"
expect "server restarted: says so" 1 "$(said 'the server restarted (0 to 1 restarts)')"

run dies_later 0.1.1
expect "dies after the first check: exit" 1 "$status"
expect "dies after the first check: rolled back" 0.1.1 "$(running)"

run worker_down 0.1.1
expect "worker not running: exit" 1 "$status"
expect "worker not running: rolled back" 0.1.1 "$(running)"

run bots_down 0.1.1
expect "bot down after deploy: exit" 1 "$status"
expect "bot down after deploy: rolled back" 0.1.1 "$(running)"

run bot_fatal 0.1.1
expect "bot fatal close after deploy: exit" 1 "$status"
expect "bot fatal close after deploy: rolled back" 0.1.1 "$(running)"

run bots_down_before 0.1.1
expect "bot already down before: exit" 0 "$status"
expect "bot already down before: new version stays" 0.1.2 "$(running)"

run no_bots 0.1.1
expect "no bots configured: exit" 0 "$status"
expect "no bots configured: running" 0.1.2 "$(running)"

run ok 0.1.1
expect "smoke passes: ran on the old and the new release" 2 "$(logged 'smoke run on')"
expect "smoke passes: ran on the old one first" 1 "$(logged 'smoke run on 0.1.1')"
expect "smoke passes: ran on the new one" 1 "$(logged 'smoke run on 0.1.2')"

run smoke_fails_after 0.1.1
expect "smoke fails after deploy: exit" 1 "$status"
expect "smoke fails after deploy: rolled back" 0.1.1 "$(running)"
expect "smoke fails after deploy: tried twice on the new release" 2 "$(logged 'smoke run on 0.1.2')"
expect "smoke fails after deploy: says why" 1 "$(said 'smoke test failed after the deploy')"

run smoke_flaky_once 0.1.1
expect "smoke fails once then answers: exit" 0 "$status"
expect "smoke fails once then answers: no rollback" 0.1.2 "$(running)"
expect "smoke fails once then answers: tried twice on the new release" 2 "$(logged 'smoke run on 0.1.2')"

run smoke_fails_both 0.1.1
expect "smoke fails before and after: exit" 0 "$status"
expect "smoke fails before and after: no rollback" 0.1.2 "$(running)"
expect "smoke fails before and after: warns" 1 "$(said 'WARNING: smoke test failed, but it did not pass before')"

run smoke_fails_before 0.1.1
expect "smoke fails before, passes after: exit" 0 "$status"
expect "smoke fails before, passes after: new version stays" 0.1.2 "$(running)"

run no_smoke_cmd 0.1.1
expect "binary without the smoke command: exit" 0 "$status"
expect "binary without the smoke command: never run" 0 "$(logged 'smoke run')"
expect "binary without the smoke command: says so" 1 "$(said 'running version has no smoke command')"

run smoke_new_only 0.1.1
expect "smoke only on the new binary, failing: exit" 0 "$status"
expect "smoke only on the new binary, failing: no baseline, no rollback" 0.1.2 "$(running)"

run smoke_not_configured 0.1.1
expect "smoke not configured: exit" 0 "$status"
expect "smoke not configured: skips with a message" 1 "$(said 'smoke test not configured (no notify channel), skipping the smoke test before')"

run wrong_version none
expect "first deploy fails: exit" 1 "$status"
expect "first deploy fails: nothing to go back to" 1 "$(said 'no previous binary to go back to')"

if [ "$failures" -gt 0 ]; then
  echo "$failures failed"
  exit 1
fi
echo "release-deploy-native: all scenarios pass"
