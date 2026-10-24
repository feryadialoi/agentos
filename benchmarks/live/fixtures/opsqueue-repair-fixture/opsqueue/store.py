"""Queue storage: in-memory contents + restart snapshots.

The restart format ("canonical schema v2", see README) is the only
supported persistence surface for process restarts. It goes through
the store's canonical whitelist: model fields not whitelisted there
are intentionally NOT persisted (the "no-garbage" rule).
"""

import json
import os
import tempfile
from pathlib import Path
from typing import Dict, Iterator

from .models import Task

SNAPSHOT_SCHEMA_VERSION = 2


class InMemoryStore:
    """Holds task records keyed by task name."""

    def __init__(self) -> None:
        self._tasks: Dict[str, Task] = {}

    # -- live contents ---------------------------------------------------

    def put(self, task: Task) -> None:
        self._tasks[task.name] = task

    def get(self, name: str) -> Task:
        try:
            return self._tasks[name]
        except KeyError:
            raise KeyError(f"no task named {name!r} in the store") from None

    def all(self) -> list:
        return sorted(self._tasks.values(), key=lambda t: t.name)

    def __iter__(self) -> Iterator[Task]:
        return iter(self.all())

    def __len__(self) -> int:
        return len(self._tasks)

    # -- restart format (canonical schema v2) ------------------------------

    # Full-model key -> canonical wire key. Every field a worker relies
    # on across a restart must be whitelisted here explicitly; unknown
    # model keys are dropped on purpose so restart files stay lean.
    _CANONICAL_KEYS = {
        "name": "name",
        "payload": "payload",
        "seq": "seq",
        "state": "state",
    }

    @classmethod
    def _to_canonical(cls, task: Task) -> Dict:
        return {
            proto: task.to_dict()[model_key]
            for model_key, proto in cls._CANONICAL_KEYS.items()
            if model_key in task.to_dict()
        }

    @classmethod
    def _from_canonical(cls, canonical: Dict) -> Task:
        # Canonical v2 keys map 1:1 back to the model form.
        return Task.from_dict({cls._CANONICAL_KEYS[k]: v for k, v in canonical.items()})

    def save_snapshot(self, path: Path) -> None:
        """Write the restart snapshot (atomic replace-style write)."""
        payload = {
            "schema": SNAPSHOT_SCHEMA_VERSION,
            "tasks": [self._to_canonical(t) for t in self.all()],
        }
        handle, tmp_name = tempfile.mkstemp(
            dir=os.fspath(path.parent), prefix=".queue-snapshot."
        )
        with os.fdopen(handle, "w", encoding="utf-8") as fp:
            json.dump(payload, fp, sort_keys=True, indent=1)
        Path(tmp_name).replace(path)

    def load_snapshot(self, path: Path) -> None:
        """Replace live contents with a persisted snapshot."""
        with open(path, encoding="utf-8") as fp:
            payload = json.load(fp)
        if payload.get("schema") != SNAPSHOT_SCHEMA_VERSION:
            raise ValueError(f"unsupported snapshot schema {payload.get('schema')!r}")
        self._tasks = {
            task.name: task
            for task in (self._from_canonical(c) for c in payload["tasks"])
        }

    @classmethod
    def from_snapshot(cls, path: Path) -> "InMemoryStore":
        store = cls()
        store.load_snapshot(path)
        return store
