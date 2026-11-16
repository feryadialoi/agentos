#!/usr/bin/env bash
# The checks a release must pass after it starts, shared by release-deploy.sh (Docker) and
# release-deploy-native.sh (systemd). Source it, do not run it.
#
# The script that sources it defines three functions that know how to reach the server:
#
#   server_get <path>    the body of an authenticated GET on the server's API, or a failure
#   restart_count        how many times the server restarted since the deploy started
#   smoke_state          one word: pass, fail, notconfigured, unsupported or none
#
# and sets CHECK_TIMEOUT and CHECK_INTERVAL (seconds). Everything else lives here.

say() {
  printf '%s\n' "deploy: $*"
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
    echo "the server restarted ($restarts_before to $restarts restarts)"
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
    case "$problem" in "the server restarted"*) break ;; esac
    [ "$waited" -ge "$CHECK_TIMEOUT" ] && break
    sleep "$CHECK_INTERVAL"
    waited=$((waited + CHECK_INTERVAL))
  done
  say "check failed after ${waited}s: $problem"
  return 1
}

# Smoke test of the new release. It rolls the release back only when it passed on the previous
# release (`before`, run before the deploy): a bot that could not answer before the deploy (model
# quota used up, notify channel misconfigured) is not this release's fault and a rollback would
# not fix it, the same reason bots are only required to be connected when they were before. With no
# earlier pass (failed, or the old release had no smoke command) a failure is only a warning.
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

# Says what the smoke test did on the release that is running before the deploy.
report_smoke_before() {
  case "$1" in
    unsupported) say "running version has no smoke command, skipping the smoke test before the deploy" ;;
    notconfigured) say "smoke test not configured (no notify channel), skipping the smoke test before the deploy" ;;
    pass) say "smoke test passed on the running release" ;;
    fail) say "WARNING: smoke test fails on the running release" ;;
  esac
}
