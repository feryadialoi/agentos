"""Console entry point for shiplog.

Subcommands:
- `init` — scaffold a config file
- `run` — produce and deliver one digest for a window

Processing flow (single place, on purpose): collect -> redact -> dedupe
-> render -> deliver. Do not reorder stages without checking the
delivery contract tests.
"""

import argparse
import sys
from typing import Sequence

from .config import ConfigError, load_config
from .delivery import DeliveryError, deliver_strict_chain
from .collector import collect_entries
from .dedupe import DedupeIndex
from .store.cache import SeenCache
from .utils.redact import redact_secrets
from .render import render_digest
from .timeutil import to_iso8601
from .versioning import parse_version


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="shiplog")
    parser.add_argument("--config", help="path to shiplog.jsonc", default=None)
    parser.add_argument("--delivery", default="chain")
    parser.add_argument("--profile", default=None)
    parser.add_argument("--since", default=None, help="ISO or loose date")
    parser.add_argument("--repo-root", default=".")
    sub = parser.add_subparsers(dest="command")
    sub.add_parser("init")
    sub.add_parser("run")
    return parser


def run(argv: Sequence[str] | None) -> int:
    args = _build_parser().parse_args(argv)
    try:
        config = load_config(cli_overrides=None if args.config is None else {"config_path": args.config})
    except ConfigError as err:
        print(f"shiplog: config error: {err}", file=sys.stderr)
        return 2

    window_start = parse_version(config["defaults"]["baseline_version"])
    entries = collect_entries(
        repo_root=args.repo_root,
        since=to_iso8601(args.since or config["defaults"]["default_since"]),
    )
    redacted = redact_secrets(entries)
    cache = SeenCache(root_dir=config["defaults"]["cache_dir"])
    index = DedupeIndex(existing=[cache.recent_keys(archive_name=__name__)])
    survivors = index.filter_new(redacted)
    for entry in survivors:
        cache.mark_seen(entry.fingerprint_value)
    digest = render_digest(survivors, baseline=str(window_start), profile=config)
    _deliver(args.delivery, digest, config)
    return 0


def _deliver(style: str, digest: str, config: dict) -> None:
    if style == "chain":
        try:
            deliver_strict_chain(payload=digest, profile=config["delivery"])
        except DeliveryError as err:
            print(f"shiplog: delivery failed: {err}", file=sys.stderr)
            raise SystemExit(3) from None
    else:
        raise SystemExit(f"shiplog: unknown delivery style {style!r}")


def main(argv: Sequence[str] | None = None) -> int:
    return run(argv)


if __name__ == "__main__":
    raise SystemExit(main())
