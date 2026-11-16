#!/bin/bash
# Starts `agentos worker` for the agentos-worker service. Installed to
# /usr/local/lib/agentos/worker-entrypoint by install.sh. The native counterpart of
# deploy/worker/entrypoint.sh, with the same flags.
#
# AGENTOS_WORKER_REPOS lists repositories as `name=source` pairs separated by spaces, where the
# source is a git URL or a path on this host. Each is cloned once into ~/repos/<name> and fetched
# before every job. A source that cannot be cloned is skipped, so one bad entry does not keep the
# worker down.
set -euo pipefail

home=${HOME:?HOME is not set}
mkdir -p "$home/repos" "$home/worker"
# Local sources belong to another user (the deploy user's checkout).
git config --global --get-all safe.directory | grep -qx '\*' \
    || git config --global --add safe.directory '*'

args=()
# shellcheck disable=SC2086 # the repository list is split on spaces on purpose
for entry in ${AGENTOS_WORKER_REPOS:-}; do
    name=${entry%%=*}
    url=${entry#*=}
    dir="$home/repos/$name"
    if [ ! -d "$dir/.git" ]; then
        if ! git clone --quiet "$url" "$dir"; then
            echo "clone of $name failed; it is not offered to jobs" >&2
            rm -rf "$dir"
            continue
        fi
    fi
    args+=(--repo "$name=$dir")
done

exec /usr/local/bin/agentos worker \
    --listen 127.0.0.1:4097 \
    --data-dir "$home/worker" \
    --fetch \
    --default-agent "${AGENTOS_WORKER_DEFAULT_AGENT:-opencode}" \
    "${args[@]}" "$@"
