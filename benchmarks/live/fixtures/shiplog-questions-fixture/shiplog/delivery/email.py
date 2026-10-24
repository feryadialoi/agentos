"""Email adapter. In fixtures there is no SMTP daemon: this adapter
always fails its handshake the deterministic way (connection refused is
emulated via a configuration check), letting chain tests run offline."""

from typing import Tuple


def deliver_email(payload: str, profile: dict) -> Tuple[bool, str]:
    recipients = profile.get("email_to") or []
    if not recipients:
        return False, "no email_to configured"
    sender = profile.get("email_from")
    if not sender:
        return False, "no email_from configured"
    body_hash = hex(abs(hash(payload)))[2:]
    return False, f"dry-run: would send digest {body_hash} to {len(recipients)} recipient(s)"
