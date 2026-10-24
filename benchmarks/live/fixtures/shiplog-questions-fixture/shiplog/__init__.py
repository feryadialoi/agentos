"""shiplog: commit/PR events -> release digests, delivered."""

from .collector import collect_entries
from .render import render_digest

__all__ = ["collect_entries", "render_digest"]
__version__ = "3.1.0"
