# metricar

Aggregates samples into snapshots and exposes one text exposition per
run. Standard library only.

## Exposition contract (STABLE)

The exporter MUST emit:

1. collectors sorted by `metric_name`,
2. within a collector, series sorted by `label_value`.

Treat both orderings as user-facing promises; downstream parsers rely
on them (see `docs/note/contract.md` if added later).

## Metric naming

Every series key is anchored by `DEFAULT_NAMESPACE` from
`src/registry.rs` (the literal all keys start with).

## Layered config

`src/config.rs` resolves in layers, low to high: file (`metricar.jsonc`)
<- environment (`METRICAR_*`) <- explicit overrides supplied by the
caller. Each layer shadows the lower one per key.

## Entry point

The binary `metricar` is driven by `src/main.rs`.
