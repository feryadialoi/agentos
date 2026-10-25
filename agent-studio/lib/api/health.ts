"use client";

import { useQuery } from "@tanstack/react-query";
import { api } from "@/lib/api/client";
import { z } from "zod";

const healthSchema = z.object({ status: z.string(), version: z.string() });

/**
 * Liveness probe against `/health/ready` (public route on the server):
 * drives the connection indicator and the server version label.
 * `0` status code = unreachable.
 */
export function useServerHealth() {
  return useQuery({
    queryKey: ["health"],
    queryFn: async () => {
      try {
        const body = await api("/health/ready", { raw: false });
        return { ok: true, version: healthSchema.parse(body).version } as const;
      } catch (error) {
        return { ok: false, version: undefined, status: error instanceof Error && "status" in error ? (error as { status: number }).status : 0 } as const;
      }
    },
    refetchInterval: 10_000,
    retry: false,
    staleTime: 5_000,
  });
}
