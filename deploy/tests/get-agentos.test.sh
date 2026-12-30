#!/usr/bin/env bash
# Tests install.sh, the installer for people, against releases made here:
#   bash deploy/tests/get-agentos.test.sh

set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) asset=agentos-macos-aarch64.tar.gz ;;
  Linux-x86_64) asset=agentos-linux-x86_64.tar.gz ;;
  *) echo "no release for this machine, skipped"; exit 0 ;;
esac

# release FOLDER VERSION: an agentos that only says its version, packed as release.yml does.
release() {
  mkdir -p "$work/releases/$1" "$work/made"
  printf '#!/bin/sh\necho agentos %s\n' "$2" > "$work/made/agentos"
  chmod 755 "$work/made/agentos"
  tar -czf "$work/releases/$1/$asset" -C "$work/made" agentos
  (cd "$work/releases/$1" && shasum -a 256 "$asset" > "$asset.sha256")
}
release latest/download 2.0.0
release download/v1.0.0 1.0.0
release download/v3.0.0 3.0.0
echo "0000  $asset" > "$work/releases/download/v3.0.0/$asset.sha256"

install() {
  HOME="$work/home" AGENTOS_RELEASES="file://$work/releases" PATH="${path:-/usr/bin:/bin}" \
    sh "$root/install.sh" "$@" 2>&1
}
failures=0
expect() {
  if [[ "$3" != *"$2"* ]]; then
    failures=$((failures + 1))
    printf 'FAIL %s\n  want: %s\n  got:  %s\n' "$1" "$2" "$3"
  fi
}

bin="$work/home/.local/bin"
said=$(install)
expect "first install" "Installed agentos 2.0.0 at $bin/agentos" "$said"
expect "PATH is explained" "not on your PATH" "$said"
said=$(path="$bin:/usr/bin:/bin" install --version 1.0.0)
expect "a version, where agentos is" "Installed agentos 1.0.0 at $bin/agentos" "$said"
said=$(path="$bin:/usr/bin:/bin" install --dir "$work/other place")
expect "another folder" "Installed agentos 2.0.0 at $work/other place/agentos" "$said"
expect "the earlier one is named" "starts $bin/agentos" "$said"

said=$(install --version v3.0.0 && echo installed || true)
expect "a wrong checksum" "does not match its checksum" "$said"
said=$(install --version v9.0.0 && echo installed || true)
expect "no such release" "the download failed" "$said"
said=$(install --what && echo installed || true)
expect "an unknown option" "unknown option --what" "$said"
expect "a failure changes nothing" "agentos 1.0.0" "$("$bin/agentos")"
expect "nothing is left behind" "1" "$(find "$bin" -mindepth 1 | wc -l | tr -d ' ')"

[ "$failures" = 0 ] && echo "install.sh: all passed"
exit "$failures"
