"""Layered configuration.

Precedence, low to high (documented contract, CONFIG.md mirrors this):

1. `shiplog.jsonc` on disk (file layer)
2. environment variables (`SHIPLOG_*`, env layer)
3. explicit user arguments (CLI layer, supplied by the caller)

Each layer fully shadows the one below for the keys it defines.
`load_config` merges and validates the resolved view.
"""

import json
import os
from pathlib import Path
from typing import Any, Dict

DEFAULT_CONFIG_PATH = "shiplog.jsonc"
ENV_PREFIX = "SHIPLOG_"


class ConfigError(Exception):
    pass


_FILE_LAYER: Dict[str, Any] = {
    "defaults": {
        "baseline_version": "0.0.0",
        "default_since": "7 days ago",
        "cache_dir": ".shiplog-cache",
        "max_entries": 500,
    },
    "delivery": {
        "webhook_url": None,
        "email_from": "release-bot@example.com",
        "email_to": [],
        "timeout_seconds": 10,
    },
}

# env var -> resolved path (subset worth mapping explicitly)
_ENV_LAYER: Dict[str, str] = {
    ENV_PREFIX + "BASELINE_VERSION": "defaults.baseline_version",
    ENV_PREFIX + "DELIVERY": "delivery.mode",
    ENV_PREFIX + "CACHE_DIR": "defaults.cache_dir",
}


def _write_into(target: Dict[str, Any], dotted: str, value: Any) -> None:
    parts = dotted.split(".")
    node = target
    for part in parts[:-1]:
        node = node.setdefault(part, {})
    node[parts[-1]] = value


def _read_file_layer(config_path: str | None) -> Dict[str, Any]:
    path = Path(config_path or DEFAULT_CONFIG_PATH)
    if not path.exists():
        return {}
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as err:
        raise ConfigError(f"{path}: invalid JSON: {err}") from None


def _read_env_layer() -> Dict[str, Any]:
    resolved: Dict[str, Any] = {}
    for name, dotted in _ENV_LAYER.items():
        value = os.environ.get(name)
        if value is not None:
            _write_into(resolved, dotted, value)
    return resolved


def load_config(
    cli_overrides: Dict[str, Any] | None = None,
    config_path: str | None = None,
) -> Dict[str, Any]:
    """Resolve the layered view: file <- env <- explicit overrides."""
    merged = _FILE_LAYER
    merged.update(_read_file_layer(config_path))
    merged.update(_read_env_layer())
    if cli_overrides:
        merged.update(cli_overrides)
    for required in ("defaults", "delivery"):
        if required not in merged:
            raise ConfigError(f"missing required section {required!r}")
    return merged
