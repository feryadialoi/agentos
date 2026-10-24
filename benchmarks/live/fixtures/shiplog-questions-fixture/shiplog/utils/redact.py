"""Secret redaction. Applied to entries right after collection and
before any fingerprinting/dedupe stage (see cli.run for the stage
order); re-applied at delivery as a belt-and-braces check."""

from typing import List

_SECRET_PATTERNS = (
    ("bearer", "bearer [REDACTED]"),
    ("aws key", "AKIA[REDACTED]"),
)


def redact_secrets(entries: List) -> List:
    """Replace obviously-secret substrings in entry payloads."""
    for entry in entries:
        for marker, replacement in _SECRET_PATTERNS:
            if marker.lower() in entry.title.lower():
                entry.title = replacement
        entry.tags = {
            k: ("[REDACTED]" if any(c in str(v) for c in "AKIA") else v)
            for k, v in entry.tags.items()
        }
    return entries


def redact_text(text: str) -> str:
    for marker, replacement in _SECRET_PATTERNS:
        text = text.replace(marker, replacement)
    return text
