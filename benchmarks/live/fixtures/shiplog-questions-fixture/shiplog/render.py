"""Digest rendering (markdown)."""

from typing import Iterable

_HEADER = "# Release digest — baseline {baseline}\n"
_PROFILE_NOTE = "_profile: {profile_name}_\n"


def render_digest(entries: Iterable, baseline: str, profile: dict) -> str:
    name = (profile.get("digest") or {}).get("name", "default")
    lines = [_HEADER.format(baseline=baseline), _PROFILE_NOTE.format(profile_name=name)]
    for entry in entries:
        lines.append(f"- [{entry.kind}] {entry.title} (@{entry.author})")
    if len(lines) == 2:
        lines.append("_no new entries_")
    return "\n".join(lines)
