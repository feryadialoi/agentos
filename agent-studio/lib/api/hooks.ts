/**
 * TanStack Query hooks: one hook per AgentOS server endpoint.
 * Workflows that are still active poll; terminal data is fetched once.
 * Live event deltas arrive through the SSE stream hooks (lib/events),
 * never through full refetches.
 */
"use client";

import { useInfiniteQuery, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "@/lib/api/client";
import {
  approvalDecisionResponseSchema,
  executionSchema,
  auditPageSchema,
  gatewayDeliveryPageSchema,
  gatewayDeliverySchema,
  gatewayHealthSchema,
  gatewaySettingsSchema,
  identitySchema,
  mascotSchema,
  testMessageResponseSchema,
  messageSchema,
  modelRegistrySchema,
  modelEntrySchema,
  modelSchema,
  missionProposalSchema,
  pendingApprovalSchema,
  permissionSchema,
  proposedPlanSchema,
  providerInfoSchema,
  sequencedEventSchema,
  sessionSchema,
  skillDetailSchema,
  skillsListSchema,
  startExecutionResponseSchema,
  startWorkflowResponseSchema,
  toolSchema,
  verifyResultSchema,
  workflowValidationSchema,
  workflowSnapshotSchema,
  workflowSummarySchema,
  workspaceInfoSchema,
  type Execution,
  type GatewayDeliveryState,
  type SequencedEvent,
  type WorkflowSnapshot,
  type WorkflowSummary,
} from "@/lib/api/types";
import { z } from "zod";

export const queryKeys = {
  workflows: ["workflows"] as const,
  workflow: (id: string) => ["workflows", id] as const,
  workflowEvents: (id: string) => ["workflows", id, "events"] as const,
  sessions: ["sessions"] as const,
  session: (id: string) => ["sessions", id] as const,
  execution: (id: string) => ["executions", id] as const,
  permissions: (id: string) => ["executions", id, "permissions"] as const,
  messages: (id: string) => ["sessions", id, "messages"] as const,
  models: ["models"] as const,
  providers: ["providers"] as const,
  tools: ["tools"] as const,
  skills: ["skills"] as const,
  skill: (name: string) => ["skills", name] as const,
  identity: ["identity"] as const,
  mascot: ["mascot"] as const,
  gatewayDeliveries: (state: GatewayDeliveryState | "all") =>
    ["gateway", "deliveries", state] as const,
  gatewaySettings: ["gateway", "settings"] as const,
  gatewayHealth: ["gateway", "health"] as const,
  gatewayAudit: ["gateway", "audit"] as const,
};

function isTerminalPhase(phase: WorkflowSummary["phase"]): boolean {
  return phase === "completed" || phase === "failed" || phase === "cancelled";
}

// ---------------------------------------------------------------- workflows

export function useWorkflows() {
  return useQuery<WorkflowSummary[]>({
    queryKey: queryKeys.workflows,
    queryFn: async () =>
      z.array(workflowSummarySchema).parse(await api("/api/v1/workflows")),
    // The list endpoint has no long-poll; refresh while anything runs.
    refetchInterval: (query) =>
      (query.state.data ?? []).some((w) => !isTerminalPhase(w.phase)) ? 3000 : false,
  });
}

export function useWorkflow(id: string | null) {
  return useQuery<WorkflowSnapshot>({
    queryKey: queryKeys.workflow(id ?? "none"),
    queryFn: async () => workflowSnapshotSchema.parse(await api(`/api/v1/workflows/${id}`)),
    enabled: Boolean(id),
    refetchInterval: (query) => {
      const data = query.state.data;
      if (!data) return 3000;
      // Snapshots are small and authoritative for task state; the SSE
      // stream carries events, and this reconciles every few seconds.
      return isTerminalPhase(data.phase) ? false : 3000;
    },
  });
}

export function useWorkflowEvents(id: string | null) {
  return useQuery<SequencedEvent[]>({
    queryKey: queryKeys.workflowEvents(id ?? "none"),
    queryFn: async () => {
      const raw = (await api<unknown[]>(`/api/v1/workflows/${id}/events`)) ?? [];
      // Parse per event: one malformed frame must not blind the whole
      // feed (shape drift shows up as a dropped frame in the console,
      // not as a dead workflow page).
      const frames: SequencedEvent[] = [];
      for (const item of raw) {
        const parsed = sequencedEventSchema.safeParse(item);
        if (parsed.success) frames.push(parsed.data);
        else console.warn("workflow event failed schema; dropped", parsed.error.issues[0]);
      }
      return frames;
    },
    enabled: Boolean(id),
    staleTime: 2000,
    // The SSE transport can be buffered by intermediate proxies (dev
    // rewrites); the durable replay is the always-available liveness
    // path and the feed dedupes it against SSE frames by seq.
    refetchInterval: 3000,
  });
}

export function useStartWorkflow() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (body: {
      team: unknown;
      plan: unknown;
      workspace?: string;
    }) =>
      startWorkflowResponseSchema.parse(
        await api("/api/v1/workflows", { method: "POST", body }),
      ),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: queryKeys.workflows });
    },
  });
}

export function useCancelWorkflow(id: string) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async () =>
      api(`/api/v1/workflows/${id}/cancel`, { method: "POST", body: {} }),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: queryKeys.workflow(id) });
      void client.invalidateQueries({ queryKey: queryKeys.workflows });
    },
  });
}

export function useDecideApproval(id: string) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async ({ fingerprint, approved, reason }: { fingerprint: string; approved: boolean; reason?: string }) =>
      approvalDecisionResponseSchema.parse(
        await api(`/api/v1/workflows/${id}/approvals/${fingerprint}`, {
          method: "POST",
          body: reason ? { approved, reason } : { approved },
        }),
      ),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: queryKeys.workflow(id) });
      void client.invalidateQueries({ queryKey: queryKeys.workflowEvents(id) });
      void client.invalidateQueries({ queryKey: queryKeys.workflows });
    },
  });
}

// ---------------------------------------------------------------- sessions / executions (single-agent surface)

export function useSessions() {
  return useQuery({
    queryKey: queryKeys.sessions,
    queryFn: async () => z.array(sessionSchema).parse(await api("/api/v1/sessions")),
  });
}

export function useSessionMessages(id: string | null) {
  return useQuery({
    queryKey: queryKeys.messages(id ?? "none"),
    queryFn: async () => {
      const body = await api(`/api/v1/sessions/${id}/messages`);
      return z.object({ messages: z.array(messageSchema) }).parse(body).messages;
    },
    enabled: Boolean(id),
  });
}

export function useExecution(id: string | null) {
  return useQuery<Execution>({
    queryKey: queryKeys.execution(id ?? "none"),
    queryFn: async () => executionSchema.parse(await api(`/api/v1/executions/${id}`)),
    enabled: Boolean(id),
    refetchInterval: (query) => {
      const status = query.state.data?.status;
      return status === "queued" || status === "running" ? 2000 : false;
    },
  });
}

export function usePermissions(executionId: string | null) {
  return useQuery({
    queryKey: queryKeys.permissions(executionId ?? "none"),
    queryFn: async () => {
      const body = await api(`/api/v1/executions/${executionId}/permissions`);
      return z
        .object({ permissions: z.array(permissionSchema) })
        .parse(body).permissions;
    },
    enabled: Boolean(executionId),
    refetchInterval: (query) => {
      const pending = (query.state.data ?? []).some((p) => p.state === "asked");
      return pending ? 2000 : false;
    },
  });
}

export function useStartSession() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (title: string) =>
      sessionSchema.parse(await api("/api/v1/sessions", { method: "POST", body: { title } })),
    onSuccess: () => void client.invalidateQueries({ queryKey: queryKeys.sessions }),
  });
}

export function useStartExecution(sessionId: string) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async ({ input, idempotencyKey }: { input: string; idempotencyKey: string }) =>
      startExecutionResponseSchema.parse(
        await api(`/api/v1/sessions/${sessionId}/executions`, {
          method: "POST",
          body: { input: { kind: "text", content: input } },
          idempotencyKey,
        }),
      ),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: queryKeys.sessions });
      void client.invalidateQueries({ queryKey: queryKeys.session(sessionId) });
    },
  });
}

export function useCancelExecution() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (id: string) =>
      api(`/api/v1/executions/${id}/cancel`, { method: "POST", body: {} }),
    onSuccess: (_data, id) => {
      void client.invalidateQueries({ queryKey: queryKeys.execution(id) });
    },
  });
}

// ---------------------------------------------------------------- platform metadata

export function useModels() {
  return useQuery({
    queryKey: queryKeys.models,
    queryFn: async () => z.array(modelSchema).parse(await api("/api/v1/models")),
    staleTime: 60_000,
  });
}

export function useProviders() {
  return useQuery({
    queryKey: queryKeys.providers,
    queryFn: async () => z.array(providerInfoSchema).parse(await api("/api/v1/providers")),
    staleTime: 15_000,
  });
}

// ---------------------------------------------------------------- provider + model registry (v0.12)

export function useModelRegistry() {
  return useQuery({
    queryKey: ["models", "registry"],
    queryFn: async () => modelRegistrySchema.parse(await api("/api/v1/models/registry")),
    staleTime: 10_000,
  });
}

export function useUpsertModel() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (entry: {
      provider: string;
      model: string;
      enabled: boolean;
      alias?: string | null;
      purposes?: string[];
      contextWindow?: number | null;
    }) =>
      modelEntrySchema.parse(
        await api("/api/v1/models/registry", {
          method: "PUT",
          body: {
            provider: entry.provider,
            model: entry.model,
            enabled: entry.enabled,
            alias: entry.alias ?? null,
            purposes: entry.purposes ?? [],
            contextWindow: entry.contextWindow ?? null,
          },
        }),
      ),
    onSuccess: () => void client.invalidateQueries({ queryKey: ["models", "registry"] }),
  });
}

export function useRemoveModel() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async ({ provider, model }: { provider: string; model: string }) =>
      api<{ removed: boolean }>(
        `/api/v1/models/registry/${encodeURIComponent(provider)}/${encodeURIComponent(model)}`,
        { method: "DELETE" },
      ),
    onSuccess: () => void client.invalidateQueries({ queryKey: ["models", "registry"] }),
  });
}

export function useVerifyProvider() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async ({ name, model }: { name: string; model?: string | null }) =>
      verifyResultSchema.parse(
        await api(`/api/v1/providers/${encodeURIComponent(name)}/verify`, {
          method: "POST",
          body: { model: model ?? null },
        }),
      ),
    onSuccess: () => void client.invalidateQueries({ queryKey: queryKeys.providers }),
  });
}

export function useVerifyModel() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async ({ provider, model }: { provider: string; model: string }) =>
      api<{ provider: string; model: string; verifyStatus: string; verifiedAtMs: number; detail?: string | null }>(
        `/api/v1/models/registry/${encodeURIComponent(provider)}/${encodeURIComponent(model)}/verify`,
        { method: "POST", body: {} },
      ),
    onSuccess: () => void client.invalidateQueries({ queryKey: ["models", "registry"] }),
  });
}

export function useUpsertProvider() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (body: {
      name: string;
      kind: string;
      baseUrl?: string | null;
      credential?: { apiKeyEnv?: string; apiKey?: string } | null;
      headers?: Record<string, string>;
      capabilities?: Record<string, unknown>;
      enabled?: boolean;
    }) => api("/api/v1/providers", { method: "POST", body }),
    onSuccess: () => void client.invalidateQueries({ queryKey: queryKeys.providers }),
  });
}

export function useRemoveProvider() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (name: string) =>
      api<{ removed: boolean }>(`/api/v1/providers/${encodeURIComponent(name)}`, {
        method: "DELETE",
        body: {},
      }),
    onSuccess: () => void client.invalidateQueries({ queryKey: queryKeys.providers }),
  });
}

// ---------------------------------------------------------------- canonical approvals (v0.12)

/**
 * The one pending-approval source: the server's cross-workflow
 * aggregation endpoint. Mission Control, the Approval Inbox, and
 * workflow detail all read this, so counts cannot disagree.
 */
export function usePendingApprovals() {
  return useQuery({
    queryKey: ["approvals", "pending"],
    queryFn: async () =>
      z.array(pendingApprovalSchema).parse(await api("/api/v1/approvals")),
    refetchInterval: 3000,
  });
}

// ---------------------------------------------------------------- gateway outbound queue (v0.13)

/** One page of outbox rows (newest first) plus counts for every state. */
export function useGatewayDeliveries(state: GatewayDeliveryState | "all", limit = 100) {
  const query = new URLSearchParams({ limit: String(limit) });
  if (state !== "all") query.set("state", state);
  return useQuery({
    queryKey: queryKeys.gatewayDeliveries(state),
    queryFn: async () =>
      gatewayDeliveryPageSchema.parse(await api(`/api/v1/gateway/deliveries?${query.toString()}`)),
    refetchInterval: 5000,
  });
}

/** Dead -> pending with attempts reset; the worker sends it next. */
export function useRetryGatewayDelivery() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (id: number) =>
      gatewayDeliverySchema.parse(
        await api(`/api/v1/gateway/deliveries/${id}/retry`, { method: "POST" }),
      ),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: ["gateway", "deliveries"] });
    },
  });
}

/** Removes a dead row (the server refuses any other state with 409). */
export function useDeleteGatewayDelivery() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (id: number) => {
      await api(`/api/v1/gateway/deliveries/${id}`, { method: "DELETE" });
      return id;
    },
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: ["gateway", "deliveries"] });
    },
  });
}

// ---------------------------------------------------------------- gateway settings (v0.13, read-only)

/** Effective gateway settings (secrets only as configured flags). */
export function useGatewaySettings() {
  return useQuery({
    queryKey: queryKeys.gatewaySettings,
    queryFn: async () => gatewaySettingsSchema.parse(await api("/api/v1/gateway/settings")),
  });
}

/** Live transport, command sync, outbox counts and notifier state. */
export function useGatewayHealth() {
  return useQuery({
    queryKey: queryKeys.gatewayHealth,
    queryFn: async () => gatewayHealthSchema.parse(await api("/api/v1/gateway/health")),
    refetchInterval: 10_000,
  });
}

/** Gateway audit rows, newest first, paged with the server's `nextBefore` cursor. */
export function useGatewayAudit(pageSize = 25) {
  return useInfiniteQuery({
    queryKey: queryKeys.gatewayAudit,
    initialPageParam: null as number | null,
    queryFn: async ({ pageParam }) => {
      const query = new URLSearchParams({ category: "gateway", limit: String(pageSize) });
      if (pageParam != null) query.set("before", String(pageParam));
      return auditPageSchema.parse(await api(`/api/v1/audit?${query.toString()}`));
    },
    getNextPageParam: (page) => page.nextBefore,
  });
}

/** Queues a test message for the notify channel through the outbox. */
export function useSendGatewayTestMessage() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (text: string) =>
      testMessageResponseSchema.parse(
        await api("/api/v1/gateway/test-message", {
          method: "POST",
          body: text.trim() ? { text } : {},
        }),
      ),
    onSuccess: () => {
      void client.invalidateQueries({ queryKey: ["gateway"] });
    },
  });
}

// ---------------------------------------------------------------- validation (v0.12)

export function useValidateWorkflow() {
  return useMutation({
    mutationFn: async (body: { team: unknown; plan: unknown; workspace?: string }) =>
      workflowValidationSchema.parse(await api("/api/v1/workflows/validate", { method: "POST", body })),
  });
}

export function useValidateWorkspace() {
  return useMutation({
    mutationFn: async (path: string) =>
      workspaceInfoSchema.parse(
        await api("/api/v1/workspaces/validate", { method: "POST", body: { path } }),
      ),
  });
}

export function useProposePlan() {
  return useMutation({
    mutationFn: async (body: {
      team: unknown;
      goal: string;
      constraints?: string;
      definitionOfDone?: string;
      files?: string;
      maxTasks?: number;
      model?: string;
    }) => proposedPlanSchema.parse(await api("/api/v1/workflows/propose", { method: "POST", body })),
  });
}

/**
 * The DEFAULT authoring flow: one server call drafts the team AND the
 * plan from the mission text; the review screen is the human approval.
 */
export function useProposeMission() {
  return useMutation({
    mutationFn: async (body: {
      goal: string;
      constraints?: string;
      definitionOfDone?: string;
      files?: string;
      maxTasks?: number;
      model?: string;
    }) => missionProposalSchema.parse(await api("/api/v1/mission/propose", { method: "POST", body })),
  });
}

export function useTools() {
  return useQuery({
    queryKey: queryKeys.tools,
    queryFn: async () => z.array(toolSchema).parse(await api("/api/v1/tools")),
    staleTime: 60_000,
  });
}

export function useSkills() {
  return useQuery({
    queryKey: queryKeys.skills,
    queryFn: async () => skillsListSchema.parse(await api("/api/v1/skills")),
  });
}

export function useSkill(name: string | null) {
  return useQuery({
    queryKey: queryKeys.skill(name ?? "none"),
    queryFn: async () => skillDetailSchema.parse(await api(`/api/v1/skills/${name}`)),
    enabled: Boolean(name),
  });
}

// ---------------------------------------------------------------- identity

/**
 * Active companion identity. Fetched once per session (a change requires
 * a server restart); failure keeps the query in error state and UIs
 * render their neutral placeholder.
 */
export function useIdentity() {
  return useQuery({
    queryKey: queryKeys.identity,
    queryFn: async () => identitySchema.parse(await api("/api/v1/identity")),
    staleTime: Infinity,
    retry: 1,
  });
}

/**
 * The color of the operator's dragon, for the logo. Asked again when the
 * person comes back to this window: it is changed in the terminal chat.
 */
export function useMascot() {
  return useQuery({
    queryKey: queryKeys.mascot,
    queryFn: async () => mascotSchema.parse(await api("/api/v1/mascot")),
    refetchOnWindowFocus: true,
  });
}
