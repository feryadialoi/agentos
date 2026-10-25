"use client";

import { useQuery } from "@tanstack/react-query";
import { api } from "@/lib/api/client";
import { z } from "zod";

const healthSchema = z.object({ status: z.string(), version: z.string() });

/**
 * Explicit connection states (v0.12 handoff §5/§7): the UI never claims
 * "offline" before a *completed* probe failed, and never renders loading
 * as empty data.
 *
 * - `checking` — no probe has completed yet (initial render)
 * - `refreshing` — connected; a new probe is in flight
 * - `connected` — the last completed probe answered
 * - `offline` — the last completed probe failed
 * - `unknown` / `degraded` are per-view concerns: a single feature
 *   endpoint failing must not mark the whole server offline.
 */
export type ConnectionState =
  | "checking"
  | "refreshing"
  | "connected"
  | "offline";

export interface ServerHealthResult {
  ok: boolean;
  version?: string;
  /** HTTP status of the failed probe; 0 = unreachable. */
  status?: number;
}

/**
 * Liveness probe against `/health/ready` (public route on the server):
 * drives the connection indicator and the server version label.
 */
export function useServerHealth() {
  return useQuery({
    queryKey: ["health"],
    queryFn: async (): Promise<ServerHealthResult> => {
      try {
        const body = await api("/health/ready", { raw: false });
        return { ok: true, version: healthSchema.parse(body).version };
      } catch (error) {
        return {
          ok: false,
          version: undefined,
          status:
            error instanceof Error && "status" in error
              ? (error as { status: number }).status
              : 0,
        };
      }
    },
    refetchInterval: 10_000,
    retry: false,
    staleTime: 5_000,
  });
}

export function useConnection(): { state: ConnectionState; version?: string } {
  const health = useServerHealth();
  if (health.isPending || (!health.isSuccess && !health.data)) {
    return { state: "checking" };
  }
  const data = health.data;
  if (!data || !data.ok) return { state: "offline" };
  return health.isFetching
    ? { state: "refreshing", version: data.version }
    : { state: "connected", version: data.version };
}

export const connectionLabel: Record<ConnectionState, string> = {
  checking: "checking…",
  refreshing: "connected",
  connected: "connected",
  offline: "offline",
};
