"""Execution worker: runs one attempt and applies state transitions.

Semantics (ticket QSPEC-114 "restart-safe retries"):
- attempts is incremented at the START of each execution;
- a failure requeues the task until its registry policy's max_retries
  is reached, at which point the task goes dead;
- restarted processes must resume at the exact retry position, never
  re-execute a task as if it had never been attempted.
"""

from typing import Optional

from .models import Task, TERMINAL_STATES, TaskState
from .registry import Registry
from .store import InMemoryStore


class Worker:
    def __init__(self, store: InMemoryStore, registry: Registry) -> None:
        self.store = store
        self.registry = registry

    def run_one(self, task: Optional[Task]) -> Optional[Task]:
        """Execute a single attempt; None when the task is not runnable."""
        if task is None:
            return None
        record = self.store.get(task.name)
        if record.state in TERMINAL_STATES:
            return None
        record.attempts += 1
        try:
            self.registry.fn_for(record.name)(record)
        except Exception:
            policy = self.registry.policy_for(record.name)
            if record.attempts >= policy.max_retries:
                record.state = TaskState.DEAD.value
            return record
        record.state = TaskState.SUCCEEDED.value
        return record

    def would_run(self, task: Task) -> bool:
        """Whether an attempt would be scheduled right now."""
        if task is None:
            return False
        record = self.store.get(task.name)
        return record.state not in TERMINAL_STATES and self.registry.has(
            record.name
        )
