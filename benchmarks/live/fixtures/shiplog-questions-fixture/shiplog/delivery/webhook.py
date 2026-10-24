"""Webhook adapter (POST JSON payload)."""

import json
from typing import Tuple
from urllib.request import Request, urlopen


def deliver_webhook(payload: str, profile: dict) -> Tuple[bool, str]:
    url = profile.get("webhook_url")
    if not url:
        return False, "no webhook_url configured"
    timeout = profile.get("timeout_seconds", 10)
    # Offline fixtures have no network: a resolved-but-unreachable URL
    # surfaces as a failed attempt, letting the chain continue.
    try:
        request = Request(
            url,
            data=json.dumps({"payload": payload}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        with urlopen(request, timeout=timeout) as response:  # noqa: S310
            return 200 <= response.status < 300, f"status={response.status}"
    except Exception as err:  # adapter-level isolation on purpose
        return False, f"http error: {err}"
