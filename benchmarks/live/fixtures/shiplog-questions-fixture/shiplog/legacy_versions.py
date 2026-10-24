"""LEGACY: loose version parsing.

Do NOT import this module from new code — `versioning.parse_version`
is the canonical parser since 3.0 (see MIGRATION-3.md). Kept only for
reading old changelogs in the toolbelt; it is not referenced by the
shiplog runtime.
"""

import re

_LOOSE = re.compile(r"v?(\d[\d.]*)")


def parse_loose_version(text: str) -> str:
    """Return the numeric prefix of a string like `v1.2` or `3.1.0-rc1`."""
    match = _LOOSE.match(text.strip())
    return match.group(1) if match else ""
