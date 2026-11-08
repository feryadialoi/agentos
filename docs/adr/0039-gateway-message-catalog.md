# ADR 0039: Gateway message catalog

Date: 2026-11-08
Status: Accepted

## Context

Gateway copy (card titles and bodies, buttons, slash command descriptions,
click refusals, chat notices, progress lines, the overnight digest) was
written as string literals across `agentos-gateway` (render, pipeline,
authorize, command registry) and `agentos-server` (gateway glue, MCP sign-in
notices, quiet-hours digest, Studio test message). Operators could not change
the wording, and there was no single place a translation could start from.
v0.13 Phase 4 asked for message templates and localization; the owner decided
to build the mechanism and ship English only.

## Decision

**One catalog in the provider-neutral crate.** `agentos_gateway::i18n` holds
every user-visible gateway string as a stable dotted id (`workflow.failed.title`,
`approval.reject.modal.title`, `digest.title`, `click.refused.unbound`) mapped
to an English template with named `{placeholders}`. The English source is a
Rust table (`EN`), not an embedded JSON file: the compiler and unit tests check
it, there is no parse step that can fail at startup, and every id is greppable
next to its text. `{{` and `}}` are literal braces.

**`Catalog`** is immutable and shared as `Arc<Catalog>` by the gateway core,
the binding table, the server glue and the outbox.
`Catalog::new(locale, overrides)` validates; `render(id, &[("name", &value)])`
fills placeholders in one pass (values are never re-read as template text).
A missing value leaves `{name}` visible and logs once per id and placeholder;
rendering never panics. `Catalog::error_text` gives `GatewayError` the same
words as its `Display`, which logs and audit rows keep using.

**Configuration.** `server.gateway.discord.locale` (default `"en"`, the only
locale) and `server.gateway.discord.templates` (`id -> text`).
`ServerSettings::validate`, which the CLI and `ServerState::start` both run,
refuses to start on an unknown locale, an unknown id, malformed braces, a
placeholder the id does not provide, or text over a Discord limit (command and
option descriptions 1 to 100 characters, button labels 80, modal title and
label 45, input placeholder 100). Validation lives in the server crate because
the published `agentos` config crate cannot depend on the unpublished gateway
crate; the schema documents the two keys.

**Scope.** In: everything a Discord user reads from the gateway. Out: log and
audit text, errors returned only to HTTP API callers, the Studio UI, identity
persona text, agent input and output (skill turn text, attachment notes,
recalled memory, task contracts), and failure detail produced by other
subsystems (an MCP server's own error text is shown as it is).

**MCP action layer.** The functions behind both `/mcp` and the
`/api/v1/mcp` routes return data, not prose: `McpDetail` (disabled, connected
with a tool count, timeout, needs auth, upstream text) and `McpActionError`
(not configured, OAuth needs a url, internal, upstream text). Each enum has one
`render(&Catalog)` function. Chat replies render with the deployment's
catalog; the HTTP routes render with `Catalog::english()`, so HTTP bodies stay
the same whatever the operator's `templates` say. Text that only the HTTP
routes produce (the OAuth callback page, the reconnect-while-disabled 409,
missing callback parameters) stays in the route handlers.

**Guards.** Unit tests render every id with sample values, reject bad
overrides, keep the id list in `docs/guides/configuration.md` equal to the
catalog, and check that every id the gateway code names exists and every
catalog id is used.

## Consequences

- Rendered English is byte-identical to the literals it replaced, except one
  fix: `mcp.tools.empty` said `/mcp reconnect gateos-style` and now says
  `/mcp reconnect <name>`.
- MCP action-layer refusals in chat lost the HTTP error code suffix they used
  to carry (`... with a url (conflict)` is now `... with a url`, and a config
  file that fails to load reads `internal server error`). HTTP bodies are
  unchanged; `tests/mcp_http_text.rs` pins them.
- Operators can reword any single message without a code change; a typo in a
  template id fails the start instead of being ignored.
- A new locale is a second table plus an entry in `LOCALES`; placeholders
  belong to ids, so override validation does not change.
- Changing a `command.*` description changes the registered command shape, so
  the next start re-registers slash commands in each allowlisted guild.
- Adding user-visible gateway text now means adding a catalog id; the
  code/catalog agreement test fails on an id that is named but missing.
