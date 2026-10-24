# opsqueue

Small in-process task queue used by background workers. Pure standard
library; no external dependencies.

## Components

- `opsqueue/models.py` — the `Task` model and task state machine
  (`queued` → `running` adjudicated by the worker; terminal:
  `succeeded` / `dead`).
- `opsqueue/limits.py` — `RetryPolicy` and shared tuning knobs.
- `opsqueue/registry.py` — task registry: associates a task name
  with its callable and its retry policy.
- `opsqueue/store.py` — `InMemoryStore` holding queue contents and
  the restart format (see below).
- `opsqueue/scheduler.py` — ready-selection and FIFO ordering
  (`enqueue`/`next_ready`).
- `opsqueue/worker.py` — `run_one()` executes one attempt and applies
  retry/dead-state transitions.
- `opsqueue/metrics.py` — optional stats sink (not on the hot path).

## Restart format (schema v2)

`InMemoryStore.save_snapshot(path)` writes the canonical persisted form:

```json
{"schema": 2, "tasks": [{"name": ..., "payload": ..., "seq": ..., "state": ...}]}
```

Canonical schema v2 is intentionally minimal: unknown model fields are
NOT persisted ("no-garbage" rule), so any `Task` field workers rely on
must be explicitly whitelisted in the store's canonical map. On reload,
missing optional model fields fall back to their model defaults.

Run the test suite with:

```bash
python3 run_tests.py
```

`run_tests.py` exits 0 only when every test passes.
