/**
 * Typed contracts for the AgentOS server HTTP surface (v0.11).
 *
 * Every shape mirrors the Rust wire format exactly:
 * - `/api/v1` single-agent DTOs are camelCase (agentos-server/src/routes.rs).
 * - Team-domain events are snake_case internally-tagged serde enums
 *   (crates/agentos-team/src/events.rs, comm.rs, state.rs).
 * - Sequence numbers are monotonic but *gapped*: the counter is shared
 *   with the transitions/messages audit streams.
 */
import { z } from "zod";

// ---------------------------------------------------------------- shared

export const taskStateSchema = z.enum([
  "pending",
  "ready",
  "assigned",
  "running",
  "blocked",
  "failed",
  "completed",
  "cancelled",
]);
export type TaskState = z.infer<typeof taskStateSchema>;

export const workflowPhaseSchema = z.enum([
  "planning",
  "execution",
  "delivery",
  "completed",
  "failed",
  "cancelled",
]);
export type WorkflowPhase = z.infer<typeof workflowPhaseSchema>;

// ---------------------------------------------------------------- sessions / executions

export const sessionSchema = z.object({
  id: z.string(),
  title: z.string(),
  createdAtMs: z.number(),
  updatedAtMs: z.number(),
  messageCount: z.number(),
});
export type Session = z.infer<typeof sessionSchema>;

export const executionErrorSchema = z.object({
  code: z.string(),
  message: z.string(),
  detail: z.string().nullable().optional(),
  retryable: z.boolean(),
});

export const executionSchema = z.object({
  executionId: z.string(),
  sessionId: z.string(),
  status: z.string(),
  model: z.string().nullable().optional(),
  createdAtMs: z.number(),
  startedAtMs: z.number().nullable().optional(),
  finishedAtMs: z.number().nullable().optional(),
  turns: z.number().nullable().optional(),
  toolCalls: z.number().nullable().optional(),
  inputTokens: z.number().nullable().optional(),
  outputTokens: z.number().nullable().optional(),
  finalText: z.string().nullable().optional(),
  errorClass: z.string().nullable().optional(),
  error: executionErrorSchema.nullable().optional(),
  cancelReason: z.string().nullable().optional(),
  eventsUrl: z.string().optional(),
});
export type Execution = z.infer<typeof executionSchema>;

export const startExecutionResponseSchema = z.object({
  executionId: z.string(),
  sessionId: z.string(),
  status: z.string(),
  eventsUrl: z.string(),
});

export const permissionSchema = z.object({
  id: z.string(),
  executionId: z.string(),
  sessionId: z.string(),
  tool: z.string(),
  input: z.unknown(),
  sideEffect: z.string(),
  state: z.string(),
  createdAtMs: z.number(),
  decidedAtMs: z.number().nullable().optional(),
});
export type Permission = z.infer<typeof permissionSchema>;

export const messageSchema = z.object({
  role: z.string(),
  text: z.string(),
});

// ---------------------------------------------------------------- providers / models / tools

export const modelSchema = z.object({ provider: z.string(), model: z.string() });
export const providerSchema = z.object({
  name: z.string(),
  kind: z.string(),
  baseUrl: z.string().optional(),
});
export const toolSchema = z.object({ name: z.string(), description: z.string() });

// ---------------------------------------------------------------- identity

/**
 * Active companion identity (v0.12; read-only). Presentation-only data:
 * the server's schema version, content hash, avatar location, and the
 * per-channel presentation profile the deployment configured. A
 * `fallback` status means the built-in neutral identity is active and
 * `diagnostics` explains why the configured package was refused.
 */
export const identitySchema = z.object({
  id: z.string(),
  name: z.string(),
  displayName: z.string(),
  role: z.string(),
  pronouns: z.string().nullable().optional(),
  schemaVersion: z.number().int(),
  version: z.string(),
  status: z.enum(["active", "fallback"]),
  diagnostics: z
    .array(
      z.object({
        code: z.string(),
        message: z.string(),
        field: z.string().optional(),
      }),
    )
    .optional(),
  appearance: z.object({
    avatarUrl: z.string(),
    altText: z.string(),
    primaryColor: z.string(),
    accentColor: z.string(),
  }),
  channels: z.record(z.string(), z.unknown()).optional(),
});
export type Identity = z.infer<typeof identitySchema>;

/** `mascotColor` of the configuration; null when none is chosen. */
export const mascotSchema = z.object({ color: z.string().nullable() });

// ---------------------------------------------------------------- workflows

export const workflowSummarySchema = z.object({
  id: z.string(),
  name: z.string().nullable().optional(),
  goal: z.string(),
  phase: workflowPhaseSchema,
  updatedAtMs: z.number(),
});
export type WorkflowSummary = z.infer<typeof workflowSummarySchema>;

export const workflowTaskSchema = z.object({
  id: z.string(),
  title: z.string(),
  role: z.string(),
  deps: z.array(z.string()).default([]),
  state: taskStateSchema,
  assignedTo: z.string().nullable().optional(),
  attempts: z.number(),
  reworkRounds: z.number(),
  integrated: z.boolean(),
  detail: z.string().nullable().optional(),
});
export type WorkflowTask = z.infer<typeof workflowTaskSchema>;

export const workflowMetricsSchema = z.object({
  turns: z.number(),
  tool_calls: z.number(),
  input_tokens: z.number(),
  output_tokens: z.number(),
  task_executions: z.number(),
  rework_rounds: z.number(),
  conflicts: z.number(),
  duration_ms: z.number(),
});
export type WorkflowMetrics = z.infer<typeof workflowMetricsSchema>;

// Wire shape of the durable delivery report (snake_case, verbatim from
// the engine's WorkflowReport serialization).
export const workflowReportSchema = z.object({
  goal: z.string(),
  phase: workflowPhaseSchema,
  changed_files: z.array(z.string()),
  diff_stat: z.string().nullable().optional(),
  tasks: z.array(
    z.object({
      task_id: z.string(),
      state: taskStateSchema,
      attempts: z.number(),
      rework_rounds: z.number(),
      integrated: z.boolean(),
      detail: z.string(),
    }),
  ),
  gates: z.array(
    z.object({
      gate: z.string(),
      verdict: z.string(),
      round: z.number(),
      at_ms: z.number().optional(),
      evidence: z.unknown(),
    }),
  ),
  unresolved: z.array(z.string()),
  metrics: workflowMetricsSchema,
  integration_tip: z.string().nullable().optional(),
});
export type WorkflowReport = z.infer<typeof workflowReportSchema>;

export const workflowSnapshotSchema = z.object({
  id: z.string(),
  goal: z.string(),
  phase: workflowPhaseSchema,
  tasks: z.array(workflowTaskSchema),
  report: workflowReportSchema.nullable().optional(),
});
export type WorkflowSnapshot = z.infer<typeof workflowSnapshotSchema>;

// ---------------------------------------------------------------- team-domain events

const agentMessageSchema = z.object({
  id: z.string(),
  workflowId: z.string(),
  kind: z.string(),
  from: z.string(),
  to: z.string(),
  taskId: z.string().nullable().optional(),
  correlationId: z.string(),
  createdAtMs: z.number(),
  payload: z.record(z.string(), z.unknown()),
});
export type AgentMessage = z.infer<typeof agentMessageSchema>;

export const workflowEventSchema = z.union([
  z.object({ type: z.literal("workflow_started"), workflow_id: z.string(), goal: z.string() }),
  z.object({
    type: z.literal("workflow_phase_changed"),
    workflow_id: z.string(),
    from: workflowPhaseSchema,
    to: workflowPhaseSchema,
    reason: z.string(),
  }),
  z.object({
    type: z.literal("workflow_terminal"),
    workflow_id: z.string(),
    phase: workflowPhaseSchema,
    detail: z.string(),
  }),
  z.object({
    type: z.literal("task_transition"),
    workflow_id: z.string(),
    task_id: z.string(),
    from: taskStateSchema,
    to: taskStateSchema,
    reason: z.string(),
  }),
  z.object({
    type: z.literal("task_assigned"),
    workflow_id: z.string(),
    task_id: z.string(),
    agent: z.string(),
    role: z.string(),
  }),
  z.object({
    type: z.literal("message_recorded"),
    workflow_id: z.string(),
    message: agentMessageSchema,
  }),
  z.object({
    type: z.literal("gate_evaluated"),
    workflow_id: z.string(),
    gate: z.string(),
    verdict: z.string(),
    round: z.number(),
    evidence: z.unknown(),
  }),
  z.object({
    type: z.literal("integration_outcome"),
    workflow_id: z.string(),
    task_id: z.string(),
    detail: z.string(),
  }),
  z.object({
    type: z.literal("rework_scheduled"),
    workflow_id: z.string(),
    task_id: z.string(),
    round: z.number(),
    reason: z.string(),
  }),
  z.object({ type: z.literal("recovery_interrupted"), workflow_id: z.string(), task_id: z.string() }),
  z.object({
    type: z.literal("approval_requested"),
    workflow_id: z.string(),
    fingerprint: z.string(),
    action: z.string(),
  }),
  z.object({
    type: z.literal("approval_decided"),
    workflow_id: z.string(),
    fingerprint: z.string(),
    approved: z.boolean(),
    authority: z.string(),
    // True when nobody decided: the workflow was cancelled while the
    // request was parked. Absent on events recorded before the flag.
    cancelled: z.boolean().optional(),
  }),
]);
export type WorkflowEvent = z.infer<typeof workflowEventSchema>;

export const sequencedEventSchema = z.object({
  seq: z.number(),
  event: workflowEventSchema,
});
export type SequencedEvent = z.infer<typeof sequencedEventSchema>;

// ---------------------------------------------------------------- approvals

export const approvalDecisionResponseSchema = z.object({
  fingerprint: z.string(),
  actionKind: z.string(),
  approved: z.boolean(),
  authority: z.string(),
});

// ---------------------------------------------------------------- skills (read-only surface)

export const skillMetadataSchema = z.object({
  name: z.string(),
  description: z.string(),
  source: z.string(),
  license: z.string().nullable().optional(),
  allowedTools: z.array(z.string()),
  skillMdPath: z.string(),
  root: z.string(),
  warnings: z.array(z.string()),
  shadowedBy: z.string().nullable().optional(),
  shadows: z.array(z.string()),
});
export type SkillMetadata = z.infer<typeof skillMetadataSchema>;

export const skillsListSchema = z.object({
  skills: z.array(skillMetadataSchema),
  invalid: z.array(
    z.object({
      identity: z.string(),
      path: z.string(),
      source: z.string(),
      error: z.string(),
    }),
  ),
});
export type SkillsList = z.infer<typeof skillsListSchema>;

export const skillDetailSchema = skillMetadataSchema.extend({ body: z.string() });
export type SkillDetail = z.infer<typeof skillDetailSchema>;

// ---------------------------------------------------------------- provider + model registry (v0.12)

export const credentialInfoSchema = z.object({
  source: z.enum(["env", "stored", "none"]),
  env: z.string().nullable().optional(),
  hint: z.string().nullable().optional(),
});
export type CredentialInfo = z.infer<typeof credentialInfoSchema>;

export const verifyStateSchema = z.object({
  status: z.string(),
  checkedAtMs: z.number(),
  detail: z.string().nullable().optional(),
});
export type VerifyState = z.infer<typeof verifyStateSchema>;

export const modelsSummarySchema = z.object({
  total: z.number(),
  enabled: z.number(),
  verified: z.number(),
});
export type ModelsSummary = z.infer<typeof modelsSummarySchema>;

export const providerInfoSchema = z.object({
  name: z.string(),
  kind: z.string(),
  baseUrl: z.string().nullable().optional(),
  source: z.enum(["config", "registry"]),
  enabled: z.boolean(),
  credential: credentialInfoSchema,
  verification: verifyStateSchema.nullable().optional(),
  models: modelsSummarySchema,
});
export type ProviderInfo = z.infer<typeof providerInfoSchema>;

export const modelEntrySchema = z.object({
  provider: z.string(),
  model: z.string(),
  alias: z.string().nullable().optional(),
  enabled: z.boolean(),
  purposes: z.array(z.string()),
  contextWindow: z.number().nullable().optional(),
  /** verified | discovered | failed | unknown */
  verifyStatus: z.string(),
  verifiedAtMs: z.number().nullable().optional(),
  verifyDetail: z.string().nullable().optional(),
});
export type ModelEntry = z.infer<typeof modelEntrySchema>;

export const modelRegistrySchema = z.object({
  defaults: z.object({
    defaultModel: z.string().nullable().optional(),
    fallbackModel: z.string().nullable().optional(),
  }),
  models: z.array(modelEntrySchema),
});
export type ModelRegistry = z.infer<typeof modelRegistrySchema>;

export const verifyResultSchema = z.object({
  name: z.string(),
  status: z.string(),
  checkedAtMs: z.number(),
  detail: z.string().nullable().optional(),
  models: z.array(z.string()).nullable().optional(),
  model: z.string().nullable().optional(),
});
export type VerifyResult = z.infer<typeof verifyResultSchema>;

// ---------------------------------------------------------------- canonical approvals (v0.12)

export const pendingApprovalSchema = z.object({
  workflowId: z.string(),
  workflowName: z.string().nullable().optional(),
  workflowGoal: z.string().nullable().optional(),
  workflowPhase: z.string().nullable().optional(),
  fingerprint: z.string(),
  actionKind: z.string(),
  action: z.unknown(),
  requestedAtMs: z.number(),
});
export type PendingApproval = z.infer<typeof pendingApprovalSchema>;

// ---------------------------------------------------------------- gateway outbound queue (v0.13)

/** `held`: kept back by quiet hours; `digested`: folded into a digest row. */
export const gatewayDeliveryStates = [
  "pending",
  "sending",
  "held",
  "delivered",
  "digested",
  "dead",
] as const;
export const gatewayDeliveryStateSchema = z.enum(gatewayDeliveryStates);
export type GatewayDeliveryState = z.infer<typeof gatewayDeliveryStateSchema>;

export const gatewayDeliverySchema = z.object({
  id: z.number(),
  createdMs: z.number(),
  /** attention | permission | mcp_auth | chat_chunk | digest */
  kind: z.string(),
  severity: z.string(),
  channelId: z.string(),
  threadId: z.string().nullable().optional(),
  state: gatewayDeliveryStateSchema,
  attempts: z.number(),
  nextAttemptMs: z.number(),
  lastError: z.string().nullable().optional(),
  deliveredMs: z.number().nullable().optional(),
  providerMessageId: z.string().nullable().optional(),
  /** For a digested row: the digest row that carries it. */
  digestId: z.number().nullable().optional(),
  summary: z.string().nullable().optional(),
});
export type GatewayDelivery = z.infer<typeof gatewayDeliverySchema>;

export const gatewayDeliveryPageSchema = z.object({
  items: z.array(gatewayDeliverySchema),
  counts: z.record(z.string(), z.number()),
});
export type GatewayDeliveryPage = z.infer<typeof gatewayDeliveryPageSchema>;

// ---------------------------------------------------------------- gateway settings (v0.13, read-only)

const notConfiguredSchema = z.object({ configured: z.literal(false) });

export const gatewaySubscriptionSchema = z.object({
  event: z.string(),
  label: z.string(),
  severity: z.string(),
  /** What quiet hours do with this event: sent anyway, or held for the digest. */
  quietHours: z.enum(["immediate", "held"]),
});
export type GatewaySubscription = z.infer<typeof gatewaySubscriptionSchema>;

export const gatewayUserBindingSchema = z.object({
  installationId: z.string().nullable(),
  externalUserId: z.string(),
  principal: z.string(),
});
export type GatewayUserBinding = z.infer<typeof gatewayUserBindingSchema>;

export const gatewaySettingsSchema = z.discriminatedUnion("configured", [
  notConfiguredSchema,
  z.object({
    configured: z.literal(true),
    provider: z.string(),
    install: z.object({
      applicationId: z.string().nullable(),
      transport: z.string(),
      /** Secrets are reported as configured or not; their values never leave the server. */
      botToken: z.object({ configured: z.boolean() }),
      publicKey: z.object({ configured: z.boolean() }),
      studioBaseUrl: z.string().nullable(),
    }),
    access: z.object({
      guildAllowlist: z.array(z.string()),
      channelAllowlist: z.array(z.string()),
      chatChannels: z.array(z.string()),
      busyInputMode: z.string(),
      userBindings: z.array(gatewayUserBindingSchema),
    }),
    notifications: z.object({
      notifyChannel: z.string().nullable(),
      quietHours: z
        .object({
          start: z.string(),
          end: z.string(),
          utcOffset: z.string(),
          description: z.string(),
          openNow: z.boolean(),
          endsAtMs: z.number().nullable(),
        })
        .nullable(),
      subscriptions: z.array(gatewaySubscriptionSchema),
    }),
  }),
]);
export type GatewaySettings = z.infer<typeof gatewaySettingsSchema>;

export const gatewayHealthSchema = z.discriminatedUnion("configured", [
  notConfiguredSchema,
  z.object({
    configured: z.literal(true),
    transport: z.string(),
    /** Null for the interactions transport (no socket). */
    websocket: z
      .object({
        started: z.boolean(),
        connected: z.boolean(),
        lastHeartbeatAckMs: z.number().nullable(),
        lastHeartbeatAckAgeMs: z.number().nullable(),
        lastReadyMs: z.number().nullable(),
        lastResumedMs: z.number().nullable(),
        reconnects: z.number(),
      })
      .nullable(),
    commandSync: z.array(z.object({ guild: z.string(), state: z.string(), atMs: z.number() })),
    outbox: z.object({ counts: z.record(z.string(), z.number()) }),
    notifier: z.object({ notifyChannelConfigured: z.boolean(), running: z.boolean() }),
    checkedAtMs: z.number(),
  }),
]);
export type GatewayHealth = z.infer<typeof gatewayHealthSchema>;

export const auditRowSchema = z.object({
  id: z.number(),
  tsMs: z.number(),
  category: z.string(),
  actor: z.string(),
  action: z.string(),
  detail: z.record(z.string(), z.unknown()).nullable().optional(),
});
export type AuditRow = z.infer<typeof auditRowSchema>;

export const auditPageSchema = z.object({
  items: z.array(auditRowSchema),
  /** Pass as `before` for the next page; null when this page was not full. */
  nextBefore: z.number().nullable(),
});
export type AuditPage = z.infer<typeof auditPageSchema>;

export const testMessageResponseSchema = z.object({
  id: z.number(),
  channelId: z.string(),
  state: z.string(),
});
export type TestMessageResponse = z.infer<typeof testMessageResponseSchema>;

// ---------------------------------------------------------------- validation (v0.12)

export const validationIssueSchema = z.object({
  path: z.string(),
  code: z.string(),
  message: z.string(),
  severity: z.enum(["error", "warning"]),
});
export type ValidationIssue = z.infer<typeof validationIssueSchema>;

export const modelReadinessSchema = z.object({
  spec: z.string(),
  /** ready | not_ready | unknown */
  status: z.string(),
  detail: z.string().nullable().optional(),
});
export type ModelReadiness = z.infer<typeof modelReadinessSchema>;

export const workspaceInfoSchema = z.object({
  path: z.string(),
  exists: z.boolean(),
  isGitRepo: z.boolean(),
  branch: z.string().nullable().optional(),
  headCommit: z.string().nullable().optional(),
  dirty: z.boolean(),
  dirtyCount: z.number(),
  worktreeCompatible: z.boolean(),
  error: z.string().nullable().optional(),
});
export type WorkspaceInfo = z.infer<typeof workspaceInfoSchema>;

export const workflowValidationSchema = z.object({
  ok: z.boolean(),
  issues: z.array(validationIssueSchema),
  workspace: workspaceInfoSchema.nullable().optional(),
  models: z.array(modelReadinessSchema).nullable().optional(),
});
export type WorkflowValidation = z.infer<typeof workflowValidationSchema>;

export const proposedPlanSchema = z.object({
  ok: z.boolean(),
  plan: z.unknown().nullable().optional(),
  raw: z.string(),
  issues: z.array(validationIssueSchema),
});
export type ProposedPlan = z.infer<typeof proposedPlanSchema>;

/**
 * Mission-first proposal (v0.12): ONE server call drafts BOTH the team
 * and the plan from the mission text (the planner agent drafts; humans
 * approve — plans/v0.10 §6). `team`/`plan` are untyped drafts (the
 * canonical TeamConfig/WorkflowPlan JSON) validated server-side; the
 * review screen renders them and "Approve & start" submits them as-is.
 */
export const missionProposalSchema = z.object({
  ok: z.boolean(),
  rationale: z.string().nullable().optional(),
  team: z.record(z.string(), z.unknown()).nullable().optional(),
  plan: z.record(z.string(), z.unknown()).nullable().optional(),
  raw: z.string(),
  issues: z.array(validationIssueSchema),
});
export type MissionProposal = z.infer<typeof missionProposalSchema>;

// ---------------------------------------------------------------- team config / plan (client-authored, server-validated)

export const agentDefSchema = z.object({
  name: z.string().min(1),
  role: z.string().min(1),
  model: z.string().optional(),
  system: z.string().optional(),
  maxTurns: z.number().optional(),
  tools: z.array(z.string()).optional(),
  isolation: z.enum(["shared", "git_worktree"]).optional(),
  permissions: z.array(z.string()).optional(),
  skills: z.array(z.string()).optional(),
  knowledgeScopes: z.array(z.string()).optional(),
  mcpServers: z.array(z.string()).optional(),
});

export const gateDefSchema = z.discriminatedUnion("type", [
  z.object({
    type: z.literal("agent_review"),
    name: z.string().min(1),
    agent: z.string().optional(),
  }),
  z.object({
    type: z.literal("shell"),
    name: z.string().min(1),
    command: z.string().min(1),
    cwd: z.string().optional(),
    timeoutSecs: z.number().optional(),
  }),
]);

export const workflowConfigSchema = z.object({
  maxConcurrent: z.number().int().positive(),
  reworkRounds: z.number().int(),
  maxReworkTasks: z.number().int(),
  stallTimeoutSecs: z.number().nullable().optional(),
  taskTimeoutSecs: z.number().nullable().optional(),
  deliveryGates: z.array(z.string()),
  approvals: z.array(z.enum(["deliver", "external"])),
});

export const teamConfigSchema = z
  .object({
    name: z.string().min(1),
    defaultModel: z.string().optional(),
    agents: z.array(agentDefSchema),
    workflow: workflowConfigSchema.optional(),
    gates: z.array(gateDefSchema).optional(),
  })
  .refine(
    (team) => new Set(team.agents.map((a) => a.name)).size === team.agents.length,
    { message: "duplicate agent name" },
  );
export type TeamConfig = z.infer<typeof teamConfigSchema>;

export const taskDefSchema = z.object({
  id: z.string().min(1),
  title: z.string().min(1),
  description: z.string().min(1),
  acceptanceCriteria: z.array(z.string()).min(1),
  deps: z.array(z.string()),
  role: z.string().min(1),
});

export const workflowPlanSchema = z
  .object({
    goal: z.string().min(1),
    tasks: z.array(taskDefSchema).min(1),
  })
  .refine(
    (plan) => {
      const ids = new Set(plan.tasks.map((t) => t.id));
      if (ids.size !== plan.tasks.length) return false;
      return plan.tasks.every(
        (t) =>
          !t.deps.some((d) => d === t.id || !ids.has(d)) &&
          plan.tasks.every((t) => t.acceptanceCriteria.length > 0),
      );
    },
    { message: "deps must reference unique, existing task ids (no self-deps)" },
  );
export type WorkflowPlan = z.infer<typeof workflowPlanSchema>;

export const startWorkflowResponseSchema = z.object({
  id: z.string(),
  eventsUrl: z.string(),
});
