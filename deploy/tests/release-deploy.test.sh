#!/usr/bin/env bash
# Tests deploy/release-deploy.sh against a fake `docker` and `git`, so no server is needed.
# Run from the repository root: bash deploy/tests/release-deploy.test.sh
#
# The fake keeps its state in files: which image each service runs, the restart count, and a log
# of every call that changes something. A scenario name decides how the new release misbehaves.

set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin"

cat > "$work/bin/docker" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
state=$FAKE_STATE
scenario=$(cat "$state/scenario")
new_tag=$(cat "$state/new_tag")
image() { cat "$state/image-$1" 2>/dev/null || true; }
tag_of() { local i; i=$(image agentos); echo "${i##*:}"; }
on_new() { [ "$(tag_of)" = "$new_tag" ]; }

if [ "$1" = inspect ]; then
  case "$3" in
    *Config.Image*) image "${4#id-}" ;;
    *RestartCount*) cat "$state/restarts" ;;
  esac
  exit 0
fi

[ "$1" = compose ] || exit 0
shift 3 # compose -f <file>
case "$1" in
  ps)
    [ -n "$(image "$3")" ] && echo "id-$3"
    exit 0
    ;;
  pull)
    echo "pull $AGENTOS_IMAGE" >> "$state/log"
    ;;
  up)
    echo "up $AGENTOS_IMAGE" >> "$state/log"
    if [ "$scenario" = unhealthy ] && [ "${AGENTOS_IMAGE##*:}" = "$new_tag" ]; then
      exit 1
    fi
    echo "$AGENTOS_IMAGE" > "$state/image-agentos"
    echo "$AGENTOS_WORKER_IMAGE" > "$state/image-worker"
    echo 0 > "$state/restarts"
    ;;
  logs) ;;
  exec)
    # exec -T agentos <command...>
    shift 3
    if [ "$1" = agentos ]; then
      case "$2" in
        backup)
          if [ "$scenario" = no_backup_cmd ]; then exit 2; fi
          if [ "$3" = --help ]; then exit 0; fi
          echo "backup run on $(tag_of)" >> "$state/log"
          [ "$scenario" = backup_fails ] && exit 1
          exit 0
          ;;
        smoke)
          # no_smoke_cmd: no image has the command. smoke_new_only: the old image has none.
          if [ "$scenario" = no_smoke_cmd ]; then exit 2; fi
          if [ "$scenario" = smoke_new_only ] && ! on_new; then exit 2; fi
          if [ "$3" = --help ]; then exit 0; fi
          echo "smoke run on $(tag_of)" >> "$state/log"
          [ "$scenario" = smoke_not_configured ] && exit 2
          [ "$scenario" = smoke_fails_both ] && exit 1
          [ "$scenario" = smoke_new_only ] && on_new && exit 1
          [ "$scenario" = smoke_fails_after ] && on_new && exit 1
          [ "$scenario" = smoke_fails_before ] && ! on_new && exit 1
          # smoke_flaky_once: the first smoke run on the new release gets no answer, the next does.
          if [ "$scenario" = smoke_flaky_once ] && on_new && [ ! -e "$state/smoke_flaked" ]; then
            touch "$state/smoke_flaked"
            exit 1
          fi
          exit 0
          ;;
      esac
      exit 0
    fi
    request=$3
    case "$request" in
      *"/health/ready")
        version=$(tag_of)
        version=${version#v}
        if on_new && [ "$scenario" = wrong_version ]; then version=0.0.0; fi
        if on_new && [ "$scenario" = restarts ]; then echo 1 > "$state/restarts"; fi
        if on_new && [ "$scenario" = dies_later ]; then
          calls=$(($(cat "$state/ready_calls" 2>/dev/null || echo 0) + 1))
          echo "$calls" > "$state/ready_calls"
          [ "$calls" -gt 1 ] && exit 22
        fi
        echo "{\"status\":\"ok\",\"version\":\"$version\"}"
        ;;
      *"/api/v1/gateway/health")
        connected=true
        fatal=null
        if on_new && [ "$scenario" = bots_down ]; then connected=false; fi
        if on_new && [ "$scenario" = bot_fatal ]; then fatal=4004; fi
        if [ "$scenario" = bots_down_before ]; then connected=false; fi
        if [ "$scenario" = no_bots ]; then
          echo '{"bots":[],"budgets":{"bots":[]},"checkedAtMs":1,"configured":true}'
        else
          # Keys in the server's order (sorted), with the other `bots` list of the real answer
          # after the one that matters: token usage per bot, empty on a quiet day.
          echo "{\"backup\":{\"sets\":1},\"bots\":[{\"applicationId\":\"1\",\"connected\":true,\"fatalCloseCode\":null},{\"applicationId\":\"2\",\"connected\":$connected,\"fatalCloseCode\":$fatal}],\"budgets\":{\"bots\":[],\"day\":\"2026-11-15\"},\"checkedAtMs\":1,\"configured\":true,\"websocket\":{\"connected\":true,\"fatalCloseCode\":null,\"reconnects\":0}}"
        fi
        ;;
    esac
    ;;
esac
exit 0
FAKE

cat > "$work/bin/git" <<'FAKE'
#!/usr/bin/env bash
echo "git $*" >> "$FAKE_STATE/log"
FAKE
chmod +x "$work/bin/docker" "$work/bin/git"

failures=0

# run <scenario> <previous tag or none>: deploys v0.1.2 over it and leaves the result in $status,
# $output and the state directory.
run() {
  local scenario=$1 previous=$2
  FAKE_STATE="$work/state-$scenario"
  rm -rf "$FAKE_STATE"
  mkdir -p "$FAKE_STATE"
  echo "$scenario" > "$FAKE_STATE/scenario"
  echo v0.1.2 > "$FAKE_STATE/new_tag"
  echo 0 > "$FAKE_STATE/restarts"
  : > "$FAKE_STATE/log"
  if [ "$previous" != none ]; then
    echo "ghcr.io/feryadialoi/agentos:$previous" > "$FAKE_STATE/image-agentos"
    echo "ghcr.io/feryadialoi/agentos-worker:$previous" > "$FAKE_STATE/image-worker"
  fi
  set +e
  output=$(cd "$work" && FAKE_STATE=$FAKE_STATE PATH="$work/bin:$PATH" \
    CHECK_TIMEOUT="${CHECK_TIMEOUT:-2}" CHECK_INTERVAL=1 SETTLE=0 \
    bash "$root/deploy/release-deploy.sh" v0.1.2 abc123 2>&1)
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

running() { cat "$FAKE_STATE/image-agentos" 2>/dev/null || echo none; }
logged() { grep -c "$1" "$FAKE_STATE/log" || true; }

new=ghcr.io/feryadialoi/agentos:v0.1.2
old=ghcr.io/feryadialoi/agentos:v0.1.1

run ok v0.1.1
expect "ok: exit" 0 "$status"
expect "ok: running" "$new" "$(running)"
expect "ok: snapshot taken on the old version" 1 "$(logged 'backup run on v0.1.1')"
expect "ok: no rollback checkout" 0 "$(logged 'git checkout')"

run first_deploy none
expect "first deploy: exit" 0 "$status"
expect "first deploy: running" "$new" "$(running)"
expect "first deploy: no snapshot without a server" 0 "$(logged 'backup run')"

run no_backup_cmd v0.1.1
expect "old server without the backup command: exit" 0 "$status"
expect "old server without the backup command: running" "$new" "$(running)"

run backup_fails v0.1.1
expect "snapshot fails: exit" 0 "$status"
expect "snapshot fails: the release still deploys" "$new" "$(running)"
expect "snapshot fails: says so" 1 "$(printf '%s' "$output" | grep -c 'WARNING: the pre-deploy snapshot failed')"

run unhealthy v0.1.1
expect "never healthy: exit" 1 "$status"
expect "never healthy: rolled back" "$old" "$(running)"
expect "never healthy: previous checkout restored" 1 "$(logged 'git checkout --quiet --detach abc123')"

run wrong_version v0.1.1
expect "wrong version: exit" 1 "$status"
expect "wrong version: rolled back" "$old" "$(running)"

run restarts v0.1.1
expect "container restarted: exit" 1 "$status"
expect "container restarted: rolled back" "$old" "$(running)"

run dies_later v0.1.1
expect "dies after the first check: exit" 1 "$status"
expect "dies after the first check: rolled back" "$old" "$(running)"

run bots_down v0.1.1
expect "bot down after deploy: exit" 1 "$status"
expect "bot down after deploy: rolled back" "$old" "$(running)"

run bot_fatal v0.1.1
expect "bot fatal close after deploy: exit" 1 "$status"
expect "bot fatal close after deploy: rolled back" "$old" "$(running)"

run bots_down_before v0.1.1
expect "bot already down before: exit" 0 "$status"
expect "bot already down before: new version stays" "$new" "$(running)"

run no_bots v0.1.1
expect "no bots configured: exit" 0 "$status"
expect "no bots configured: running" "$new" "$(running)"

run ok v0.1.1
expect "smoke passes: ran on the old and the new release" 2 "$(logged 'smoke run on')"
expect "smoke passes: ran on the old one first" 1 "$(logged 'smoke run on v0.1.1')"
expect "smoke passes: ran on the new one" 1 "$(logged 'smoke run on v0.1.2')"

run smoke_fails_after v0.1.1
expect "smoke fails after deploy: exit" 1 "$status"
expect "smoke fails after deploy: rolled back" "$old" "$(running)"
expect "smoke fails after deploy: says why" 1 "$(printf '%s' "$output" | grep -c 'smoke test failed after the deploy')"

run smoke_flaky_once v0.1.1
expect "smoke fails once then answers: exit" 0 "$status"
expect "smoke fails once then answers: no rollback" "$new" "$(running)"
expect "smoke fails once then answers: tried twice on the new release" 2 "$(logged 'smoke run on v0.1.2')"

run smoke_fails_after v0.1.1
expect "smoke fails twice after deploy: tried twice before rolling back" 2 "$(logged 'smoke run on v0.1.2')"

run smoke_fails_both v0.1.1
expect "smoke fails before and after: exit" 0 "$status"
expect "smoke fails before and after: no rollback" "$new" "$(running)"
expect "smoke fails before and after: warns" 1 "$(printf '%s' "$output" | grep -c 'WARNING: smoke test failed, but it did not pass before')"

run smoke_fails_before v0.1.1
expect "smoke fails before, passes after: exit" 0 "$status"
expect "smoke fails before, passes after: new version stays" "$new" "$(running)"

run no_smoke_cmd v0.1.1
expect "image without the smoke command: exit" 0 "$status"
expect "image without the smoke command: running" "$new" "$(running)"
expect "image without the smoke command: never run" 0 "$(logged 'smoke run')"
expect "image without the smoke command: says so" 1 "$(printf '%s' "$output" | grep -c 'running version has no smoke command')"

run smoke_new_only v0.1.1
expect "smoke only on the new image, failing: exit" 0 "$status"
expect "smoke only on the new image, failing: no baseline, no rollback" "$new" "$(running)"

run smoke_not_configured v0.1.1
expect "smoke not configured: exit" 0 "$status"
expect "smoke not configured: running" "$new" "$(running)"
expect "smoke not configured: skips with a message" 1 "$(printf '%s' "$output" | grep -c 'smoke test not configured (no notify channel), skipping the smoke test before')"

run ok none
expect "first deploy: no smoke test on a server that is not running" 1 "$(logged 'smoke run')"

run wrong_version none
expect "first deploy fails: exit" 1 "$status"
expect "first deploy fails: nothing to go back to" "$new" "$(running)"

if [ "$failures" -gt 0 ]; then
  echo "$failures failed"
  exit 1
fi
echo "release-deploy: all scenarios pass"
