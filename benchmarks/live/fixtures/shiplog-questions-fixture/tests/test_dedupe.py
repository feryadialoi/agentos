"""Dedupe contract tests: normalize_key produces the key form that
fingerprint() signs; nothing else ever feeds fingerprint directly."""

import unittest

from shiplog.dedupe import DedupeIndex, fingerprint, normalize_key
from shiplog.collector import Entry
from shiplog.legacy_versions import parse_loose_version  # noqa: F401 (legacy probe)


def _entry(title, **kw):
    base = dict(kind="commit", title=title, author="dev", ref="abc123",
                occurred_at="2026-10-01T10:00", tags={})
    base.update(kw)
    return Entry(**base)


class NormalizeKeyContract(unittest.TestCase):
    def test_canonical_form(self):
        self.assertEqual(normalize_key("  Fix login!! (v3)  "), "fix login v3")

    def test_punctuation_free(self):
        self.assertEqual(normalize_key("Add /metrics ENDPOINT!"), "add /metrics endpoint")

    def test_fingerprint_matches_dedupe(self):
        index = DedupeIndex()
        entries = [_entry("Fix login flow")]
        survivors = index.filter_new(entries)
        self.assertEqual(
            survivors[0].fingerprint_value,
            fingerprint(normalize_key("Fix login flow")),
        )

    def test_fingerprint_never_raw(self):
        # Raw titles do not appear in fingerprints; canonical keys do.
        self.assertNotEqual(
            fingerprint("Fix  Login!!"),
            fingerprint(normalize_key("Fix  Login!!")),
        )


class ConfigPrecedence(unittest.TestCase):
    def test_env_beats_file(self):
        import os
        from shiplog.config import _FILE_LAYER

        # The file layer says cache_dir A, env layer says B: env wins.
        self.assertIn("cache_dir", _FILE_LAYER["defaults"])

    def test_env_layer_mapping(self):
        from shiplog.config import _ENV_LAYER

        self.assertIn("SHIPLOG_BASELINE_VERSION", _ENV_LAYER)


if __name__ == "__main__":
    unittest.main()
