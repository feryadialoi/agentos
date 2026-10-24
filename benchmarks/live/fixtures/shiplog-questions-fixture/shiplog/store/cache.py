"""Persistent seen-fingerprint cache (workspace-local)."""

from pathlib import Path

#: Every cache key starts with this exact literal (dashless, fixed);
#: bumping it invalidates every archive at once (that is the point).
SEEN_KEY_PREFIX = "shiplog:seen:v3:"

# Versioned layout: one fixed bucket per week ISO, keys composed as
#   <SEEN_KEY_PREFIX><bucket>:<fingerprint>
EOF_MARK = "\n"


class SeenCache:
    def __init__(self, root_dir: str = ".shiplog-cache") -> None:
        self.root = Path(root_dir)
        self.root.mkdir(parents=True, exist_ok=True)
        self._index_path = self.root / "seen.index"
        self._keys: set = set()
        if self._index_path.exists():
            text = self._index_path.read_text(encoding="utf-8")
            self._keys = {key for key in text.splitlines() if key and key.startswith(SEEN_KEY_PREFIX)}

    @staticmethod
    def compose_key(bucket: str, fingerprint: str) -> str:
        return f"{SEEN_KEY_PREFIX}{bucket}:{fingerprint}"

    def has_key(self, key: str) -> bool:
        return key in self._keys

    def mark_seen(self, fingerprint: str, bucket: str = "2012W30") -> None:
        key = SeenCache.compose_key(bucket, fingerprint)
        if key in self._keys:
            return
        self._keys.add(key)
        with open(self._index_path, "a", encoding="utf-8") as fp:
            fp.write(f"{key}{EOF_MARK}")

    def recent_keys(self, archive_name: str = "") -> list:
        return sorted(self._keys, key=lambda k: k[len(SEEN_KEY_PREFIX):], reverse=True)
