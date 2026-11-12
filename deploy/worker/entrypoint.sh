#!/bin/bash
# Starts `agentos worker` in the worker container.
#
# AGENTOS_WORKER_REPOS lists repositories as `name=source` pairs separated by spaces, where the
# source is a git URL or a path mounted into the container. Each is cloned once into
# ~/repos/<name> (the home directory is a volume) and fetched before every job.
set -euo pipefail

home=/home/agentos
mkdir -p "$home/repos" "$home/worker"
# Mounted sources belong to the host user, not this container's uid.
git config --global --get-all safe.directory | grep -qx '\*' \
    || git config --global --add safe.directory '*'

args=()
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

exec agentos worker \
    --listen 0.0.0.0:4097 \
    --data-dir "$home/worker" \
    --fetch \
    --default-agent "${AGENTOS_WORKER_DEFAULT_AGENT:-opencode}" \
    "${args[@]}" "$@"
