#!/usr/bin/env bash
# Deploys one release on a VPS that runs AgentOS as systemd services (deploy/native/install.sh),
# checks that it really works, and puts the previous binary back when it does not. Called by
# .github/workflows/release.yml from the checkout root, once /etc/agentos/agentos.jsonc exists:
#
#   deploy/release-deploy-native.sh <tag>
#
# GH_TOKEN is a short-lived token of the workflow run, used to download the release (the repository
# is private). Root is needed to install the binary and restart the units: the script uses `sudo -n`
# when it is not root, so the deploy user needs passwordless sudo.
#
# Steps: download agentos-linux-x86_64.tar.gz and its .sha256, verify the checksum and that the
# binary reports the released version, snapshot the databases with the running version, keep the
# current binary as agentos.previous, install the new one, restart agentos and agentos-worker, then
# check the new server: it reports the released version, it did not restart (systemctl NRestarts),
# every Discord bot that was connected before is connected again, and a bot answers a ping in the
# notify channel (`agentos smoke`). A failed check, or a smoke test that fails after passing on the
# previous release, puts agentos.previous back and exits with 1.
#
# The checks are in release-checks.sh, shared with the Docker script.
#
# Everything runs inside main(), so bash has read the whole file before the checkout can change it.

set -euo pipefail

REPO=${GITHUB_REPOSITORY:-feryadialoi/agentos}
GITHUB_API=${GITHUB_API_URL:-https://api.github.com}
ASSET=${ASSET:-agentos-linux-x86_64.tar.gz}
BIN=${BIN:-/usr/local/bin/agentos}
ETC=${AGENTOS_ETC:-/etc/agentos}
# The server's working directory: its workspace and state, and where agentos.jsonc is read from.
DATA=${AGENTOS_DATA:-/var/lib/agentos}
SERVER_URL=${AGENTOS_URL:-http://127.0.0.1:4096}
IDENTITIES=${IDENTITIES_DIR:-/usr/local/share/agentos/identities}
CHECK_TIMEOUT=${CHECK_TIMEOUT:-180}
CHECK_INTERVAL=${CHECK_INTERVAL:-5}
# Pause between the first passing check and the confirming one.
SETTLE=${SETTLE:-30}
UNITS=(agentos agentos-worker)

# shellcheck source=release-checks.sh
. "$(dirname "${BASH_SOURCE[0]}")/release-checks.sh"

# Runs a command as root: directly when this is root, else through sudo. SUDO can be set to an
# empty string to run everything as the current user (the tests do).
as_root() {
  if [ -z "${SUDO+x}" ]; then
    if [ "$(id -u)" -eq 0 ]; then SUDO=""; else SUDO="sudo -n"; fi
  fi
  if [ -n "$SUDO" ]; then
    # shellcheck disable=SC2086 # SUDO is a command and its options
    $SUDO "$@"
  else
    "$@"
  fi
}

API_KEY=""

# The key goes to curl on stdin, so it is never on a command line.
# shellcheck disable=SC2329 # called by release-checks.sh
server_get() {
  printf 'header = "Authorization: Bearer %s"\n' "$API_KEY" |
    curl -fsS -m 5 -K - "$SERVER_URL$1" 2> /dev/null
}

# shellcheck disable=SC2329 # called by release-checks.sh
restart_count() {
  as_root systemctl show -p NRestarts --value agentos 2> /dev/null || echo 0
}

# Runs `agentos` as the service user, in the server's directory and with the service's
# environment, through a transient unit, so a snapshot or a smoke test sees what the server sees.
# `--config` is not passed: it would make /etc/agentos the workspace. The server reads
# agentos.jsonc from its working directory, which links to the real file.
as_service() {
  as_root systemd-run --quiet --wait --pipe --collect \
    -p User=agentos -p Group=agentos \
    -p "WorkingDirectory=$DATA" -p "EnvironmentFile=$ETC/agentos.env" \
    "$BIN" "$@"
}

# Snapshots the databases with the version that is running. Same rules as the Docker script: an
# old version without the command is skipped, a failed snapshot is reported and the deploy goes on.
backup_before() {
  [ -x "$BIN" ] || return 0
  as_root systemctl is-active --quiet agentos 2> /dev/null || return 0
  if ! "$BIN" backup --help > /dev/null 2>&1; then
    say "running version has no backup command, skipping the pre-deploy snapshot"
    return 0
  fi
  say "snapshotting the databases before the deploy"
  if ! as_service backup run; then
    say "WARNING: the pre-deploy snapshot failed; deploying without a fresh one"
  fi
}

# One word: pass, fail, notconfigured (exit 2), unsupported (a binary without the command) or none
# (the server is not running). The command's own output goes to stderr.
# shellcheck disable=SC2329 # also called by release-checks.sh
smoke_state() {
  local rc=0
  [ -x "$BIN" ] || { echo none; return 0; }
  as_root systemctl is-active --quiet agentos 2> /dev/null || { echo none; return 0; }
  if ! "$BIN" smoke --help > /dev/null 2>&1; then
    echo unsupported
    return 0
  fi
  as_service smoke >&2 || rc=$?
  case "$rc" in
    0) echo pass ;;
    2) echo notconfigured ;;
    *) echo fail ;;
  esac
}

# The id of a release asset from the release's JSON: GitHub prints each asset's API url (ending in
# its id) before its name.
asset_id() {
  printf '%s\n' "$1" | awk -v want="$2" '
    /"url": *"[^"]*\/releases\/assets\/[0-9]+"/ {
      id = $0
      sub(/.*\/releases\/assets\//, "", id)
      sub(/".*/, "", id)
    }
    $0 ~ "\"name\": *\"" want "\"" { print id; exit }
  '
}

github_get() {
  printf 'header = "Authorization: Bearer %s"\n' "${GH_TOKEN:?GH_TOKEN is not set}" |
    curl -fsSL --retry 3 --retry-delay 2 -K - "$@"
}

download_asset() {
  local release=$1 name=$2 dest=$3 id
  id=$(asset_id "$release" "$name")
  [ -n "$id" ] || { say "the release has no asset $name"; return 1; }
  github_get -H "Accept: application/octet-stream" -o "$dest" "$GITHUB_API/repos/$REPO/releases/assets/$id"
}

verify_checksum() {
  local dir=$1 file=$2
  if command -v sha256sum > /dev/null; then
    (cd "$dir" && sha256sum -c "$file.sha256" > /dev/null)
  else
    (cd "$dir" && shasum -a 256 -c "$file.sha256" > /dev/null)
  fi
}

# Downloads and checks the release binary into $1. Nothing on the server changes here, so a failure
# is a failed deploy with the old release untouched.
fetch_release() {
  local dir=$1 tag=$2 release reported
  release=$(github_get -H "Accept: application/vnd.github+json" "$GITHUB_API/repos/$REPO/releases/tags/$tag") ||
    { say "could not read the release $tag"; return 1; }
  download_asset "$release" "$ASSET" "$dir/$ASSET" || return 1
  download_asset "$release" "$ASSET.sha256" "$dir/$ASSET.sha256" || return 1
  if ! verify_checksum "$dir" "$ASSET"; then
    say "the checksum of $ASSET does not match"
    return 1
  fi
  tar -xzf "$dir/$ASSET" -C "$dir" agentos
  chmod 0755 "$dir/agentos"
  reported=$("$dir/agentos" --version 2>&1) || { say "the downloaded binary does not run on this host"; return 1; }
  case "$reported" in
    *"${tag#v}"*) ;;
    *) say "the downloaded binary reports \"$reported\", not ${tag#v}"; return 1 ;;
  esac
}

install_identities() {
  local src
  src=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/identities
  [ -d "$src" ] || return 0
  as_root rm -rf "$IDENTITIES"
  as_root mkdir -p "$(dirname "$IDENTITIES")"
  as_root cp -a "$src" "$IDENTITIES"
}

restart_units() {
  as_root systemctl restart "${UNITS[@]}"
}

units_active() {
  local unit
  for unit in "${UNITS[@]}"; do
    as_root systemctl is-active --quiet "$unit" || { say "$unit is not running"; return 1; }
  done
}

rollback() {
  if [ ! -x "$BIN.previous" ]; then
    say "no previous binary to go back to; the failed release stays up"
    return 0
  fi
  say "rolling back to the previous binary"
  as_root journalctl -u agentos -n 40 --no-pager 2> /dev/null || true
  as_root cp -p "$BIN.previous" "$BIN.rollback"
  as_root mv -f "$BIN.rollback" "$BIN"
  if restart_units && units_active; then
    say "rolled back; $("$BIN" --version 2> /dev/null || echo the previous binary) is running again"
  else
    say "the rollback did not come up either; the server needs a person"
  fi
}

main() {
  local tag=${1:?usage: release-deploy-native.sh <tag>}
  local expect_bots=no restarts_before smoke_before work

  work=$(mktemp -d)
  trap 'rm -rf "${work:-}"' EXIT
  fetch_release "$work" "$tag" || exit 1

  API_KEY=$(as_root cat "$ETC/agentos.env" 2> /dev/null | grep -m1 '^AGENTOS_API_KEY=' | cut -d= -f2- || true)
  API_KEY=${API_KEY#\"}
  API_KEY=${API_KEY%\"}

  # Bots that were already down are not this release's fault, so they are only required when they
  # were up before.
  if bots_healthy "$(bots_json || true)"; then
    expect_bots=yes
  fi
  smoke_before=$(smoke_state)
  report_smoke_before "$smoke_before"
  backup_before

  if [ -x "$BIN" ]; then
    as_root cp -p "$BIN" "$BIN.previous"
  fi
  as_root install -m 0755 "$work/agentos" "$BIN.new"
  as_root mv -f "$BIN.new" "$BIN"
  install_identities
  say "installed $("$BIN" --version)"

  if ! restart_units; then
    say "the units did not restart"
    rollback
    exit 1
  fi

  # Checked twice with a pause between, so a server that starts and then falls over is caught.
  restarts_before=$(restart_count)
  if ! check_release "${tag#v}" "$expect_bots" "$restarts_before" ||
    ! { sleep "$SETTLE"; check_release "${tag#v}" "$expect_bots" "$restarts_before"; } ||
    ! units_active; then
    rollback
    exit 1
  fi
  # Last: the one check that needs a model, so it runs only on a server that passed the others.
  if ! smoke_release "$smoke_before"; then
    rollback
    exit 1
  fi
  say "$tag is up: version reported, no restarts, bots checked: $expect_bots"
}

main "$@"
exit 0
