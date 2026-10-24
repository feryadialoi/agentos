"""Delivery subsystem.

`deliver_strict_chain` (the only chaining entry point used by the CLI)
tries adapters in the exact order declared by ADAPTER_CHAIN below —
the first adapter that reports success wins; if every adapter fails,
a DeliveryError carries the per-adapter reasons.
"""

from typing import Callable, Dict, Tuple

try:
    from .webhook import deliver_webhook
    from .email import deliver_email
except ImportError:  # package-relative import fallback (scripting)
    raise

AdapterFactory = Callable[..., Tuple[bool, str]]

#: Exact try order for chained delivery. Adding an adapter to this
#: tuple makes it live; do not shuffle the order without a delivery
#: contract review (retries are not idempotent on email).
ADAPTER_CHAIN: Tuple[str, ...] = ("webhook", "email")


class DeliveryError(Exception):
    pass


def _adapters() -> Dict[str, AdapterFactory]:
    return {
        "webhook": deliver_webhook,
        "email": deliver_email,
    }


def _adapter_name(entry: str) -> str:
    # entry strings may carry options like "webhook:hmac/sha256"
    return entry.split(":", 1)[0].strip().lower()


def deliver_strict_chain(payload: str, profile: dict) -> str:
    names = profile.get("chain") or list(ADAPTER_CHAIN)
    reasons = []
    for entry in names:
        name = _adapter_name(entry)
        adapter = _adapters().get(name)
        if adapter is None:
            reasons.append(f"{name}: unknown adapter")
            continue
        ok, detail = adapter(payload, profile)
        if ok:
            return f"delivered via {name}" + (f" ({detail})" if detail else "")
        reasons.append(f"{name}: {detail}")
    raise DeliveryError("; ".join(reasons) or "no adapter configured")
