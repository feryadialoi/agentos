#!/bin/sh
# Regenerate the JSON Schema for agentos.jsonc into docs/schema/.
# Run from the repository root after changing config.rs.
set -eu

mkdir -p docs/schema
cargo run -q -p agentos --example generate-config-schema > docs/schema/agentos.schema.json.tmp
mv docs/schema/agentos.schema.json.tmp docs/schema/agentos.schema.json
echo "wrote docs/schema/agentos.schema.json"
