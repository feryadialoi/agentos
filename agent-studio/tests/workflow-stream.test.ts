import { describe, expect, it } from "vitest";
import { WorkflowEventFeed } from "@/lib/events/workflow-stream";
import type { SequencedEvent } from "@/lib/api/types";

/**
 * The feed is the reconnection/deduplication boundary. The Rust SSE
 * source is at-least-once across reconnects (ADR 0004), so duplicate
 * frames must collapse and the cursor must never regress.
 */

class FakeEventSource {
  static instances: FakeEventSource[] = [];
  listeners = new Map<string, ((event: unknown) => void)[]>();
  closed = false;
  constructor(public url: string) {
    FakeEventSource.instances.push(this);
  }
  addEventListener(type: string, handler: (event: unknown) => void) {
    const list = this.listeners.get(type) ?? [];
    list.push(handler);
    this.listeners.set(type, list);
  }
  close() {
    this.closed = true;
  }
  emit(type: string, data: unknown) {
    for (const handler of this.listeners.get(type) ?? []) {
      handler({ data: JSON.stringify(data) });
    }
  }
  fail() {
    for (const handler of this.listeners.get("error") ?? []) handler(new Event("error"));
  }
}

const originalEventSource = globalThis.EventSource;

function installFake(): typeof FakeEventSource {
  (globalThis as { EventSource?: unknown }).EventSource = FakeEventSource;
  FakeEventSource.instances = [];
  return FakeEventSource;
}

describe("WorkflowEventFeed", () => {
  it("deduplicates replay + live overlap by seq", () => {
    const Fake = installFake();
    const received: SequencedEvent[] = [];
    const feed = new WorkflowEventFeed("wf-1", { onEvent: (e) => received.push(e) });
    const replay: SequencedEvent[] = [
      { seq: 1, event: { type: "workflow_started", workflow_id: "wf-1", goal: "g" } as SequencedEvent["event"] },
      { seq: 2, event: { type: "task_assigned", workflow_id: "wf-1", task_id: "t1", agent: "dev", role: "developer" } },
    ];
    feed.start(replay);
    const source = Fake.instances.at(-1)!;
    // Live frame duplicating a replayed seq (subscribe-before-replay overlap).
    source.emit("workflow-event", replay[1]);
    source.emit("workflow-event", { seq: 3, event: { type: "integration_outcome", workflow_id: "wf-1", task_id: "t1", detail: "merged" } });

    expect(received.map((e) => e.seq)).toEqual([1, 2, 3]);
    feed.close();
    (globalThis as { EventSource?: unknown }).EventSource = originalEventSource;
  });

  it("closes the stream on the terminal event and notifies", () => {
    const Fake = installFake();
    let closed = false;
    const feed = new WorkflowEventFeed("wf-1", {
      onEvent: () => {},
      onClosed: () => {
        closed = true;
      },
    });
    feed.start([]);
    const source = Fake.instances.at(-1)!;
    source.emit("workflow-event", {
      seq: 5,
      event: { type: "workflow_terminal", workflow_id: "wf-1", phase: "completed", detail: "delivered" },
    });
    expect(source.closed).toBe(true);
    expect(closed).toBe(true);
    feed.close();
    (globalThis as { EventSource?: unknown }).EventSource = originalEventSource;
  });

  it("falls back to polling after repeated stream failures", async () => {
    const Fake = installFake();
    const modes: string[] = [];
    const feed = new WorkflowEventFeed("wf-1", {
      onEvent: () => {},
      onModeChange: (mode) => modes.push(mode),
    });
    feed.start([]);

    // The server fetch for polling mode is stubbed at the global level.
    const originalFetch = globalThis.fetch;
    globalThis.fetch = (async () =>
      new Response(
        JSON.stringify([
          { seq: 1, event: { type: "workflow_started", workflow_id: "wf-1", goal: "g" } },
        ]),
        { status: 200 },
      )) as typeof fetch;

    // MAX_RECONNECTS failures flips the feed into polling.
    for (let i = 0; i < 7; i++) {
      Fake.instances.at(-1)!.fail();
      // Reconnect timers are backoff-scheduled; flush with real time.
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    // The last failure exceeds MAX_RECONNECTS, entering polling synchronously.
    expect(modes).toContain("polling");
    feed.close();
    globalThis.fetch = originalFetch;
    (globalThis as { EventSource?: unknown }).EventSource = originalEventSource;
  });

  it("carries the replay cursor in the stream URL", () => {
    const Fake = installFake();
    const feed = new WorkflowEventFeed("wf-1", { onEvent: () => {} });
    feed.start([{ seq: 42, event: { type: "workflow_started", workflow_id: "wf-1", goal: "g" } }]);
    const url = Fake.instances.at(-1)!.url;
    expect(url).toContain("afterSeq=42");
    feed.close();
    (globalThis as { EventSource?: unknown }).EventSource = originalEventSource;
  });
});
