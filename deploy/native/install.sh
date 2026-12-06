#!/usr/bin/env bash
# Installs AgentOS on the VPS as systemd services, with no Docker. Run it with sudo, from the
# repository checkout, once. Running it again is safe: it only brings what it manages up to date.
#
#   sudo deploy/native/install.sh --binary PATH                          fresh install
#   sudo deploy/native/install.sh --migrate-from-docker --binary PATH    move a Compose install over
#   sudo deploy/native/install.sh --rollback-to-docker                   go back to Compose
#
# --binary is the release's agentos binary, or its agentos-linux-x86_64.tar.gz.
# Options:
#   --tunnel-user USER   the user that owns the Mac's SSH tunnel socket (default: the sudo user)
#   --tunnel-socket PATH the socket the Mac's tunnel forwards to (default: the path the Mac script
#                        already uses, /home/USER/agentos/deploy/tunnel/mac-worker.sock)
#   --compose-dir DIR    the Compose directory (default: deploy/ of this checkout)
#   --no-copy-back       with --rollback-to-docker: do not copy the native data into the volumes
#
# What it creates:
#   users agentos (the server, with sudo) and agentos-worker (the coding worker, no sudo)
#   /etc/agentos           root:agentos 750   agentos.jsonc, agentos.env, worker.env (640)
#   /etc/agentos-worker    root:agentos-worker 750   opencode.json (640)
#   /var/lib/agentos       agentos 700        the server's workspace and state
#   /var/lib/agentos-worker agentos-worker 700   the worker's home: clones, worktrees, CLI logins
#   /var/backups/agentos   agentos 700        snapshots
#   /usr/local/bin/agentos, /usr/local/lib/agentos/worker-entrypoint, the identity packages in
#   /usr/local/share/agentos/identities, three systemd units, /etc/sudoers.d/agentos
#
# The Docker volumes are never modified by --migrate-from-docker, so --rollback-to-docker works.

set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
NATIVE=$ROOT/deploy/native
ETC=${AGENTOS_ETC:-/etc/agentos}
ETC_WORKER=${AGENTOS_ETC_WORKER:-/etc/agentos-worker}
DATA=${AGENTOS_DATA:-/var/lib/agentos}
WORKER_HOME=${AGENTOS_WORKER_HOME:-/var/lib/agentos-worker}
BACKUPS=${AGENTOS_BACKUPS:-/var/backups/agentos}
UNITS=${AGENTOS_UNITS:-/etc/systemd/system}
SUDOERS=${AGENTOS_SUDOERS:-/etc/sudoers.d/agentos}
BIN=/usr/local/bin/agentos
READY_URL=http://127.0.0.1:4096/health/ready
# Compose project `agentos`: its volumes are agentos_workspace and agentos_worker-home.
WORKSPACE_VOLUME=${WORKSPACE_VOLUME:-agentos_workspace}
WORKER_VOLUME=${WORKER_VOLUME:-agentos_worker-home}

# Path rewrites applied to the Compose config, one `old|new` per entry, in this order.
REWRITES=(
  "/usr/share/agentos/identities|/usr/local/share/agentos/identities"
  "http://memoryos:8080|http://127.0.0.1:8280"
  # MemoryOS listens on 6366 inside its container since it moved off 8080.
  "http://memoryos:6366|http://127.0.0.1:8280"
  "http://worker:4097|http://127.0.0.1:4097"
  "http://mac-relay:4098|http://127.0.0.1:4098"
  "/workspace|/var/lib/agentos"
)
# Compose-only settings, dropped from the env files.
DROP_KEYS=" AGENTOS_CONFIG_GID AGENTOS_TUNNEL_UID AGENTOS_IMAGE AGENTOS_WORKER_IMAGE AGENTOS_PUBLISH AGENTOS_MEM_LIMIT AGENTOS_WORKER_MEM_LIMIT AGENTOS_LOG_FORMAT "
# Only the worker needs these.
WORKER_ONLY_KEYS=" AGENTOS_WORKER_REPOS AGENTOS_WORKER_DEFAULT_AGENT CLAUDE_CODE_OAUTH_TOKEN "
# Both the server and the worker read these.
BOTH_KEYS=" AGENTOS_WORKER_TOKEN AGENTOS_OPENCODE_GO_API_KEY ANTHROPIC_API_KEY "

say() {
  printf '%s\n' "install: $*"
}

die() {
  printf '%s\n' "install: $*" >&2
  exit 1
}

# ---------------------------------------------------------------------------------------------
# Config and env conversion. These read and write files only, so the tests run them anywhere.
# Nothing here prints a value from the env file, only key names.
# ---------------------------------------------------------------------------------------------

# Escapes the characters that mean something to sed in a pattern.
sed_escape() {
  local text=$1
  text=${text//\\/\\\\}
  text=${text//./\\.}
  text=${text//\[/\\[}
  text=${text//\*/\\*}
  text=${text//^/\\^}
  text=${text//\$/\\\$}
  text=${text//#/\\#}
  printf '%s' "$text"
}

# rewrite_config <in> <out>: applies REWRITES, and adds backup.directory when the file has no
# backup block and starts with a line holding only `{`.
rewrite_config() {
  local in=$1 out=$2 rule old new
  cp "$in" "$out"
  for rule in "${REWRITES[@]}"; do
    old=${rule%%|*}
    new=${rule#*|}
    sed -e "s#$(sed_escape "$old")#$new#g" "$out" > "$out.tmp"
    mv "$out.tmp" "$out"
  done
  if ! grep -q '"backup"' "$out"; then
    if grep -q '^{[[:space:]]*$' "$out"; then
      awk -v dir="$BACKUPS" 'done == 0 && /^\{[ \t]*$/ { print; printf "  \"backup\": { \"directory\": \"%s\" },\n", dir; done = 1; next } { print }' \
        "$out" > "$out.tmp"
      mv "$out.tmp" "$out"
      say "added backup.directory $BACKUPS to the config"
    else
      say "WARNING: no backup block and no line holding only { in the config: set backup.directory to $BACKUPS yourself"
    fi
  fi
}

# print_rewrites <in>: what rewrite_config changes, as counts, and the changed lines with any line
# that looks like it holds a secret hidden. Prints no secret value.
print_rewrites() {
  local in=$1 rule old new count
  say "path rewrites in the config:"
  for rule in "${REWRITES[@]}"; do
    old=${rule%%|*}
    new=${rule#*|}
    count=$(grep -cF -- "$old" "$in" || true)
    [ "$count" -gt 0 ] || continue
    printf '  %s => %s (%s lines)\n' "$old" "$new" "$count"
    grep -nF -- "$old" "$in" | while IFS= read -r line; do
      if printf '%s' "$line" | grep -qiE 'token|secret|key|password|authorization'; then
        printf '    %s: (line hidden: it looks like a secret)\n' "${line%%:*}"
      else
        printf '    - %s\n' "$line"
      fi
    done
  done
}

# env_key <line>: the variable name of an env line, or nothing for a comment or blank line.
env_key() {
  local line=${1#export } key
  case "$line" in
    '' | '#'*) return 0 ;;
    *=*)
      key=${line%%=*}
      printf '%s' "${key//[[:space:]]/}"
      ;;
  esac
}

# split_env <in> <server out> <worker out>: sorts the Compose env file into the server's and the
# worker's. Prints key names only.
split_env() {
  local in=$1 server=$2 worker=$3 line key server_keys="" worker_keys="" dropped=""
  : > "$server"
  : > "$worker"
  while IFS= read -r line || [ -n "$line" ]; do
    line=${line#export }
    key=$(env_key "$line")
    [ -n "$key" ] || continue
    if [[ $DROP_KEYS == *" $key "* ]]; then
      dropped="$dropped $key"
    elif [[ $WORKER_ONLY_KEYS == *" $key "* ]]; then
      printf '%s\n' "$line" >> "$worker"
      worker_keys="$worker_keys $key"
    elif [[ $BOTH_KEYS == *" $key "* ]]; then
      printf '%s\n' "$line" >> "$server"
      printf '%s\n' "$line" >> "$worker"
      server_keys="$server_keys $key"
      worker_keys="$worker_keys $key"
    else
      printf '%s\n' "$line" >> "$server"
      server_keys="$server_keys $key"
    fi
  done < "$in"
  say "agentos.env keys:${server_keys:- (none)}"
  say "worker.env keys:${worker_keys:- (none)}"
  say "left out (Docker only):${dropped:- (none)}"
}

# fix_worker_repos <worker env>: the repository sources point at paths inside the worker
# container; they become this checkout's .git. Adds the default when the file has none.
fix_worker_repos() {
  local file=$1 old new
  old=/srv/agentos.git
  new=$ROOT/.git
  if grep -q '^AGENTOS_WORKER_REPOS=' "$file"; then
    sed -e "s#$(sed_escape "$old")#$new#g" "$file" > "$file.tmp"
    mv "$file.tmp" "$file"
  else
    printf 'AGENTOS_WORKER_REPOS=agentos=%s\n' "$new" >> "$file"
  fi
  grep -q '^AGENTOS_WORKER_DEFAULT_AGENT=' "$file" || printf 'AGENTOS_WORKER_DEFAULT_AGENT=opencode\n' >> "$file"
}

# env_value <file> <key>: the value of a key, without surrounding quotes.
env_value() {
  local value
  value=$(grep -m1 "^$2=" "$1" | cut -d= -f2-) || true
  value=${value#\"}
  value=${value%\"}
  value=${value#\'}
  value=${value%\'}
  printf '%s' "$value"
}

# ---------------------------------------------------------------------------------------------
# Host setup
# ---------------------------------------------------------------------------------------------

require_root() {
  [ "$(id -u)" -eq 0 ] || die "run this with sudo"
}

need_packages() {
  local missing=()
  command -v socat > /dev/null || missing+=(socat)
  command -v git > /dev/null || missing+=(git)
  command -v setfacl > /dev/null || missing+=(acl)
  command -v curl > /dev/null || missing+=(curl)
  if [ "${#missing[@]}" -gt 0 ]; then
    say "installing ${missing[*]}"
    apt-get install -y --no-install-recommends "${missing[@]}"
  fi
}

create_user() {
  local name=$1
  getent group "$name" > /dev/null || groupadd --system "$name"
  if ! getent passwd "$name" > /dev/null; then
    # No password: nobody logs in as this user, the owner uses `sudo -iu`.
    useradd --system --gid "$name" --home-dir "$2" --create-home --shell /bin/bash "$name"
  fi
}

create_layout() {
  create_user agentos "$DATA"
  create_user agentos-worker "$WORKER_HOME"
  install -d -m 0750 -o root -g agentos "$ETC"
  install -d -m 0750 -o root -g agentos-worker "$ETC_WORKER"
  install -d -m 0700 -o agentos -g agentos "$DATA"
  install -d -m 0700 -o agentos-worker -g agentos-worker "$WORKER_HOME"
  install -d -m 0700 -o agentos -g agentos "$BACKUPS"
  install -d -m 0755 -o root -g root /usr/local/lib/agentos /usr/local/share/agentos
  # The config file is read from the workspace, the real one lives in /etc/agentos.
  ln -sfn "$ETC/agentos.jsonc" "$DATA/agentos.jsonc"
  chown -h agentos:agentos "$DATA/agentos.jsonc"
}

# prepare_binary <path>: prints the path of an agentos binary that runs, from a binary or a tarball.
prepare_binary() {
  local src=$1 tmp
  [ -f "$src" ] || die "--binary $src does not exist"
  case "$src" in
    *.tar.gz | *.tgz)
      tmp=$(mktemp -d)
      tar -xzf "$src" -C "$tmp" agentos
      src=$tmp/agentos
      ;;
  esac
  chmod 0755 "$src"
  "$src" --version > /dev/null || die "$src does not run on this host"
  printf '%s' "$src"
}

install_binary() {
  local src=$1
  if [ -x "$BIN" ] && ! cmp -s "$src" "$BIN"; then
    cp -p "$BIN" "$BIN.previous"
  fi
  install -m 0755 -o root -g root "$src" "$BIN"
  say "installed $("$BIN" --version)"
}

install_files() {
  install -m 0755 -o root -g root "$NATIVE/worker-entrypoint.sh" /usr/local/lib/agentos/worker-entrypoint
  install -m 0640 -o root -g agentos-worker "$ROOT/deploy/worker/opencode.json" "$ETC_WORKER/opencode.json"
  # The identity packages the config names (`identity.package`).
  rm -rf /usr/local/share/agentos/identities
  cp -a "$ROOT/identities" /usr/local/share/agentos/identities
  chown -R root:root /usr/local/share/agentos/identities
  for example in agentos.jsonc agentos.env worker.env; do
    install -m 0640 -o root -g agentos "$NATIVE/$example.example" "$ETC/$example.example"
  done
  # Checked first: a broken sudoers file locks everyone out of sudo.
  visudo -cf "$NATIVE/agentos.sudoers" > /dev/null || die "agentos.sudoers is not valid"
  install -m 0440 -o root -g root "$NATIVE/agentos.sudoers" "$SUDOERS"
}

install_units() {
  local user=$1 socket=$2 unit
  install -m 0644 "$NATIVE/agentos.service" "$UNITS/agentos.service"
  install -m 0644 "$NATIVE/agentos-worker.service" "$UNITS/agentos-worker.service"
  if [ -n "$user" ] && command -v socat > /dev/null; then
    unit=$(< "$NATIVE/agentos-mac-relay.service")
    unit=${unit//@TUNNEL_USER@/$user}
    unit=${unit//@TUNNEL_SOCKET@/$socket}
    printf '%s\n' "$unit" > "$UNITS/agentos-mac-relay.service"
    chmod 0644 "$UNITS/agentos-mac-relay.service"
  else
    say "no tunnel user or no socat: the Mac relay unit is not installed"
  fi
  systemctl daemon-reload
}

service_names() {
  local names=(agentos agentos-worker)
  [ -f "$UNITS/agentos-mac-relay.service" ] && names+=(agentos-mac-relay)
  printf '%s\n' "${names[@]}"
}

# The worker user must read a repository source that is a path on this host. Home directories are
# 750 on Ubuntu, so it also needs to pass through the directories above it.
allow_worker_to_read_sources() {
  local env=$1 entry src dir
  command -v setfacl > /dev/null || { say "WARNING: no setfacl; make the worker's repository sources readable yourself"; return 0; }
  # shellcheck disable=SC2046 # the repository list is split on spaces on purpose
  for entry in $(env_value "$env" AGENTOS_WORKER_REPOS); do
    src=${entry#*=}
    case "$src" in /*) ;; *) continue ;; esac
    [ -e "$src" ] || continue
    setfacl -R -m u:agentos-worker:rX "$src"
    dir=$(dirname "$src")
    while [ "$dir" != / ] && [ "$dir" != . ]; do
      setfacl -m u:agentos-worker:x "$dir"
      dir=$(dirname "$dir")
    done
    say "agentos-worker may read $src"
  done
}

wait_ready() {
  local key tries=0
  key=$(env_value "$ETC/agentos.env" AGENTOS_API_KEY)
  while [ "$tries" -lt 60 ]; do
    if printf 'header = "Authorization: Bearer %s"\n' "$key" |
      curl -fsS -m 5 -K - -o /dev/null "$READY_URL" 2> /dev/null; then
      say "the server answers on $READY_URL"
      return 0
    fi
    sleep 2
    tries=$((tries + 1))
  done
  return 1
}

# ---------------------------------------------------------------------------------------------
# Modes
# ---------------------------------------------------------------------------------------------

compose() {
  docker compose -f "$COMPOSE_DIR/docker-compose.yml" "$@"
}

volume_path() {
  docker volume inspect --format '{{.Mountpoint}}' "$1" 2> /dev/null || true
}

# copy_tree <from> <to> [tar --exclude pattern...]: copies with owners and modes, keeps the source.
copy_tree() {
  local from=$1 to=$2
  shift 2
  mkdir -p "$to"
  tar -C "$from" -cf - "$@" . | tar -C "$to" -xpf -
}

migrate_data() {
  local workspace worker
  workspace=$(volume_path "$WORKSPACE_VOLUME")
  worker=$(volume_path "$WORKER_VOLUME")
  [ -d "$workspace" ] || die "volume $WORKSPACE_VOLUME not found; set WORKSPACE_VOLUME"
  # The config file is bind-mounted over an empty placeholder in the volume: leave it out. The
  # snapshots go to the backup directory the converted config names.
  copy_tree "$workspace" "$DATA" --exclude=./agentos.jsonc --exclude=./.agentos/backups
  if [ -d "$workspace/.agentos/backups" ]; then
    copy_tree "$workspace/.agentos/backups" "$BACKUPS"
  fi
  chown -R agentos:agentos "$DATA" "$BACKUPS"
  ln -sfn "$ETC/agentos.jsonc" "$DATA/agentos.jsonc"
  chown -h agentos:agentos "$DATA/agentos.jsonc"
  say "copied the workspace volume to $DATA and the snapshots to $BACKUPS"
  if [ -d "$worker" ]; then
    copy_tree "$worker" "$WORKER_HOME"
    chown -R agentos-worker:agentos-worker "$WORKER_HOME"
    say "copied the worker volume to $WORKER_HOME (job records and worktrees from Docker keep their old paths and are not usable)"
  fi
}

# Local repository sources in the copied clones: their origin pointed at a path inside the
# container.
repoint_worker_clones() {
  local env=$1 entry name src
  # shellcheck disable=SC2046 # the repository list is split on spaces on purpose
  for entry in $(env_value "$env" AGENTOS_WORKER_REPOS); do
    name=${entry%%=*}
    src=${entry#*=}
    [ -d "$WORKER_HOME/repos/$name/.git" ] || continue
    runuser -u agentos-worker -- git -C "$WORKER_HOME/repos/$name" remote set-url origin "$src" 2> /dev/null ||
      say "WARNING: could not repoint origin of $name to $src"
  done
}

migrate_from_docker() {
  local binary=$1 user=$2 socket=$3 new_dir
  [ -f "$COMPOSE_DIR/docker-compose.yml" ] || die "no docker-compose.yml in $COMPOSE_DIR"
  [ -f "$COMPOSE_DIR/.env" ] || die "no .env in $COMPOSE_DIR"
  [ -f "$COMPOSE_DIR/agentos.jsonc" ] || die "no agentos.jsonc in $COMPOSE_DIR"
  command -v docker > /dev/null || die "docker is not installed"

  # Everything that can fail without touching the running server comes first.
  need_packages
  binary=$(prepare_binary "$binary")
  new_dir=$(mktemp -d)
  rewrite_config "$COMPOSE_DIR/agentos.jsonc" "$new_dir/agentos.jsonc"
  print_rewrites "$COMPOSE_DIR/agentos.jsonc"
  split_env "$COMPOSE_DIR/.env" "$new_dir/agentos.env" "$new_dir/worker.env"
  fix_worker_repos "$new_dir/worker.env"
  create_layout
  install_binary "$binary"
  install_files
  install_units "$user" "$socket"

  say "stopping the Docker services (the downtime starts here)"
  compose stop agentos worker mac-relay
  migrate_data
  install -m 0640 -o root -g agentos "$new_dir/agentos.jsonc" "$ETC/agentos.jsonc"
  install -m 0640 -o root -g agentos "$new_dir/agentos.env" "$ETC/agentos.env"
  install -m 0640 -o root -g agentos "$new_dir/worker.env" "$ETC/worker.env"
  rm -rf "$new_dir"
  allow_worker_to_read_sources "$ETC/worker.env"
  repoint_worker_clones "$ETC/worker.env"

  mkdir -p "$(dirname "$socket")"
  start_services
  if ! wait_ready; then
    say "the server did not become ready; going back to Docker"
    journalctl -u agentos -n 30 --no-pager || true
    rollback_to_docker no
    exit 1
  fi
  say "done: the services run natively. Docker volumes are untouched."
  say "next: install and log in opencode and Claude Code as agentos-worker (docs/guides/vps-deployment.md)"
}

start_services() {
  local name
  for name in $(service_names); do
    systemctl enable "$name" > /dev/null
    systemctl restart "$name"
  done
}

# rollback_to_docker <copy back: yes|no>: stops the native services and starts the stopped
# containers again. With copy-back the data written natively goes back into the volumes first.
rollback_to_docker() {
  local copy_back=$1 name workspace worker
  [ -f "$COMPOSE_DIR/docker-compose.yml" ] || die "no docker-compose.yml in $COMPOSE_DIR"
  for name in agentos agentos-worker agentos-mac-relay; do
    systemctl disable --now "$name" 2> /dev/null || true
  done
  if [ "$copy_back" = yes ]; then
    workspace=$(volume_path "$WORKSPACE_VOLUME")
    worker=$(volume_path "$WORKER_VOLUME")
    if [ -d "$workspace" ]; then
      copy_tree "$DATA" "$workspace" --exclude=./agentos.jsonc
      chown -R 10001:10001 "$workspace"
      say "copied $DATA back into the $WORKSPACE_VOLUME volume"
    fi
    if [ -d "$worker" ]; then
      copy_tree "$WORKER_HOME" "$worker"
      chown -R 10001:10001 "$worker"
      say "copied $WORKER_HOME back into the $WORKER_VOLUME volume"
    fi
  fi
  # The containers were only stopped, so they start with the images they had.
  compose start agentos worker mac-relay ||
    die "the containers are gone; deploy a release with deploy/release-deploy.sh <tag>"
  say "Docker is running again. The native files in $ETC, $DATA and $WORKER_HOME are left in place."
}

fresh_install() {
  local binary=$1 user=$2 socket=$3
  need_packages
  binary=$(prepare_binary "$binary")
  create_layout
  install_binary "$binary"
  install_files
  install_units "$user" "$socket"
  if [ -f "$ETC/agentos.jsonc" ] && [ -f "$ETC/agentos.env" ] && [ -f "$ETC/worker.env" ]; then
    start_services
    wait_ready || die "the server did not become ready: journalctl -u agentos"
  else
    say "installed. Create $ETC/agentos.jsonc, agentos.env and worker.env from the .example files"
    say "next: sudo systemctl enable --now agentos agentos-worker"
  fi
}

main() {
  local mode=install binary="" user=${SUDO_USER:-} socket="" copy_back=yes
  COMPOSE_DIR=$ROOT/deploy
  while [ $# -gt 0 ]; do
    case "$1" in
      --migrate-from-docker) mode=migrate ;;
      --rollback-to-docker) mode=rollback ;;
      --binary) binary=${2:?--binary needs a path}; shift ;;
      --tunnel-user) user=${2:?--tunnel-user needs a name}; shift ;;
      --tunnel-socket) socket=${2:?--tunnel-socket needs a path}; shift ;;
      --compose-dir) COMPOSE_DIR=${2:?--compose-dir needs a path}; shift ;;
      --no-copy-back) copy_back=no ;;
      -h | --help) sed -n '2,/^$/p' "${BASH_SOURCE[0]}" | cut -c3-; exit 0 ;;
      *) die "unknown option $1 (see --help)" ;;
    esac
    shift
  done
  [ "$user" = root ] && user=""
  [ -z "$socket" ] && [ -n "$user" ] && socket=/home/$user/agentos/deploy/tunnel/mac-worker.sock
  require_root
  case "$mode" in
    install)
      [ -n "$binary" ] || die "--binary is required"
      fresh_install "$binary" "$user" "$socket"
      ;;
    migrate)
      [ -n "$binary" ] || die "--binary is required"
      migrate_from_docker "$binary" "$user" "$socket"
      ;;
    rollback) rollback_to_docker "$copy_back" ;;
  esac
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
