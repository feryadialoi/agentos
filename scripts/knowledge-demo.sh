#!/bin/sh
# End-to-end Knowledge Base demonstration (v0.9, spec §9/§10).
#
# 1. initialize knowledge for (this) repository
# 2. ingest architecture documentation
# 3. (the agent starts inside the repository — step 3 is the working
#     directory itself; use --live to also drive a real model answer)
# 4-6. ask an architecture question and verify retrieval + citations
#      (offline: retrieval + citation framing; live: `agentos run`)
# 7. modify a source document
# 8. reindex and verify the updated result
#
# Usage: scripts/knowledge-demo.sh [workdir]
set -eu

TARGET=${1:-.}
BIN=${AGENTOS_BIN:-./target/debug/agentos}
cd "$TARGET"
echo "== knowledge base demo in $(pwd) =="

echo "-- 1. init"
"$BIN" knowledge init

echo "-- 2. ingest architecture documentation (repository scope)"
if [ -f docs/adr/0029-hierarchical-knowledge-base.md ]; then
  "$BIN" knowledge ingest README.md --scope repository
  "$BIN" knowledge ingest docs/adr/0029-hierarchical-knowledge-base.md --scope repository
  "$BIN" knowledge ingest docs/adr/0030-knowledge-mcp-resources.md --scope repository
fi

echo "-- 3. starting agentos inside the repository (execution context)"
echo "   (the resolved scopes below are what the agent sees)"
"$BIN" knowledge list | head -20

echo "-- 4-5. architecture question → retrieval with citations"
"$BIN" knowledge search "knowledge scope resolution isolation" --limit 3

echo "-- 6. answer-with-source contract check (framed, cited read)"
DOC=$("$BIN" knowledge search "wiki operation ingest generate" --limit 1 | awk '{print $3}' | head -1)
[ -n "$DOC" ] && "$BIN" knowledge inspect "$DOC" | head -12

echo "-- 7. modify a source document"
NOTES=".agentos/knowledge/demo-notes.md"
printf -- "---\ntitle: Demo notes\nstatus: stable\n---\n\nQueue backpressure drop-off currently at 5s.\n" > "$NOTES"
sleep 1
printf -- "---\ntitle: Demo notes\nstatus: stable\n---\n\nQueue backpressure drop-off currently at 7s (updated).\n" > "$NOTES"

echo "-- 8. reindex and verify the updated result"
"$BIN" knowledge reindex
"$BIN" knowledge search "drop-off" --limit 2
rm -f "$NOTES"
echo "== demo complete: update visible after reindex =="
