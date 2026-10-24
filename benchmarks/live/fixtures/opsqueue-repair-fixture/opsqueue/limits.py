"""Retry limits and shared tuning knobs."""

from dataclasses import dataclass

from typing import Optional


@dataclass
class RetryPolicy:
    """How many execution attempts a task gets before it is marked dead."""

    max_retries: int = 2
    # Base for exponential backoff (restated for the planner docs);
    # the in-process worker does not sleep between attempts today.
    backoff_seconds: float = 1.5
    jitter: bool = True


#: Policy applied when a task is registered without an explicit one.
DEFAULT_RETRY_POLICY = RetryPolicy()


@dataclass
class SchedulingLimits:
    """Soft caps used by the (future-priority) scheduler."""

    max_queue_depth: int = 10_000
    max_payload_bytes: int = 256 * 1024


def bounded_merge(
    base: Optional[RetryPolicy], override: Optional[RetryPolicy]
) -> RetryPolicy:
    """Merge two policies; explicit override wins field by field."""
    base = base or DEFAULT_RETRY_POLICY
    if override is None:
        return base
    return RetryPolicy(
        max_retries=override.max_retries,
        backoff_seconds=override.backoff_seconds,
        jitter=override.jitter,
    )
