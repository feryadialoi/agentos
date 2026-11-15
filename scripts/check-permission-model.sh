#!/usr/bin/env bash
# Model checks the permission flow (docs/verification/permission_flow.tla)
# with TLC, once per configuration. Not part of CI.
#
# Needs Java 11 or later and tla2tools.jar from
# https://github.com/tlaplus/tlaplus/releases, given by path:
#
#   TLA2TOOLS=/path/to/tla2tools.jar scripts/check-permission-model.sh [config ...]
#
# With no arguments it runs every configuration. permission_flow.cfg
# reports a violation on the code as it is (see docs/verification/README.md),
# so this script reports each result and does not stop at the first one.
set -u

jar="${TLA2TOOLS:?set TLA2TOOLS to the path of tla2tools.jar}"
here="$(cd "$(dirname "$0")/../docs/verification" && pwd)"
configs=("$@")
if [ ${#configs[@]} -eq 0 ]; then
  configs=(permission_flow permission_flow_without_grant_race permission_flow_no_residual_race)
fi

meta="$(mktemp -d)"
trap 'rm -rf "$meta"' EXIT

cd "$here" || exit 1
for config in "${configs[@]}"; do
  echo "== ${config}.cfg"
  java -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers auto \
    -metadir "$meta/$config" -config "$config.cfg" permission_flow.tla \
    | grep -E '^Error|violated|No error|states generated|depth of|Finished in'
done
rm -f permission_flow_TTrace_*
