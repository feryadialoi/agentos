# shiplog

`shiplog` collects commit/PR events into release digests and publishes
them to delivery targets (webhook, email). Pure standard library.

## Layout

- `shiplog/cli.py` — console entry point and subcommand wiring
- `shiplog/config.py` — layered configuration (file → env → args)
- `shiplog/collector.py` — event collection (`Entry` records)
- `shiplog/dedupe.py` — canonicalization + fingerprint dedupe
- `shiplog/timeutil.py` — timestamp parsing/normalization
- `shiplog/render.py` — digest rendering
- `shiplog/delivery/` — delivery adapters and chain dispatch
- `shiplog/store/cache.py` — persistent seen-fingerprint cache
- `shiplog/utils/redact.py` — secret redaction
- `shiplog/versioning.py` — strict semver utilities

Tests (standard library `unittest`): `python3 -m unittest discover tests`
from the repository root.
