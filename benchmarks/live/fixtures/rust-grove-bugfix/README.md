# grove

Prune-planning tool for a fake filesystem. Standard library only.

## Prune modes (contract)

`grove prune --mode=<M>` accepts either full names or their documented
abbreviations, expanded by the planner before execution:

| name            | abbrev | prunes                     |
|-----------------|--------|----------------------------|
| `vetted`        | `v`    | only `*.tmp`               |
| `aggressive`    | `a`    | `*.tmp` and `*.cache`      |

Abbreviation expansion is a planner responsibility (`plan.rs`); the
parser resolves the `--mode` token through it. Once a plan ships, the
executor applies every `Op` verbatim over the fake file list.
