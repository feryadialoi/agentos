/**
 * Workflow event streaming.
 *
 * Transport: `GET /api/v1/workflows/{id}/events/stream` (SSE). The
 * server replays durably from the `Last-Event-ID` cursor, then tails
 * the live bus; a terminal event closes the stream. Frames carry
 * `{seq, event}` with the same shape as the JSON replay endpoint, so
 * one parser covers both.
 *
 * Delivery semantics (matching ADR 0004 / the execution SSE source):
 * SSE is at-least-once across reconnects — every frame is deduped by
 * seq, and a reconnect re-syncs from the JSON replay endpoint when the
 * stream cannot be established at all (proxy restrictions, server
 * without the v0.11 surface).
 */
"use client";

import { resolveUrl, authHeaders } from "@/lib/api/client";
import type { SequencedEvent, WorkflowEvent } from "@/lib/api/types";

export interface WorkflowStreamHandle {
  close: () => void;
}

export interface WorkflowStreamCallbacks {
  /** Called for every new (seq-unique) event, in arrival order. */
  onEvent: (event: SequencedEvent) => void;
  /** Stream closed cleanly by the server (terminal event delivered). */
  onClosed?: () => void;
  /** Fell back from SSE to polling (informational for the UI badge). */
  onModeChange?: (mode: "sse" | "polling") => void;
  onError?: (error: unknown) => void;
}

export class WorkflowEventFeed {
  private readonly workflowId: string;
  private readonly callbacks: WorkflowStreamCallbacks;
  private cursor = 0;
  private seen = new Set<number>();
  private source: EventSource | null = null;
  private pollTimer: ReturnType<typeof setInterval> | null = null;
  private closedByTerminal = false;
  private mode: "sse" | "polling" = "sse";
  private reconnectAttempts = 0;
  private static readonly MAX_RECONNECTS = 6;
  private static readonly POLL_MS = 2000;

  constructor(workflowId: string, callbacks: WorkflowStreamCallbacks) {
    this.workflowId = workflowId;
    this.callbacks = callbacks;
  }

  /** Starts live tailing; `replay` seeds the cursor from prior events. */
  start(replay: SequencedEvent[]): WorkflowStreamHandle {
    for (const item of replay) this.record(item);
    this.openStream();
    return { close: () => this.close() };
  }

  private record(item: SequencedEvent): boolean {
    if (this.seen.has(item.seq)) return false;
    this.seen.add(item.seq);
    if (item.seq > this.cursor) this.cursor = item.seq;
    this.callbacks.onEvent(item);
    return true;
  }

  private openStream() {
    if (typeof window === "undefined") return;
    // EventSource cannot carry headers; the cursor rides the URL and the
    // token rides the query when configured (server accepts bearer via
    // header only — for authenticated deployments the Studio proxy
    // injects the header; direct mode relies on an unauthenticated
    // loopback server. See README "Connection".)
    const url = new URL(resolveUrl(`/api/v1/workflows/${this.workflowId}/events/stream`), window.location.origin);
    url.searchParams.set("afterSeq", String(this.cursor));
    if (this.cursor > 0) url.searchParams.set("lastEventId", String(this.cursor));

    const source = new EventSource(url.toString());
    this.source = source;

    source.addEventListener("workflow-event", (message) => {
      this.reconnectAttempts = 0;
      try {
        const frame = JSON.parse((message as MessageEvent<string>).data) as SequencedEvent;
        const fresh = { seq: frame.seq, event: frame.event as WorkflowEvent };
        this.record(fresh);
        if (fresh.event.type === "workflow_terminal") {
          this.closedByTerminal = true;
          this.close();
          this.callbacks.onClosed?.();
        }
      } catch (error) {
        this.callbacks.onError?.(error);
      }
    });

    source.addEventListener("error", () => {
      if (this.closedByTerminal) return;
      source.close();
      this.source = null;
      this.reconnectAttempts += 1;
      if (this.reconnectAttempts <= WorkflowEventFeed.MAX_RECONNECTS) {
        // Backoff reconnect: the server replays from the cursor on
        // attach, so nothing is lost between attempts.
        setTimeout(() => this.openStream(), Math.min(1000 * 2 ** (this.reconnectAttempts - 1), 8000));
      } else {
        this.startPolling();
      }
    });
  }

  /** Fallback: merge the JSON replay endpoint on an interval. */
  private startPolling() {
    if (this.mode !== "sse") return;
    this.mode = "polling";
    this.callbacks.onModeChange?.("polling");
    const tick = async () => {
      try {
        const response = await fetch(resolveUrl(`/api/v1/workflows/${this.workflowId}/events`), {
          headers: authHeaders(),
          cache: "no-store",
        });
        if (!response.ok) return;
        const frames = (await response.json()) as SequencedEvent[];
        for (const frame of frames) {
          this.record(frame);
          if (frame.event.type === "workflow_terminal") {
            this.close();
            this.callbacks.onClosed?.();
            return;
          }
        }
      } catch (error) {
        this.callbacks.onError?.(error);
      }
    };
    void tick();
    this.pollTimer = setInterval(() => void tick(), WorkflowEventFeed.POLL_MS);
  }

  get transport(): "sse" | "polling" {
    return this.mode;
  }

  close() {
    this.source?.close();
    this.source = null;
    if (this.pollTimer) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
  }
}
