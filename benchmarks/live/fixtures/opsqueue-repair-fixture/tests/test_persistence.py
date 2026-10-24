"""Persistence round-trips (restart semantics, QSPEC-114).

Every test here simulates a process restart: persist the store, reload
it, and assert the queue resumes at the exact position it stopped at.
"""

import os
import unittest
from pathlib import Path

from opsqueue import InMemoryStore, Registry, Scheduler, Worker, TaskState
from opsqueue.limits import RetryPolicy

SNAPSHOT = Path("queue.snapshot.json")


def _failing(task, calls):
    calls.append(task.name)
    raise RuntimeError("dependency unavailable")


class PersistenceRoundTrip(unittest.TestCase):
    def tearDown(self) -> None:
        if SNAPSHOT.exists():
            os.remove(SNAPSHOT)

    def test_dead_task_count_survives_restart(self):
        calls = []
        registry = Registry()
        registry.register(
            "ingest_logs", lambda task: _failing(task, calls),
            policy=RetryPolicy(max_retries=3),
        )
        store = InMemoryStore()
        scheduler = Scheduler(store=store)
        worker = Worker(store=store, registry=registry)
        scheduler.enqueue("ingest_logs", {"path": "/var/log/app.log"})
        for _ in range(3):
            worker.run_one(scheduler.next_ready())

        dead_before_reload = store.get("ingest_logs").state
        self.assertEqual(dead_before_reload, TaskState.DEAD.value)

        store.save_snapshot(SNAPSHOT)
        store_reloaded = InMemoryStore.from_snapshot(SNAPSHOT)
        reloaded = store_reloaded.get("ingest_logs")

        self.assertEqual(reloaded.state, TaskState.DEAD.value)
        # Three executions happened before the restart: the retry
        # counter must not reset to a fresh task's value.
        self.assertEqual(reloaded.attempts, 3)

    def test_paused_task_resumes_at_exact_retry_position(self):
        calls = []
        registry = Registry()
        registry.register(
            "sync_replica", lambda task: _failing(task, calls),
            policy=RetryPolicy(max_retries=3),
        )
        store = InMemoryStore()
        scheduler = Scheduler(store=store)
        worker = Worker(store=store, registry=registry)
        scheduler.enqueue("sync_replica", {"replica": "eu-west-1"})
        worker.run_one(scheduler.next_ready())  # attempt 1 -> requeued

        store.save_snapshot(SNAPSHOT)
        store_reloaded = InMemoryStore.from_snapshot(SNAPSHOT)

        resumed_worker = Worker(store=store_reloaded, registry=registry)
        resumed_worker.run_one(Scheduler(store=store_reloaded).next_ready())

        self.assertEqual(len(calls), 2)
        # Second attempt must post-increment the resumed counter: the
        # restarted process continued an in-flight retry, exactly where
        # the previous process stopped.
        self.assertEqual(store_reloaded.get("sync_replica").attempts, 2)

    def test_snapshot_round_trips_payload_and_order(self):
        registry = Registry()
        store = InMemoryStore()
        scheduler = Scheduler(store=store)
        scheduler.enqueue("a", {"k": 1})
        scheduler.enqueue("b", {"k": 2})

        store.save_snapshot(SNAPSHOT)
        store_reloaded = InMemoryStore.from_snapshot(SNAPSHOT)

        self.assertEqual(
            [t.name for t in Scheduler(store_reloaded).ready_all()],
            ["a", "b"],
        )
        self.assertEqual(store_reloaded.get("a").payload, {"k": 1})
        self.assertEqual(store_reloaded.get("b").payload, {"k": 2})
        self.assertEqual(store_reloaded.get("a").state, TaskState.QUEUED.value)


if __name__ == "__main__":
    unittest.main()
