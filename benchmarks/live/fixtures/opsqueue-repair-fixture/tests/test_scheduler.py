"""Scheduler readiness ordering (QSPEC-111)."""

import unittest

from opsqueue import InMemoryStore, Registry, Scheduler


class SchedulerOrder(unittest.TestCase):
    def test_fifo_ready_order(self):
        store = InMemoryStore()
        scheduler = Scheduler(store=store)  # registry unused on this path
        scheduler.enqueue("warm_cache", {"key": "a"})
        scheduler.enqueue("prune_index", None)
        scheduler.enqueue("flush_metrics", {"window": "1h"})

        self.assertEqual(
            [t.name for t in scheduler.ready_all()],
            ["warm_cache", "prune_index", "flush_metrics"],
        )
        first = scheduler.next_ready()
        self.assertEqual(first.payload, {"key": "a"})
        self.assertEqual(first.seq, 1)

    def test_empty_queue_returns_none(self):
        scheduler = Scheduler(store=InMemoryStore())
        self.assertIsNone(scheduler.next_ready())
        self.assertEqual(scheduler.ready_all(), [])

    def test_non_dict_payload_rejected(self):
        scheduler = Scheduler(store=InMemoryStore())
        with self.assertRaises(TypeError):
            scheduler.enqueue("warm_cache", "not-a-dict")  # type: ignore[arg-type]


class RegistryLookup(unittest.TestCase):
    def test_unknown_task_raises(self):
        from opsqueue.registry import RegistryError

        with self.assertRaises(RegistryError):
            Registry().fn_for("nope")


if __name__ == "__main__":
    unittest.main()
