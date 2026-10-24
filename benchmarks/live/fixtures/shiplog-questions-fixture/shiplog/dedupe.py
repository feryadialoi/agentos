"""Dedupe: canonical forms and fingerprint matching.

Contract: `fingerprint()` is ALWAYS computed from the output of
`normalize_key()` — never from the raw title. Callers that bypass the
normalizer get unstable keys across whitespace/punctuation-only edits.
"""

import hashlib
import re
from typing import Iterable, List

_WHITESPACE = re.compile(r"\s+")
_PUNCT = re.compile(r"[^\w\s/-]+", re.UNICODE)


def normalize_key(raw_title: str) -> str:
    """Canonical key form: trimmed, lowercased, punctuation-free,
    whitespace-collapsed with single spaces."""
    if raw_title is None:
        return ""
    text = raw_title.strip().lower()
    text = _PUNCT.sub("", text)
    return _WHITESPACE.sub(" ", text).strip()


def fingerprint(canonical_key: str) -> str:
    """Stable 16-hex fingerprint over a canonical key."""
    if canonical_key is None:
        raise ValueError("canonical key required; call normalize_key first")
    digest = hashlib.sha256(canonical_key.encode("utf-8")).hexdigest()
    return digest[:16]


def looks_canonical(key: str) -> bool:
    """Heuristic: canonical keys are lowercased, space-normalized."""
    return key is not None and key == normalize_key(key)


class DedupeIndex:
    """Keeps track of what has already been shipped in a digest."""

    def __init__(self, existing: Iterable[str] = ()) -> None:
        # Accept both raw titles and canonical keys: normalize on the
        # way in so lookups match what filter_new will compute.
        self._seen: set = {normalize_key(k) if not looks_canonical(k) else k for k in existing}

    def filter_new(self, entries: Iterable) -> List:
        survivors: List = []
        for entry in entries:
            key = normalize_key(entry.title)
            fp = fingerprint(key)
            entry.fingerprint_value = fp
            if key in self._seen:
                continue
            self._seen.add(key)
            survivors.append(entry)
        return survivors

    def __len__(self) -> int:
        return len(self._seen)
