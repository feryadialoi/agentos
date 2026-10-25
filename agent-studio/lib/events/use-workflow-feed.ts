"use client";

/**
 * React binding for the workflow event feed: merges the durable replay
 * (from TanStack Query) with live SSE frames, deduped by seq. All state
 * updates happen inside feed callbacks (never synchronously in the
 * effect body), keyed by workflow id so switching workflows is clean.
 */
"use client";

import { useEffect, useMemo, useState } from "react";
import { WorkflowEventFeed } from "@/lib/events/workflow-stream";
import type { SequencedEvent } from "@/lib/api/types";
import { useWorkflowEvents } from "@/lib/api/hooks";

export function useWorkflowFeed(id: string | null) {
  const replayQuery = useWorkflowEvents(id);
  const [liveById, setLiveById] = useState<Map<string, SequencedEvent[]>>(() => new Map());
  const [modeById, setModeById] = useState<Map<string, "sse" | "polling">>(() => new Map());

  useEffect(() => {
    if (!id) return;
    const feed = new WorkflowEventFeed(id, {
      onEvent: (event) =>
        setLiveById((prev) => {
          const next = new Map(prev);
          next.set(id, [...(prev.get(id) ?? []), event]);
          return next;
        }),
      onModeChange: (mode) =>
        setModeById((prev) => {
          const next = new Map(prev);
          next.set(id, mode);
          return next;
        }),
    });
    // The feed seeds its cursor from the replay snapshot at attach time;
    // replay refetches afterwards do not re-subscribe.
    feed.start(replayQuery.data ?? []);
    return () => feed.close();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id]);

  const events = useMemo(() => {
    if (!id) return [];
    const merged = new Map<number, SequencedEvent>();
    for (const item of replayQuery.data ?? []) merged.set(item.seq, item);
    for (const item of liveById.get(id) ?? []) merged.set(item.seq, item);
    return [...merged.values()].sort((a, b) => a.seq - b.seq);
  }, [id, replayQuery.data, liveById]);

  return { events, mode: id ? (modeById.get(id) ?? "sse") : "sse", loading: replayQuery.isLoading };
}
