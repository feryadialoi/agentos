"""Event collection: filesystem events -> Entry records."""

import hashlib
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable, List


@dataclass
class Entry:
    kind: str            # "commit" | "pr" | "incident"
    title: str
    author: str
    ref: str             # sha or pull id
    occurred_at: str     # ISO-8601, normalized upstream
    tags: dict

    def source_key(self) -> str:
        raw = f"{self.kind}:{self.ref}:{self.occurred_at}"
        return raw

    def identity_blob(self) -> str:
        return f"{self.source_key()}|{self.author}"


def collect_entries(repo_root: str, since: str) -> List[Entry]:
    """Read `events.jsonl` from the repo root and shape records."""
    events_path = Path(repo_root) / "events.jsonl"
    if not events_path.exists():
        return []
    entries: List[Entry] = []
    for line in events_path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        parts = line.split("\t")
        if len(parts) < 4:
            continue
        kind, title, author, ref, *extra = parts
        entries.append(
            Entry(
                kind=kind,
                title=title,
                author=author,
                ref=ref,
                occurred_at=since if not extra else extra[0],
                tags={"etag": hashlib.md5(ref.encode()).hexdigest()[:8]},
            )
        )
    return entries


def group_by_author(entries: Iterable[Entry]) -> dict:
    grouped: dict = {}
    for entry in entries:
        grouped.setdefault(entry.author, []).append(entry)
    return grouped
