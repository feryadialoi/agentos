#!/bin/sh
# Release helper: verify the tree, tag, let CI build binaries.
# Usage: ./scripts/release.sh v0.1.0
set -eu

tag="${1:-}"
if [ -z "$tag" ]; then
    echo "usage: $0 vX.Y.Z" >&2
    exit 1
fi

case "$tag" in
    v[0-9]*.[0-9]*.[0-9]*) ;;
    *) echo "tag must look like vX.Y.Z" >&2; exit 1 ;;
esac

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

git tag -a "$tag" -m "AgentOS $tag"
git push origin "$tag"
echo "pushed $tag; the release workflow builds and uploads binaries."
