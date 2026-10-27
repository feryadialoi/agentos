"use client";

import { useSyncExternalStore } from "react";

const subscribe = () => () => {};

/**
 * True only after hydration completed. Use it to gate client-only state
 * (e.g. next-themes' resolvedTheme) that would otherwise differ between
 * the server render and the first client render — the source of the
 * Settings-page button className mismatch (v0.12 §5). The server
 * snapshot renders `false`, the client snapshot `true`, with no effect
 * and no cascading render.
 */
export function useMounted(): boolean {
  return useSyncExternalStore(
    subscribe,
    () => true,
    () => false,
  );
}
