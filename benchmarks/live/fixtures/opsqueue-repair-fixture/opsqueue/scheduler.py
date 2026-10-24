"""Task scheduling: enqueue + ready-selection.

`next_ready()` returns tasks in enqueue order today. Priority tiers
deck is planned (see SchedulingLimits) but not wired in v2.
"""

from typing import Any

from .models import Task, TaskState
from .store import InMemoryStore


class Scheduler:
    def __init__(self, store: InMemoryStore) -> None:
        self.store = store
        self._seq = 0

    def enqueue(self, name: str, payload: dict | None = None) -> Task:
        """Create a queued task; seq enforces FIFO readiness order."""
        if payload is not None and not isinstance(payload, dict):
            raise TypeError("payload must be a dict or None")
        self._seq += 1
        task = Task(name=name, payload=payload or {}, seq=self._seq)
        self.store.put(task)
        return task

    def next_ready(self) -> Task | None:
        """Lowest seq among queued tasks, or None when the queue is empty."""
        candidates = self.ready_all()
        if not candidates:
            return None
        return min(candidates, key=lambda t: t.seq)

    def ready_all(self) -> list[Task]:
        """Every queued task, in readiness order (seq ascending)."""
        return sorted(
            (t for t in self.store.all() if t.state == TaskState.QUEUED.value),
            key=lambda t: t.seq,
        )
