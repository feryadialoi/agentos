/**
 * Workflow-builder drafts (v0.12): mission text + task cards translate
 * into canonical WorkflowPlan JSON. Users never type task ids — cards
 * carry form keys and ids are assigned t1..tN in card order at
 * generation time. Dependencies are picked visually (cards), and cycles
 * are rejected both here and by the server. Pure functions — unit-tested.
 */

import { newUid } from "@/lib/team-builder/draft";

export interface TaskCardDraft {
  /** Form key (not serialized). */
  uid: string;
  title: string;
  description: string;
  role: string;
  /** One acceptance criterion per line-entry. */
  criteria: string[];
  /** Dependencies as other cards' uids. */
  deps: string[];
  extra: Record<string, unknown>;
}

export interface WorkflowDraft {
  teamId: string | null;
  title: string;
  goal: string;
  constraints: string;
  definitionOfDone: string;
  files: string;
  maxTasks: number | null;
  /** "manual" builds cards by hand; "agentos" starts from a server proposal. */
  mode: "manual" | "agentos";
  tasks: TaskCardDraft[];
  workspace: string;
  /** Known-workspace recents (paths the server validated before). */
  recents: string[];
}

export function emptyTask(role = "developer"): TaskCardDraft {
  return { uid: newUid(), title: "", description: "", role, criteria: [], deps: [], extra: {} };
}

export function emptyWorkflowDraft(): WorkflowDraft {
  return {
    teamId: null,
    title: "",
    goal: "",
    constraints: "",
    definitionOfDone: "",
    files: "",
    maxTasks: null,
    mode: "manual",
    tasks: [emptyTask()],
    workspace: "",
    recents: [],
  };
}

/** Topological order of card uids; `null` when a cycle exists. */
export function topologicalUidOrder(
  tasks: { uid: string; deps: string[] }[],
): string[] | null {
  const incoming = new Map<string, number>();
  const dependents = new Map<string, string[]>();
  for (const task of tasks) {
    incoming.set(task.uid, task.deps.length);
    for (const dep of task.deps) {
      dependents.set(dep, [...(dependents.get(dep) ?? []), task.uid]);
    }
  }
  const queue = tasks.filter((t) => (incoming.get(t.uid) ?? 0) === 0).map((t) => t.uid);
  const order: string[] = [];
  while (queue.length > 0) {
    const uid = queue.shift() as string;
    order.push(uid);
    for (const child of dependents.get(uid) ?? []) {
      const next = (incoming.get(child) ?? 0) - 1;
      incoming.set(child, next);
      if (next === 0) queue.push(child);
    }
  }
  return order.length === tasks.length ? order : null;
}

export function hasDependencyCycle(tasks: TaskCardDraft[]): boolean {
  return topologicalUidOrder(tasks) === null;
}

/** The plan JSON the server validates: ids are positional (t1..tN). */
export function planFromDraft(draft: WorkflowDraft): {
  plan: Record<string, unknown>;
  idByUid: Record<string, string>;
} {
  const idByUid: Record<string, string> = {};
  draft.tasks.forEach((task, index) => {
    idByUid[task.uid] = `t${index + 1}`;
  });
  const plan = {
    goal: draft.goal.trim() || draft.title.trim(),
    tasks: draft.tasks.map((task) => {
      const base: Record<string, unknown> = { ...(task.extra ?? {}) };
      base.id = idByUid[task.uid];
      base.title = task.title.trim();
      base.description = task.description.trim();
      base.role = task.role.trim();
      base.acceptanceCriteria = task.criteria.map((c) => c.trim()).filter(Boolean);
      base.deps = task.deps.map((uid) => idByUid[uid]).filter(Boolean);
      return base;
    }),
  };
  return { plan, idByUid };
}

/** Server-proposed plan JSON → editable cards. */
export function draftFromProposedPlan(
  draft: WorkflowDraft,
  plan: Record<string, unknown>,
): WorkflowDraft {
  const rawTasks = Array.isArray(plan.tasks) ? plan.tasks : [];
  const tasks: TaskCardDraft[] = rawTasks.map((raw) => {
    const task = (typeof raw === "object" && raw !== null ? raw : {}) as Record<string, unknown>;
    const card = emptyTask(typeof task.role === "string" ? task.role : "developer");
    card.title = typeof task.title === "string" ? task.title : "";
    card.description = typeof task.description === "string" ? task.description : "";
    card.criteria = Array.isArray(task.acceptanceCriteria)
      ? task.acceptanceCriteria.filter((c): c is string => typeof c === "string")
      : [];
    // deps reference server ids; remap onto new cards by position below.
    card.extra = { proposedId: task.id };
    return card;
  });
  // Remap deps: proposedId → new card uid.
  for (const task of rawTasks) {
    const proposed = (typeof task === "object" && task !== null ? task : {}) as Record<string, unknown>;
    const deps = Array.isArray(proposed.deps) ? proposed.deps.filter((d): d is string => typeof d === "string") : [];
    const card = tasks.find((c) => c.extra.proposedId === proposed.id);
    if (!card) continue;
    card.deps = deps
      .map((dep) => tasks.find((c) => c.extra.proposedId === dep)?.uid)
      .filter((uid): uid is string => Boolean(uid));
  }
  return {
    ...draft,
    tasks,
    mode: "agentos",
    goal: draft.goal.trim() || (typeof plan.goal === "string" ? plan.goal : ""),
  };
}

export interface WorkflowDraftIssue {
  path: string;
  message: string;
}

/** Human-readable, field-mapped draft validation (runs before the server). */
export function workflowDraftIssues(draft: WorkflowDraft, roles: string[]): WorkflowDraftIssue[] {
  const issues: WorkflowDraftIssue[] = [];
  if (draft.goal.trim() === "")
    issues.push({ path: "goal", message: "Describe what this workflow should accomplish." });
  if (!draft.teamId) issues.push({ path: "team", message: "Pick the team that will run this mission." });
  if (draft.tasks.length === 0)
    issues.push({ path: "tasks", message: "Add at least one task to the plan." });
  if (draft.maxTasks !== null && draft.maxTasks < 1)
    issues.push({ path: "maxTasks", message: "The task limit must be at least one." });
  draft.tasks.forEach((task, index) => {
    if (task.title.trim() === "")
      issues.push({ path: `tasks[${index}].title`, message: "Give this task a title." });
    if (task.description.trim() === "")
      issues.push({ path: `tasks[${index}].description`, message: "Describe what the agent should do." });
    if (task.role.trim() === "")
      issues.push({ path: `tasks[${index}].role`, message: "Assign a role from the team." });
    else if (!roles.includes(task.role.trim()))
      issues.push({
        path: `tasks[${index}].role`,
        message: `No team member works as "${task.role.trim()}"; pick a role the team registers.`,
      });
    if (task.criteria.filter((c) => c.trim() !== "").length === 0)
      issues.push({
        path: `tasks[${index}].criteria`,
        message: "State how this task is verified — at least one acceptance criterion.",
      });
    for (const dep of task.deps) {
      if (dep === task.uid)
        issues.push({
          path: `tasks[${index}].deps`,
          message: "A task cannot depend on itself.",
        });
    }
  });
  if (hasDependencyCycle(draft.tasks))
    issues.push({
      path: "tasks",
      message: "The dependencies form a cycle — no task in the loop can ever start.",
    });
  return issues;
}
