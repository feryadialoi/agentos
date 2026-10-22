# Migration: TOML → JSONC

`agentos.toml` / `.agentos/config.toml` keep loading with no behavior
change; JSONC (`agentos.jsonc`) is the primary format going forward.

- **Automatic?** No. Migration is deliberate and non-destructive: copy
  the file content, reformat (TOML tables map 1:1 to camelCase JSONC
  keys), then delete the TOML file. Do not start from `agentos
  provider add` when migrating (it creates a fresh file with one
  provider); paste your existing values into the new file instead.
- **Both present?** Loading fails deterministically:
  "exists in both formats … remove or migrate one of them". No file is
  silently ignored, so no value surprises you.
- **Renaming table** (partial, JSONC uses camelCase):

  | TOML | JSONC |
  |---|---|
  | `[model] name = "…"` | `"model": "…"` |
  | `max_turns = 50` | `"maxTurns": 50` |
  | `remember_approvals` | `"rememberApprovals"` |
  | `soft_tokens` | `"softTokens"` |
  | `apiKey` in provider entries | `"apiKey"` / `"apiKeyEnv"` |

  Everything else (`[permissions]`, `[sessions]` → `"sessions"`, …)
  keeps the section names with `#[serde(rename_all)]`-style key
  mapping (`deny_unknown_fields` will catch typos).
- The `"$schema"` key is optional and only meaningful to editors.
