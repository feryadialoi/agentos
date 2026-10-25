/**
 * Team builder drafts (v0.12): human-first form state that translates
 * into canonical TeamConfig JSON. The form models what it knows; fields
 * it does not model travel along untouched (per-agent `extra`, top-level
 * `extra`) so advanced configs round-trip without silent loss (handoff
 * §1/§6). Pure functions — unit-tested.
 */

export interface AgentCardDraft {
  /** Form key (not serialized into the config). */
  uid: string;
  name: string;
  role: string;
  /** "" = use the team default model. */
  modelOverride: string;
  /** "" = role default prompt. */
  system: string;
  maxTurns: number | null;
  isolation: "shared" | "git_worktree";
  permissions: string[];
  skills: string[];
  knowledgeScopes: string[];
  mcpServers: string[];
  /** Advanced/unknown fields preserved from an imported config. */
  extra: Record<string, unknown>;
}

export interface GateDraft {
  uid: string;
  name: string;
  kind: "shell" | "agent_review";
  /** shell gates */
  command: string;
  cwd: string;
  timeoutSecs: number | null;
  /** reviewer gates */
  agent: string;
}

export interface TeamDraft {
  name: string;
  description: string;
  intendedUse: string;
  defaultModel: string;
  members: AgentCardDraft[];
  maxConcurrent: number;
  reworkRounds: number;
  maxReworkTasks: number;
  stallTimeoutSecs: number | null;
  taskTimeoutSecs: number | null;
  /** Server-supported approval kinds: "deliver" and/or "external". */
  approvals: string[];
  /** Gate names that run at delivery. */
  deliveryGates: string[];
  gates: GateDraft[];
  /** Unknown top-level fields preserved from an imported config. */
  extra: Record<string, unknown>;
}

export function newUid(): string {
  return typeof crypto !== "undefined" && "randomUUID" in crypto
    ? crypto.randomUUID()
    : `uid-${Math.random().toString(36).slice(2)}`;
}

export function emptyMember(role = "developer"): AgentCardDraft {
  return {
    uid: newUid(),
    name: "",
    role,
    modelOverride: "",
    system: "",
    maxTurns: null,
    isolation: "git_worktree",
    permissions: [],
    skills: [],
    knowledgeScopes: [],
    mcpServers: [],
    extra: {},
  };
}

export function emptyDraft(): TeamDraft {
  return {
    name: "",
    description: "",
    intendedUse: "",
    defaultModel: "",
    members: [emptyMember("developer")],
    maxConcurrent: 4,
    reworkRounds: 1,
    maxReworkTasks: 8,
    stallTimeoutSecs: null,
    taskTimeoutSecs: null,
    approvals: ["deliver"],
    deliveryGates: [],
    gates: [],
    extra: {},
  };
}

/** Canonical TeamConfig JSON produced from a draft (advanced fields preserved). */
export function draftToConfig(draft: TeamDraft): Record<string, unknown> {
  const config: Record<string, unknown> = { ...draft.extra };
  config.name = draft.name.trim();
  if (draft.defaultModel.trim() !== "") config.defaultModel = draft.defaultModel.trim();
  config.agents = draft.members.map((member) => {
    const agent: Record<string, unknown> = { ...member.extra };
    agent.name = member.name.trim();
    agent.role = member.role.trim();
    if (member.modelOverride.trim() !== "") agent.model = member.modelOverride.trim();
    else delete agent.model;
    if (member.system.trim() !== "") agent.system = member.system;
    else delete agent.system;
    if (member.maxTurns !== null) agent.maxTurns = member.maxTurns;
    else delete agent.maxTurns;
    agent.isolation = member.isolation;
    agent.permissions = [...member.permissions];
    agent.skills = [...member.skills];
    agent.knowledgeScopes = [...member.knowledgeScopes];
    agent.mcpServers = [...member.mcpServers];
    return agent;
  });
  config.workflow = {
    ...(typeof draft.extra.workflow === "object" && draft.extra.workflow !== null
      ? (draft.extra.workflow as Record<string, unknown>)
      : {}),
    maxConcurrent: draft.maxConcurrent,
    reworkRounds: draft.reworkRounds,
    maxReworkTasks: draft.maxReworkTasks,
    ...(draft.stallTimeoutSecs !== null ? { stallTimeoutSecs: draft.stallTimeoutSecs } : {}),
    ...(draft.taskTimeoutSecs !== null ? { taskTimeoutSecs: draft.taskTimeoutSecs } : {}),
    deliveryGates: [...draft.deliveryGates],
    approvals: [...draft.approvals],
  };
  config.gates = draft.gates.map((gate) => {
    const base: Record<string, unknown> = { name: gate.name.trim(), type: gate.kind };
    if (gate.kind === "shell") {
      base.command = gate.command;
      if (gate.cwd.trim() !== "") base.cwd = gate.cwd.trim();
      if (gate.timeoutSecs !== null) base.timeoutSecs = gate.timeoutSecs;
    } else if (gate.agent.trim() !== "") {
      base.agent = gate.agent.trim();
    }
    return base;
  });
  return config;
}

/** Server-canonical config JSON → form draft (unknown fields captured). */
export function configToDraft(config: Record<string, unknown>): TeamDraft {
  const draft = emptyDraft();
  draft.name = typeof config.name === "string" ? config.name : "";
  draft.defaultModel = typeof config.defaultModel === "string" ? config.defaultModel : "";
  const workflow = (typeof config.workflow === "object" && config.workflow !== null
    ? (config.workflow as Record<string, unknown>)
    : {}) as Record<string, unknown>;
  draft.maxConcurrent = typeof workflow.maxConcurrent === "number" ? workflow.maxConcurrent : 4;
  draft.reworkRounds = typeof workflow.reworkRounds === "number" ? workflow.reworkRounds : 1;
  draft.maxReworkTasks = typeof workflow.maxReworkTasks === "number" ? workflow.maxReworkTasks : 8;
  draft.stallTimeoutSecs = typeof workflow.stallTimeoutSecs === "number" ? workflow.stallTimeoutSecs : null;
  draft.taskTimeoutSecs = typeof workflow.taskTimeoutSecs === "number" ? workflow.taskTimeoutSecs : null;
  draft.approvals = Array.isArray(workflow.approvals)
    ? workflow.approvals.filter((a): a is string => typeof a === "string")
    : [];
  draft.deliveryGates = Array.isArray(workflow.deliveryGates)
    ? workflow.deliveryGates.filter((g): g is string => typeof g === "string")
    : [];
  const agents = Array.isArray(config.agents) ? config.agents : [];
  draft.members = agents.map((raw) => {
    const agent = (typeof raw === "object" && raw !== null ? raw : {}) as Record<string, unknown>;
    const card = emptyMember(typeof agent.role === "string" ? agent.role : "developer");
    card.name = typeof agent.name === "string" ? agent.name : "";
    card.modelOverride = typeof agent.model === "string" ? agent.model : "";
    card.system = typeof agent.system === "string" ? agent.system : "";
    card.maxTurns = typeof agent.maxTurns === "number" ? agent.maxTurns : null;
    card.isolation = agent.isolation === "shared" ? "shared" : "git_worktree";
    card.permissions = Array.isArray(agent.permissions)
      ? agent.permissions.filter((p): p is string => typeof p === "string")
      : [];
    card.skills = Array.isArray(agent.skills)
      ? agent.skills.filter((s): s is string => typeof s === "string")
      : [];
    card.knowledgeScopes = Array.isArray(agent.knowledgeScopes)
      ? agent.knowledgeScopes.filter((s): s is string => typeof s === "string")
      : [];
    card.mcpServers = Array.isArray(agent.mcpServers)
      ? agent.mcpServers.filter((s): s is string => typeof s === "string")
      : [];
    card.extra = restFields(agent, [
      "name", "role", "model", "system", "maxTurns", "isolation",
      "permissions", "skills", "knowledgeScopes", "mcpServers",
    ]);
    return card;
  });
  const gates = Array.isArray(config.gates) ? config.gates : [];
  draft.gates = gates.map((raw) => {
    const gate = (typeof raw === "object" && raw !== null ? raw : {}) as Record<string, unknown>;
    const kind = gate.type === "agent_review" ? "agent_review" : "shell";
    return {
      uid: newUid(),
      name: typeof gate.name === "string" ? gate.name : "",
      kind,
      command: typeof gate.command === "string" ? gate.command : "",
      cwd: typeof gate.cwd === "string" ? gate.cwd : "",
      timeoutSecs: typeof gate.timeoutSecs === "number" ? gate.timeoutSecs : null,
      agent: typeof gate.agent === "string" ? gate.agent : "",
    } satisfies GateDraft;
  });
  // Known workflow subfields were modeled above; preserve the rest.
  const workflowRest = restFields(workflow, [
    "maxConcurrent", "reworkRounds", "maxReworkTasks",
    "stallTimeoutSecs", "taskTimeoutSecs", "deliveryGates", "approvals",
  ]);
  draft.extra = restFields(config, ["name", "defaultModel", "agents", "workflow", "gates"]);
  if (Object.keys(workflowRest).length > 0) {
    draft.extra = { ...draft.extra, workflow: workflowRest };
  }
  return draft;
}

function restFields(source: Record<string, unknown>, modeled: string[]): Record<string, unknown> {
  const rest: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(source)) {
    if (!modeled.includes(key)) rest[key] = value;
  }
  return rest;
}

// ------------------------------------------------------------------ permission groups

/** Permission groups phrased by intent, mapping to real server tool ids. */
export const PERMISSION_GROUPS: {
  label: string;
  consequence: string;
  tools: { id: string; label: string }[];
}[] = [
  {
    label: "Repository reading",
    consequence: "The agent can look at files, list directories, and search the repository. Required for any useful work; cannot change anything.",
    tools: [
      { id: "read_file", label: "Read files" },
      { id: "list_files", label: "List files" },
      { id: "grep", label: "Search contents" },
    ],
  },
  {
    label: "Repository modification",
    consequence: "The agent can create and change files in the workspace (or its own worktree). Without these, an implementation agent cannot produce code.",
    tools: [
      { id: "write_file", label: "Create files" },
      { id: "edit_file", label: "Edit files" },
    ],
  },
  {
    label: "Git inspection",
    consequence: "The agent can check status and diff — read-only git history and working-tree questions.",
    tools: [
      { id: "git_status", label: "Git status" },
      { id: "git_diff", label: "Git diff" },
    ],
  },
  {
    label: "Git commits",
    consequence: "The agent can commit its work on its task branch. Required for the integrator to merge it.",
    tools: [{ id: "git_commit", label: "Commit work" }],
  },
  {
    label: "Shell execution",
    consequence: "The agent can run arbitrary shell commands (builds, tests). This is the broadest grant — gate it behind approvals if the workspace is sensitive.",
    tools: [{ id: "shell", label: "Run shell commands" }],
  },
];

/** Server-supported human-approval points (v0.12: only these exist). */
export const APPROVAL_KINDS: { id: string; label: string; consequence: string }[] = [
  {
    id: "deliver",
    label: "Approve delivery",
    consequence: "Pauses before merging the task branch into the parent branch. The workflow parks until an operator decides.",
  },
  {
    id: "external",
    label: "Approve external communication",
    consequence: "Pauses before any non-workspace side effect a task explicitly requests.",
  },
];

/** Draft validation: human-readable messages, mapped to fields. */
export interface DraftIssue {
  path: string;
  message: string;
}

export function draftIssues(draft: TeamDraft): DraftIssue[] {
  const issues: DraftIssue[] = [];
  if (draft.name.trim() === "") issues.push({ path: "name", message: "Name the team." });
  if (draft.members.length === 0)
    issues.push({ path: "members", message: "Add at least one team member." });
  const names = new Set<string>();
  const roles = new Set<string>();
  draft.members.forEach((member, index) => {
    if (member.name.trim() === "")
      issues.push({ path: `members[${index}].name`, message: "Give this member a name." });
    else if (names.has(member.name.trim()))
      issues.push({
        path: `members[${index}].name`,
        message: `Another member is already named ${member.name.trim()}.`,
      });
    names.add(member.name.trim());
    if (member.role.trim() === "")
      issues.push({ path: `members[${index}].role`, message: "Pick the role this member works as." });
    roles.add(member.role.trim());
    if (member.modelOverride.trim() !== "" && !member.modelOverride.includes("/"))
      issues.push({
        path: `members[${index}].model`,
        message: "Model must be provider/model — pick one from the verified registry or leave it empty for the team default.",
      });
  });
  if (draft.defaultModel.trim() !== "" && !draft.defaultModel.includes("/"))
    issues.push({
      path: "defaultModel",
      message: "Model must be provider/model — pick one from the verified registry.",
    });
  const gateNames = new Set<string>();
  draft.gates.forEach((gate, index) => {
    if (gate.name.trim() === "") issues.push({ path: `gates[${index}].name`, message: "Name this gate." });
    else if (gateNames.has(gate.name.trim()))
      issues.push({ path: `gates[${index}].name`, message: `Another gate is already named ${gate.name.trim()}.` });
    gateNames.add(gate.name.trim());
    if (gate.kind === "shell" && gate.command.trim() === "")
      issues.push({ path: `gates[${index}].command`, message: "The gate needs a command to run." });
    if (gate.kind === "shell" && gate.timeoutSecs !== null && gate.timeoutSecs <= 0)
      issues.push({ path: `gates[${index}].timeoutSecs`, message: "The timeout must be greater than zero." });
  });
  for (const deliveryGate of draft.deliveryGates) {
    if (!gateNames.has(deliveryGate))
      issues.push({
        path: "deliveryGates",
        message: `Delivery runs gate "${deliveryGate}", which does not exist.`,
      });
  }
  if (draft.maxConcurrent < 1)
    issues.push({ path: "maxConcurrent", message: "At least one task must be able to run at a time." });
  return issues;
}

export function draftReady(draft: TeamDraft): boolean {
  return draftIssues(draft).length === 0;
}
