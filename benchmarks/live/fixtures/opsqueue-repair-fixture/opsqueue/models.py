"""Core data model for queued tasks.

Field conventions (set by the queue spec, ticket QSPEC-114): `attempts`
counts every *started* execution, and must round-trip through the
restart format exactly — restarted workers resume at the correct retry
position instead of starting over.
"""
from dataclasses import dataclass, field
from enum import Enum
from typing import Any, Dict, Optional


class TaskState(str, Enum):
    QUEUED = "queued"
    RUNNING = "running"
    SUCCEEDED = "succeeded"
    DEAD = "dead"


TERMINAL_STATES = {TaskState.SUCCEEDED.value, TaskState.DEAD.value}


@dataclass
class Task:
    """One unit of background work."""

    name: str
    payload: Dict[str, Any]
    # Monotonic enqueue sequence, stamped by the scheduler.
    seq: int = 0
    # Number of executions started so far (0-based, i.e. 0 = never run).
    attempts: int = 0
    # One of TaskState values; a plain str so persistence round-trips
    # without enum-aware de/serialization.
    state: str = TaskState.QUEUED.value
    # Optional op-created context (e.g. incident ids). Advisory only.
    tags: Optional[Dict[str, str]] = field(default_factory=dict)

    def to_dict(self) -> Dict[str, Any]:
        """Full model form: every field, always present."""
        return {
            "name": self.name,
            "payload": self.payload,
            "seq": self.seq,
            "attempts": self.attempts,
            "state": self.state,
            "tags": dict(self.tags or {}),
        }

    @classmethod
    def from_dict(cls, data: Dict[str, Any]) -> "Task":
        """Rebuild a Task from its persisted form.

        Fields the persistence layer did not emit fall back to model
        defaults; name, payload and state are structurally required.
        """
        return cls(
            name=data["name"],
            payload=data.get("payload") or {},
            seq=data.get("seq", 0),
            attempts=data.get("attempts", 0),
            state=data.get("state", TaskState.QUEUED.value),
            tags=data.get("tags") or {},
        )

    def describe(self) -> str:
        return f"{self.name}#{self.seq} state={self.state} tries={self.attempts}"
