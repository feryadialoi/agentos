"""Optional stats sink. Not on the worker/restart hot path: callers
opt in by attaching a sink around the runtime, never inside the
persistence layer. Kept side-effect free for tests."""

from collections import Counter
from typing import Dict


class StatsSink:
    def __init__(self, name: str = "opsqueue") -> None:
        self.name = name
        self.counters: Dict[str, int] = Counter()
        self._gauges: Dict[str, float] = {}

    def incr(self, key: str, n: int = 1) -> None:
        self.counters[key] += n

    def gauge(self, key: str, value: float) -> None:
        self._gauges[key] = value

    def snapshot(self) -> Dict[str, float]:
        data = {f"counter.{k}": v for k, v in self.counters.items()}
        data.update({f"gauge.{k}": v for k, v in self._gauges.items()})
        return data
