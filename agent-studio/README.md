# Agent Studio

The web interface for **operating, supervising, and inspecting autonomous
engineering teams** running on AgentOS. Agent Studio is the presentation
and interaction layer only — the AgentOS server (Rust/Axum) remains the
source of truth; no orchestration logic lives here.

```text
        Agent Studio (this app)
        Next.js 16 + React 19 + Tailwind v4
                 |  same-origin HTTP proxy (/api-server/*)
                 v
        AgentOS Server (crates/agentos-server)
        workflows · executions · permissions · skills
                 |
        Team Runtime — Workflow Engine — Agent Runtime
```

## Quickstart

Requires the Rust toolchain (server) and pnpm (Studio).

```bash
# 1. The AgentOS server (from the repo root).
#    Uses agentos.jsonc / ~/.config/agentos/agentos.jsonc for the model.
cargo build -p agentos-cli
./target/debug/agentos serve --port 4096

# 2. Agent Studio (in this directory).
pnpm install
pnpm dev            # http://localhost:3000
```

The Studio proxies `/api-server/*` to the AgentOS server (default
`http://127.0.0.1:4096`, override with `AGENTOS_SERVER_URL`), so no CORS
setup is needed for local operation. For a remote server, set the base
URL in **Settings** (browser-persisted) and add the Studio origin to the
server's `server.corsOrigins` instead.

### Starting your first workflow

1. **Workflows → New workflow**
2. Paste a **TeamConfig JSONC** (templates provided; see also
   `crates/agentos-team/src/spec.rs` for the exact schema) — the team
   declares agents, roles, isolation, permissions, gates, budgets, and
   which actions need human approval.
   **Model resolution**: `defaultModel` (and per-agent `model`) must be a
   model *spec* — `<provider-instance>/<model-id>` exactly as named in the
   server's `agentos.jsonc` (e.g. `opencode/glm-5.3-flash`). A bare model
   id routes to the first-party OpenAI provider and will fail there;
   `agentos`/`anthropic` are also valid instance prefixes.
3. Describe the **mission**: a goal plus a task DAG with acceptance
   criteria. Task roles must exist in the team.
4. Set the **workspace** to a git repository the server can reach.
5. Start. The dependency graph goes live (SSE), tasks execute on the
   real engine, and delivery approvals land in the **Approvals** inbox.

Team configurations are documents, not server state: the Studio keeps a
browser-local library with JSONC import/export (decision D1 in
`plans/v0.11-agent-studio.md`). The server re-validates every document
at workflow start.

## Architecture

```text
app/                 routes (App Router; one folder per product area)
components/
  ui/                design-system primitives (Radix + Tailwind tokens)
  layout/            app shell: sidebar, topbar, toasts, page header
features/workflows/  the live dependency graph (React Flow) + inspector
lib/
  api/               typed client: Zod contracts, TanStack Query hooks, health
  events/            workflow SSE feed (reconnect, seq dedupe, polling
                     fallback) + pure derivations (task runtime, approvals,
                     messages) from the durable event log
  store/             client state: connection settings, team library (Zustand)
tests/               vitest (unit/component) + Playwright (E2E)
```

### Data flow and honesty rules

- Task state: the workflow **snapshot** is authoritative; the SSE event
  stream overrides state between snapshot refreshes; both reconcile by
  sequence number. Sequence numbers are monotonic but **gapped** (the
  counter is shared with transitions/messages audit streams).
- Event delivery is **at-least-once** across reconnects (ADR 0004):
  every frame is deduped by seq; on repeated SSE failure the feed falls
  back to polling the JSON replay endpoint.
- Approvals are **enforced by the server**; the UI only records operator
  decisions. The decision API does not persist a reason — the UI labels
  its reason field advisory.
- Pages for Knowledge / MCP / Evaluations render explicit
  "capability not exposed by this server build" states — those surfaces
  are CLI-only in AgentOS today. No metrics are invented client-side.
- Agent-authored text (messages, skill bodies) renders as plain text,
  never as HTML.

## Server surface used (v0.11)

| Area | Endpoints |
|---|---|
| Workflows | `POST/GET /api/v1/workflows`, `GET /api/v1/workflows/{id}`, `GET /api/v1/workflows/{id}/events` (JSON replay), `GET /api/v1/workflows/{id}/events/stream` (SSE, new), `POST /api/v1/workflows/{id}/approvals/{fingerprint}`, `POST /api/v1/workflows/{id}/cancel` |
| Executions | sessions/executions CRUD, SSE events with `Last-Event-ID`, permission decisions |
| Platform | `GET /api/v1/models · providers · tools`, `GET /api/v1/skills[/{name}]` (new), `/health/*` |

Two server extensions were added for v0.11 (Jev-consulted, recorded in
`plans/v0.11-agent-studio.md`): the workflow **SSE stream** and the
read-only **Skills** endpoints. Both ship with Rust tests.

## Testing

```bash
pnpm exec tsc --noEmit         # types
pnpm exec eslint app lib tests # lint
pnpm exec vitest run           # unit + component tests
pnpm exec next build           # production build

# E2E: spawns a scratch git repo + the real AgentOS server + the Studio.
pnpm exec playwright test

# E2E in attach mode against an already-running stack:
STUDIO_URL=http://localhost:3200 E2E_REPO=/path/to/git/repo \
  pnpm exec playwright test
```

The E2E acceptance scenario exercises the full loop through the UI:
team → mission → live graph → approval → delivery report.

## Notes for developers

- **Next 16**: dev resources are origin-checked — `allowedDevOrigins`
  in `next.config.ts` covers `127.0.0.1`/`localhost`. If clicks or
  hydration appear dead in dev, check the server log for
  "Blocked cross-origin request".
- **Tailwind v4**: tokens live in `app/globals.css` (`@theme`); the
  PostCSS plugin is `@tailwindcss/postcss` (config in
  `postcss.config.mjs`).
- Auth: when the server runs with an API key, set the bearer token in
  **Settings**; it is stored in this browser only and sent as
  `Authorization` on JSON calls. SSE uses `EventSource`, which cannot
  carry headers — for authenticated deployments keep using the
  same-origin proxy or extend the server to accept a token query
  parameter; the polling fallback authenticates with headers today.
