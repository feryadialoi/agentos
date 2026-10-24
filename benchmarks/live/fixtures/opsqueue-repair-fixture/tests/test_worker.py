"""Worker state transitions (QSPEC-113)."""

import unittest

from opsqueue import InMemoryStore, Registry, Scheduler, Worker, TaskState
from opsqueue.limits import DEFAULT_RETRY_POLICY, RetryPolicy


def _ok(task):
    return None


def _failure(task, calls):
    calls.append(task.name)
    raise RuntimeError("dependency unavailable")


class WorkerTransitions(unittest.TestCase):
    def test_success_marks_succeeded_and_stop_reruns(self):
        registry = Registry()
        registry.register("resize_image", _ok)
        store = InMemoryStore()
        worker = Worker(store=store, registry=registry)
        task = Scheduler(store=store).enqueue("resize_image", {"src": "a.png"})

        worker.run_one(task)
        self.assertEqual(store.get("resize_image").state, TaskState.SUCCEEDED.value)
        self.assertIsNone(worker.run_one(store.get("resize_image")))

    def test_failure_requeues_until_max_retries_then_dead(self):
        calls = []
        registry = Registry()
        registry.register(
            "push_webhook", lambda t: _failure(t, calls),
            policy=RetryPolicy(max_retries=2),
        )
        store = InMemoryStore()
        worker = Worker(store=store, registry=registry)
        scheduler = Scheduler(store=store)
        scheduler.enqueue("push_webhook", {"url": "https://hooks.example/1"})

        worker.run_one(scheduler.next_ready())
        self.assertEqual(store.get("push_webhook").state, TaskState.QUEUED.value)

        worker.run_one(scheduler.next_ready())
        self.assertEqual(store.get("push_webhook").state, TaskState.DEAD.value)
        self.assertEqual(len(calls), 2)
        self.assertIsNone(worker.run_one(scheduler.next_ready()))
        self.assertEqual(len(calls), 2)

    def test_default_policy_applies_when_none_given(self):
        registry = Registry()
        registry.register("noop", _ok)
        self.assertEqual(registry.policy_for("noop"), DEFAULT_RETRY_POLICY)
        self.assertEqual(registry.names(), ["noop"])
        self.assertFalse(registry.has("missing"))


if __name__ == "__main__":
    unittest.main()
