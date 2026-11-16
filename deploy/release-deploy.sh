#!/usr/bin/env bash
# Deploys one release on the VPS, checks that it really works, and puts the previous release back
# when it does not. Called by .github/workflows/release.yml from the checkout root, after the new
# commit is checked out:
#
#   deploy/release-deploy.sh <tag> [previous-sha]
#
# Steps: snapshot the databases with the running version, start the new images, then check the
# new server: it reports the released version, its container did not restart, and every Discord
# bot that was connected before the deploy is connected again, and a bot answers a ping in the
# notify channel (`agentos smoke`, skipped when the image or config has none). If a check fails,
# or the smoke test fails after passing on the previous release, the previous
# images (and the previous checkout, for its compose file) are started again and the script exits
# with 1, so the workflow run fails and the release is visibly not deployed.
#
# Everything runs inside main(), so bash has read the whole file before the checkout can change it.

set -euo pipefail

COMPOSE_FILE=${COMPOSE_FILE:-deploy/docker-compose.yml}
SERVICES=(agentos worker mac-relay)
# How long the new server gets to pass the checks, and how often they are tried.
CHECK_TIMEOUT=${CHECK_TIMEOUT:-180}
CHECK_INTERVAL=${CHECK_INTERVAL:-5}
# Pause between the first passing check and the confirming one.
SETTLE=${SETTLE:-30}
REGISTRY=${REGISTRY:-ghcr.io/feryadialoi}

compose() {
  docker compose -f "$COMPOSE_FILE" "$@"
}

say() {
  printf '%s\n' "deploy: $*"
}

# The image a service's container runs now, or nothing when it has none.
running_image() {
  local id
  id=$(compose ps -q "$1" 2>/dev/null | head -n 1)
  [ -n "$id" ] || return 0
  docker inspect --format '{{.Config.Image}}' "$id" 2>/dev/null || true
}

restart_count() {
  local id
  id=$(compose ps -q agentos 2>/dev/null | head -n 1)
  [ -n "$id" ] || { echo 0; return 0; }
  docker inspect --format '{{.RestartCount}}' "$id" 2>/dev/null || echo 0
}

# The key stays inside the container: curl runs there and reads it from the container's env.
server_get() {
  compose exec -T agentos sh -c \
    "curl -fsS -m 5 -H \"Authorization: Bearer \${AGENTOS_API_KEY:-}\" http://127.0.0.1:4096$1" \
    2>/dev/null
}

# The socket status of each bot from the gateway health answer, one object per line. Empty when
# the server has no Discord bots or is too old to report them. The objects are matched by their
# exact shape, not by the `bots` key: the answer has other lists with that name (token usage per
# bot), and reading one of those rolled back a good release.
bots_json() {
  server_get /api/v1/gateway/health |
    grep -o '{"applicationId":"[^"]*","connected":[a-z]*,"fatalCloseCode":[a-z0-9]*}'
}

# 0 when the list names at least one bot and each one is connected without a fatal close code.
bots_healthy() {
  local bots=$1
  [ -n "$bots" ] || return 1
  case "$bots" in
    *'"connected":false'*) return 1 ;;
  esac
  if printf '%s' "$bots" | grep -q '"fatalCloseCode":[0-9]'; then
    return 1
  fi
  return 0
}

# One line saying what is wrong with the new server, or nothing when every check passes.
check_once() {
  local want=$1 expect_bots=$2 restarts_before=$3 ready bots restarts
  ready=$(server_get /health/ready || true)
  case "$ready" in
    *"\"version\":\"$want\""*) ;;
    *) echo "server does not report version $want (got: ${ready:-no answer})"; return 0 ;;
  esac
  restarts=$(restart_count)
  if [ "$restarts" != "$restarts_before" ]; then
    echo "the container restarted ($restarts_before to $restarts restarts)"
    return 0
  fi
  if [ "$expect_bots" = yes ]; then
    bots=$(bots_json || true)
    if ! bots_healthy "$bots"; then
      echo "not every Discord bot is connected (bots: ${bots:-none reported})"
      return 0
    fi
  fi
}

# Tries the checks until they pass or the time is up. Prints the last problem and returns 1.
check_release() {
  local want=$1 expect_bots=$2 restarts_before=$3 waited=0 problem=""
  while :; do
    problem=$(check_once "$want" "$expect_bots" "$restarts_before")
    [ -z "$problem" ] && return 0
    # A restart will not undo itself: no point waiting for the rest of the time.
    case "$problem" in "the container restarted"*) break ;; esac
    [ "$waited" -ge "$CHECK_TIMEOUT" ] && break
    sleep "$CHECK_INTERVAL"
    waited=$((waited + CHECK_INTERVAL))
  done
  say "check failed after ${waited}s: $problem"
  return 1
}

# Snapshots the databases with the version that is running, so a release that damages them can be
# undone. A server too old to have the command is skipped; a snapshot that fails is reported and
# the deploy goes on.
backup_before() {
  [ -n "$(compose ps -q agentos 2>/dev/null | head -n 1)" ] || return 0
  if ! compose exec -T agentos agentos backup --help >/dev/null 2>&1; then
    say "running version has no backup command, skipping the pre-deploy snapshot"
    return 0
  fi
  say "snapshotting the databases before the deploy"
  if ! compose exec -T agentos agentos backup run --config /workspace/agentos.jsonc; then
    # Stopping here would also stop the release that fixes the snapshot, so the deploy goes on.
    # The scheduled snapshots are still there, and the owner alert reports a backup that keeps
    # failing.
    say "WARNING: the pre-deploy snapshot failed; deploying without a fresh one"
  fi
}

# Runs `agentos smoke` in the running server's container, which posts a ping in the notify channel
# and waits for a second bot to answer it. Prints one word on stdout and the command's own output
# on stderr: pass, fail, notconfigured (exit 2: no notify channel), unsupported (an image from
# before the command existed) or none (no server running).
smoke_state() {
  local rc=0
  [ -n "$(compose ps -q agentos 2>/dev/null | head -n 1)" ] || { echo none; return 0; }
  if ! compose exec -T agentos agentos smoke --help >/dev/null 2>&1; then
    echo unsupported
    return 0
  fi
  compose exec -T agentos agentos smoke --config /workspace/agentos.jsonc >&2 || rc=$?
  case "$rc" in
    0) echo pass ;;
    2) echo notconfigured ;;
    *) echo fail ;;
  esac
}

# Smoke test of the new release. It rolls the release back only when it passed on the previous
# release (`before`, run before the deploy): a bot that could not answer before the deploy (model
# quota used up, notify channel misconfigured) is not this release's fault and a rollback would
# not fix it, the same reason bots are only required to be connected when they were before. With no
# earlier pass (failed, or the old image had no smoke command) a failure is only a warning.
# Returns 1 when the release must be rolled back.
smoke_release() {
  local before=$1 after
  after=$(smoke_state)
  # One slow model answer must not undo a release: a failure is tried once more before it counts.
  if [ "$after" = fail ]; then
    say "smoke test got no answer; trying once more"
    after=$(smoke_state)
  fi
  case "$after" in
    pass) say "smoke test passed: a bot answered in the notify channel" ;;
    notconfigured) say "smoke test not configured (no notify channel), skipping" ;;
    fail)
      if [ "$before" = pass ]; then
        say "smoke test failed after the deploy, and it passed before it"
        return 1
      fi
      say "WARNING: smoke test failed, but it did not pass before the deploy (state: $before), so the release stays"
      ;;
    *) say "the new version has no smoke command, skipping the smoke test" ;;
  esac
}

start() {
  AGENTOS_IMAGE=$1 AGENTOS_WORKER_IMAGE=$2 compose up -d --no-build --remove-orphans \
    --wait --wait-timeout 300 "${SERVICES[@]}"
}

rollback() {
  local prev_image=$1 prev_worker=$2 prev_sha=$3
  if [ -z "$prev_image" ] || [ -z "$prev_worker" ]; then
    say "no previous release to go back to; the failed one stays up"
    return 0
  fi
  say "rolling back to $prev_image"
  compose logs --no-color --tail 40 agentos 2>/dev/null || true
  if [ -n "$prev_sha" ]; then
    git checkout --quiet --detach "$prev_sha"
  fi
  if start "$prev_image" "$prev_worker"; then
    say "rolled back; $prev_image is running again"
  else
    say "the rollback did not come up either; the server needs a person"
  fi
}

main() {
  local tag=${1:?usage: release-deploy.sh <tag> [previous-sha]} prev_sha=${2:-}
  local image="$REGISTRY/agentos:$tag" worker="$REGISTRY/agentos-worker:$tag"
  local prev_image prev_worker expect_bots=no restarts_before smoke_before

  prev_image=$(running_image agentos)
  prev_worker=$(running_image worker)
  # Bots that were already down (Discord outage, revoked token) are not this release's fault and
  # a rollback would not bring them back, so they are only required when they were up before.
  if bots_healthy "$(bots_json || true)"; then
    expect_bots=yes
  fi

  # The smoke test runs against the running (old) release first, to know whether it passed there.
  smoke_before=$(smoke_state)
  case "$smoke_before" in
    unsupported) say "running version has no smoke command, skipping the smoke test before the deploy" ;;
    notconfigured) say "smoke test not configured (no notify channel), skipping the smoke test before the deploy" ;;
    pass) say "smoke test passed on the running release" ;;
    fail) say "WARNING: smoke test fails on the running release" ;;
  esac

  backup_before

  mkdir -p deploy/tunnel
  AGENTOS_IMAGE=$image AGENTOS_WORKER_IMAGE=$worker compose pull "${SERVICES[@]}"
  if ! start "$image" "$worker"; then
    say "the new containers did not become healthy"
    rollback "$prev_image" "$prev_worker" "$prev_sha"
    exit 1
  fi

  # Checked twice with a pause between, so a server that starts and then falls over is caught.
  restarts_before=$(restart_count)
  if ! check_release "${tag#v}" "$expect_bots" "$restarts_before" ||
    ! { sleep "$SETTLE"; check_release "${tag#v}" "$expect_bots" "$restarts_before"; }; then
    rollback "$prev_image" "$prev_worker" "$prev_sha"
    exit 1
  fi
  # Last: the one check that needs a model, so it runs only on a server that passed the others.
  if ! smoke_release "$smoke_before"; then
    rollback "$prev_image" "$prev_worker" "$prev_sha"
    exit 1
  fi
  say "$tag is up: version reported, no restarts, bots checked: $expect_bots"
}

main "$@"
exit 0
