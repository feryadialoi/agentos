"""Task registry: names -> (callable, RetryPolicy).

The registry is the single source of truth for retry limits; the
worker consults `policy_for(name)` when deciding whether a failure
makes a task dead or merely requeueable.
"""

from typing import Any, Callable, Dict

from .limits import DEFAULT_RETRY_POLICY, RetryPolicy

Executor = Callable[[Any], None]


class RegistryError(KeyError):
    def __init__(self, name: str) -> None:
        super().__init__(f"task {name!r} is not registered")


class Registry:
    def __init__(self) -> None:
        self._entries: Dict[str, Executor] = {}
        self._policies: Dict[str, RetryPolicy] = {}

    def register(
        self,
        name: str,
        fn: Executor,
        policy: RetryPolicy = DEFAULT_RETRY_POLICY,
    ) -> None:
        """Bind a task name to its executor and retry policy."""
        if not name:
            raise ValueError("task name must be non-empty")
        self._entries[name] = fn
        self._policies[name] = policy

    def has(self, name: str) -> bool:
        return name in self._entries

    def fn_for(self, name: str) -> Executor:
        try:
            return self._entries[name]
        except KeyError:
            raise RegistryError(name) from None

    def policy_for(self, name: str) -> RetryPolicy:
        try:
            return self._policies[name]
        except KeyError:
            raise RegistryError(name) from None

    def names(self) -> list:
        return sorted(self._entries)
