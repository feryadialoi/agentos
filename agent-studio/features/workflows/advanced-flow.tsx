"use client";

/**
 * Advanced flow (v0.12): the guided 4-step wizard for starting a
 * mission with an EXISTING team from the library — team pick, manual
 * task cards, workspace validation, review. The mission-first proposal
 * flow is the default; this is the deliberate path for reusable teams.
 */

import { useMemo, useState } from "react";
import { useRouter } from "next/navigation";
import {
  ArrowLeft,
  ArrowRight,
  Check,
  ListChecks,
  Plus,
  RefreshCw,
  ShieldCheck,
  Wand2,
} from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input, Textarea } from "@/components/ui/input";
import { Card, CardContent } from "@/components/ui/card";
import { EmptyState } from "@/components/ui/misc";
import { toast } from "@/components/layout/toast";
import {
  useModelRegistry,
  usePendingApprovals,
  useProposePlan,
  useStartWorkflow,
  useValidateWorkflow,
} from "@/lib/api/hooks";
import { useTeamLibrary } from "@/lib/store/teams";
import {
  draftFromProposedPlan,
  emptyTask,
  planFromDraft,
  topologicalUidOrder,
  workflowDraftIssues,
  type WorkflowDraft,
} from "@/lib/workflow-builder/draft";
import { WorkspaceStep, TaskCards } from "@/features/workflows/steps";
import { cn } from "@/lib/utils";

const STEPS = ["Mission", "Plan", "Workspace", "Review"] as const;

interface DraftRecord {
  draft: WorkflowDraft;
  savedAtMs: number;
}
const DRAFT_KEY = "agent-studio-workflow-draft";

function loadDraft(): WorkflowDraft | null {
  if (typeof window === "undefined") return null;
  try {
    const raw = window.localStorage.getItem(DRAFT_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as DraftRecord;
    return parsed.draft;
  } catch {
    return null;
  }
}

function saveDraft(draft: WorkflowDraft) {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(DRAFT_KEY, JSON.stringify({ draft, savedAtMs: Date.now() } satisfies DraftRecord));
  } catch {
    // Storage full/unavailable: drafts are best-effort.
  }
}

export function AdvancedFlow({ onBack }: { onBack: () => void }) {
  const library = useTeamLibrary();
  const registry = useModelRegistry();
  const [step, setStep] = useState(0);
  const [draft, setDraft] = useState<WorkflowDraft>(
    () =>
      loadDraft() ?? {
        teamId: library.teams[0]?.id ?? null,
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
      },
  );

  const team = library.teams.find((t) => t.id === draft.teamId) ?? null;
  const roles = useMemo(() => (team ? team.config.agents.map((a) => a.role) : []), [team]);
  const issues = useMemo(() => workflowDraftIssues(draft, roles), [draft, roles]);
  const planIssues = issues.filter((i) => i.path.startsWith("tasks") || i.path === "goal");
  const { plan, idByUid } = useMemo(() => planFromDraft(draft), [draft]);

  const patch = (partial: Partial<WorkflowDraft>) => {
    setDraft((prev) => {
      const next = { ...prev, ...partial };
      saveDraft(next);
      return next;
    });
  };

  // Parallel groups for the review summary: Kahn layers over card uids.
  const layers = useMemo(() => {
    const order = topologicalUidOrder(draft.tasks);
    if (!order) return [];
    const depth = new Map<string, number>();
    for (const uid of order) {
      const task = draft.tasks.find((t) => t.uid === uid);
      const parentDepth = Math.max(-1, ...(task?.deps.map((d) => depth.get(d) ?? -1) ?? []));
      depth.set(uid, parentDepth + 1);
    }
    const groups: string[][] = [];
    for (const [uid, level] of depth) (groups[level] ??= []).push(uid);
    return groups.filter(Boolean);
  }, [draft.tasks]);

  return (
    <>
      <PageHeader
        title="New workflow"
        description="Start a mission with an existing team from your library — describe, shape, validate, start."
        actions={
          <Button size="sm" variant="outline" onClick={onBack}>
            <ArrowLeft /> Mission-first flow
          </Button>
        }
      />

      <nav aria-label="Builder steps" className="flex flex-wrap items-center gap-1 border-b px-6 py-2">
        {STEPS.map((label, index) => (
          <span key={label} className="flex items-center gap-1">
            {index > 0 && <ArrowRight className="size-3 text-muted-foreground/50" aria-hidden />}
            <button
              type="button"
              aria-current={step === index ? "step" : undefined}
              onClick={() => setStep(index)}
              className={cn(
                "flex items-center gap-1.5 rounded-md px-2 py-1 text-xs transition-colors",
                step === index ? "bg-secondary font-medium text-foreground" : "text-muted-foreground hover:bg-accent",
              )}
            >
              {index < step && <Check className="size-3 text-completed" />}
              {label}
            </button>
          </span>
        ))}
      </nav>

      <div className="flex-1 overflow-y-auto p-6">
        <div className="mx-auto w-full max-w-3xl">
          {step === 0 && <MissionStep draft={draft} patch={patch} teamName={team?.name ?? null} />}
          {step === 1 && <PlanStep draft={draft} patch={patch} roles={roles} issues={planIssues} />}
          {step === 2 && <WorkspaceStep draft={draft} patch={patch} />}
          {step === 3 && (
            <ReviewStep
              draft={draft}
              team={team}
              plan={plan}
              idByUid={idByUid}
              issues={issues}
              layers={layers}
              registry={registry.data}
            />
          )}
        </div>
      </div>

      <div className="flex items-center justify-between border-t bg-card px-6 py-3">
        <Button variant="outline" size="sm" disabled={step === 0} onClick={() => setStep((s) => Math.max(0, s - 1))}>
          <ArrowLeft /> Back
        </Button>
        {step < STEPS.length - 1 ? (
          <Button size="sm" onClick={() => setStep((s) => Math.min(STEPS.length - 1, s + 1))}>
            Next
          </Button>
        ) : null}
      </div>
    </>
  );
}

// ------------------------------------------------------------------ steps

function MissionStep({
  draft,
  patch,
  teamName,
}: {
  draft: WorkflowDraft;
  patch: (partial: Partial<WorkflowDraft>) => void;
  teamName: string | null;
}) {
  const library = useTeamLibrary();
  const router = useRouter();
  return (
    <div className="grid gap-4">
      <Card>
        <CardContent className="grid gap-3 p-4">
          <p className="text-[13px] font-medium">What should this team accomplish?</p>
          <Textarea
            value={draft.goal}
            onChange={(e) => patch({ goal: e.target.value })}
            placeholder="Migrate the billing service off the legacy queue and prove it with the integration tests…"
            className="min-h-24 text-sm"
            aria-label="Mission goal"
          />
          <div className="grid gap-3 md:grid-cols-2">
            <label className="grid gap-1 text-xs">
              <span className="font-medium">Short title (optional)</span>
              <Input value={draft.title} onChange={(e) => patch({ title: e.target.value })} placeholder="billing queue migration" />
            </label>
            <label className="grid gap-1 text-xs">
              <span className="font-medium">Relevant files or subsystems (optional)</span>
              <Input value={draft.files} onChange={(e) => patch({ files: e.target.value })} placeholder="crates/billing, docs/queue.md" className="font-mono text-xs" />
            </label>
          </div>
          <label className="grid gap-1 text-xs">
            <span className="font-medium">Constraints (optional)</span>
            <Textarea value={draft.constraints} onChange={(e) => patch({ constraints: e.target.value })} placeholder="No new dependencies; keep the public API stable." className="min-h-14 text-xs" />
          </label>
          <label className="grid gap-1 text-xs">
            <span className="font-medium">Definition of done (optional)</span>
            <Textarea value={draft.definitionOfDone} onChange={(e) => patch({ definitionOfDone: e.target.value })} placeholder="Integration tests green on main; runbook updated." className="min-h-14 text-xs" />
          </label>
          <label className="grid gap-1 text-xs">
            <span className="font-medium">Task limit for the proposal (optional)</span>
            <Input type="number" min={1} value={draft.maxTasks ?? ""} onChange={(e) => patch({ maxTasks: e.target.value === "" ? null : Number(e.target.value) })} className="w-40" />
          </label>
        </CardContent>
      </Card>
      <div className="grid gap-2">
        <p className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">Team</p>
        {library.teams.length === 0 ? (
          <EmptyState
            icon={ListChecks}
            title="No teams yet"
            description="Build a team first — members, permissions, and gates live there."
            action={
              <Button size="sm" variant="outline" onClick={() => router.push("/teams/new")}>
                <Plus /> Build a team
              </Button>
            }
          />
        ) : (
          <div className="grid gap-2 md:grid-cols-2">
            {library.teams.map((t) => (
              <button
                key={t.id}
                type="button"
                aria-pressed={draft.teamId === t.id}
                onClick={() => patch({ teamId: t.id })}
                className={cn(
                  "rounded-lg border p-3 text-left transition-colors hover:bg-accent/50",
                  draft.teamId === t.id ? "border-primary" : "text-muted-foreground",
                )}
              >
                <span className="text-[13px] font-medium text-foreground">{t.name}</span>
                <span className="mt-0.5 block text-xs">
                  {t.config.agents?.map((a) => `${a.name} (${a.role})`).join(", ") || "no members"}
                </span>
                {t.description && <span className="mt-0.5 block text-xs text-muted-foreground">{t.description}</span>}
              </button>
            ))}
          </div>
        )}
        {!teamName && library.teams.length > 0 && (
          <p className="text-xs text-approval">Pick the team that will run this mission.</p>
        )}
      </div>
    </div>
  );
}

function PlanStep({
  draft,
  patch,
  roles,
  issues,
}: {
  draft: WorkflowDraft;
  patch: (partial: Partial<WorkflowDraft>) => void;
  roles: string[];
  issues: { path: string; message: string }[];
}) {
  const propose = useProposePlan();
  const team = useTeamLibrary().teams.find((t) => t.id === draft.teamId);

  const runPropose = () => {
    if (!team) {
      toast("error", "Pick a team first", "AgentOS proposes tasks against the team's roles.");
      return;
    }
    propose.mutate(
      {
        team: team.config as unknown as Record<string, unknown>,
        goal: draft.goal,
        constraints: draft.constraints || undefined,
        definitionOfDone: draft.definitionOfDone || undefined,
        files: draft.files || undefined,
        maxTasks: draft.maxTasks ?? undefined,
      },
      {
        onSuccess: (result) => {
          if (result.plan) {
            patch(draftFromProposedPlan(draft, result.plan as Record<string, unknown>));
            toast("success", "Plan proposed", "Generation is not execution — review and edit before starting.");
          } else {
            toast("error", "The draft could not be parsed", result.issues[0]?.message ?? "Edit the raw output below or build the plan manually.");
          }
        },
        onError: (error) => toast("error", "Planning failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  return (
    <div className="grid gap-4">
      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" variant={draft.mode === "agentos" ? "default" : "outline"} onClick={runPropose} disabled={propose.isPending}>
          {propose.isPending ? <RefreshCw className="animate-spin" /> : <Wand2 />}
          {propose.isPending ? "Proposing…" : "Let AgentOS propose tasks"}
        </Button>
        <Button size="sm" variant={draft.mode === "manual" ? "default" : "outline"} onClick={() => patch({ mode: "manual" })}>
          Build manually
        </Button>
        <span className="text-[11px] text-muted-foreground">
          A proposal is a draft — nothing runs until you start the workflow.
        </span>
      </div>
      {propose.isError && (
        <p className="rounded-md border border-failed/40 bg-failed/5 p-2.5 text-xs text-failed">
          {propose.error instanceof Error ? propose.error.message : "The planning model call failed."}
        </p>
      )}
      {propose.data && !propose.data.ok && (
        <div className="rounded-md border border-approval/40 bg-approval/5 p-2.5 text-xs">
          <p className="font-medium">The raw proposal needs manual attention</p>
          <pre className="mt-1 max-h-40 overflow-auto whitespace-pre-wrap font-mono text-[11px] text-muted-foreground">
            {propose.data.raw}
          </pre>
        </div>
      )}

      {issues.length > 0 && draft.mode !== "manual" && draft.tasks.length > 0 && (
        <p className="text-xs text-muted-foreground">{issues.length} field(s) still need attention below.</p>
      )}

      <TaskCards draft={draft} patch={patch} roles={roles} issues={issues} />
    </div>
  );
}

function ReviewStep({
  draft,
  team,
  plan,
  idByUid,
  issues,
  layers,
  registry,
}: {
  draft: WorkflowDraft;
  team: { name: string; config: { agents: { name: string; role: string; model?: string }[]; defaultModel?: string; workflow?: { approvals?: string[]; deliveryGates?: string[]; maxConcurrent?: number }; gates?: { name: string; type: string }[] } } | null;
  plan: Record<string, unknown>;
  idByUid: Record<string, string>;
  issues: { path: string; message: string }[];
  layers: string[][];
  registry?: { defaults: { defaultModel?: string | null; fallbackModel?: string | null }; models: { provider: string; model: string; enabled: boolean; verifyStatus: string }[] };
}) {
  const router = useRouter();
  const validate = useValidateWorkflow();
  const start = useStartWorkflow();
  const approvalsInbox = usePendingApprovals();
  const [serverResult, setServerResult] = useState<{ ok: boolean; issues: { path: string; code: string; message: string; severity: string }[] } | null>(null);

  const models = useMemo(() => {
    if (!team) return [];
    const specs = new Set<string>();
    if (team.config.defaultModel) specs.add(team.config.defaultModel);
    for (const agent of team.config.agents) if (agent.model) specs.add(agent.model);
    return [...specs].map((spec) => ({
      spec,
      entry: registry?.models.find((m) => `${m.provider}/${m.model}` === spec),
    }));
  }, [team, registry]);

  const notReady = models.filter((m) => m.entry && (!m.entry.enabled || m.entry.verifyStatus === "failed"));
  const runValidate = () => {
    if (!team) return;
    validate.mutate(
      { team: team.config as unknown as Record<string, unknown>, plan, workspace: draft.workspace || undefined },
      {
        onSuccess: (result) => {
          setServerResult(result);
          if (result.ok) toast("success", "Validated", "The server accepts this workflow as configured.");
          else toast("error", "The server found problems", result.issues[0]?.message ?? "See the issues below.");
        },
        onError: (error) => toast("error", "Validation request failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  const startWorkflow = () => {
    if (!team) return;
    start.mutate(
      { team: team.config as unknown as Record<string, unknown>, plan, workspace: draft.workspace || undefined },
      {
        onSuccess: (result) => {
          window.localStorage.removeItem(DRAFT_KEY);
          toast("success", "Workflow started", "Mission Control tracks it live.");
          router.push(`/workflows/${result.id}`);
        },
        onError: (error) => toast("error", "Start failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  const localErrors = issues.filter((i) => !i.message.startsWith("Pick the team"));
  const canValidate = Boolean(team) && localErrors.length === 0;
  const canStart = canValidate && serverResult?.ok === true && !start.isPending;

  return (
    <div className="grid gap-4">
      <div className="grid gap-2 rounded-lg border bg-card p-4 text-xs">
        <p className="text-[13px] font-medium">Mission</p>
        <p className="text-muted-foreground">{draft.goal || "—"}</p>
        {draft.constraints && <p className="text-muted-foreground">Constraints: {draft.constraints}</p>}
        {draft.definitionOfDone && <p className="text-muted-foreground">Definition of done: {draft.definitionOfDone}</p>}
        <p className="text-muted-foreground">
          Team: {team?.name ?? "none"} · {draft.tasks.length} task{draft.tasks.length === 1 ? "" : "s"}
          {layers.length > 1 && ` · ${layers.length} dependency stages (${Math.max(...layers.map((l) => l.length))} can run in parallel at peak)`}
        </p>
      </div>

      <div className="grid gap-2 rounded-lg border bg-card p-4 text-xs">
        <p className="text-[13px] font-medium">Tasks & assignment</p>
        <ul className="grid gap-1">
          {draft.tasks.map((task) => (
            <li key={task.uid} className="flex flex-wrap items-center gap-2">
              <span className="rounded bg-secondary px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                {idByUid[task.uid] ?? "—"}
              </span>
              <span className="font-medium">{task.title || "untitled"}</span>
              <span className="text-muted-foreground">role {task.role}</span>
              {task.deps.length > 0 && (
                <span className="text-muted-foreground">
                  after {task.deps.map((d) => idByUid[d]).filter(Boolean).join(", ")}
                </span>
              )}
            </li>
          ))}
        </ul>
      </div>

      <div className="grid gap-2 rounded-lg border bg-card p-4 text-xs">
        <p className="text-[13px] font-medium">Models, gates & approvals</p>
        <ul className="grid gap-1 text-muted-foreground">
          {models.map((m) => (
            <li key={m.spec} className="flex items-center gap-2">
              <span className="font-mono">{m.spec}</span>
              {m.entry ? (
                m.entry.enabled && m.entry.verifyStatus === "verified" ? (
                  <Badge status="completed">verified</Badge>
                ) : m.entry.enabled && m.entry.verifyStatus === "discovered" ? (
                  <Badge status="pending">discovered</Badge>
                ) : (
                  <Badge status="failed">{!m.entry.enabled ? "disabled in registry" : "verification failed"}</Badge>
                )
              ) : (
                <Badge status="pending">not in registry — start will check with the provider</Badge>
              )}
            </li>
          ))}
          {models.length === 0 && <li>No model overrides — the server default applies.</li>}
        </ul>
        <p className="text-muted-foreground">
          Delivery gates: {team?.config.workflow?.deliveryGates?.length ? team.config.workflow.deliveryGates.join(", ") : "none"} ·
          {" "}approvals: {team?.config.workflow?.approvals?.length ? team.config.workflow.approvals.join(", ") : "none — delivery automatic"}
        </p>
        <p className="text-muted-foreground">
          Workspace: {draft.workspace ? <span className="font-mono">{draft.workspace}</span> : "server default (must be a git repository)"}
        </p>
      </div>

      {localErrors.length > 0 && (
        <div className="rounded-lg border border-failed/40 bg-failed/5 p-3 text-xs">
          <p className="font-medium">Fix before starting:</p>
          <ul className="mt-1 list-disc pl-4 text-muted-foreground">
            {localErrors.map((issue) => (
              <li key={issue.path + issue.message}>{issue.message}</li>
            ))}
          </ul>
        </div>
      )}
      {notReady.length > 0 && (
        <p className="rounded-md border border-failed/40 bg-failed/5 p-2.5 text-xs text-failed">
          {notReady.map((m) => m.spec).join(", ")} {notReady.length === 1 ? "is" : "are"} not ready —
          enable or verify on the{" "}
          <a href="/models" className="underline underline-offset-2">Models &amp; providers</a> page. The
          server will also refuse to start.
        </p>
      )}

      <div className="flex flex-wrap items-center gap-2">
        <Button size="sm" variant="outline" disabled={!canValidate || validate.isPending} onClick={runValidate}>
          {validate.isPending ? <RefreshCw className="animate-spin" /> : <ShieldCheck />}
          {validate.isPending ? "Validating…" : "Validate with the server"}
        </Button>
        <Button size="sm" disabled={!canStart} onClick={startWorkflow}>
          <ListChecks /> Start workflow
        </Button>
        {!serverResult && canValidate && (
          <span className="text-[11px] text-muted-foreground">
            Start unlocks after server validation succeeds.
          </span>
        )}
      </div>

      {serverResult && (
        <div className={cn("rounded-lg border p-3 text-xs", serverResult.ok ? "border-completed/40 bg-completed/5" : "border-failed/40 bg-failed/5")}>
          <p className="font-medium">
            {serverResult.ok ? "The server accepts this configuration." : "The server found problems:"}
          </p>
          {serverResult.issues.length > 0 && (
            <ul className="mt-1 list-disc pl-4 text-muted-foreground">
              {serverResult.issues.map((issue) => (
                <li key={issue.path + issue.message}>
                  <span className="font-mono text-[10px]">{issue.path}</span> — {issue.message}
                  {issue.severity === "warning" && " (warning)"}
                </li>
              ))}
            </ul>
          )}
        </div>
      )}

      <details className="rounded-lg border bg-card p-4">
        <summary className="cursor-pointer text-xs font-medium">Generated JSON (inspection & export)</summary>
        <pre className="mt-2 max-h-80 overflow-auto whitespace-pre-wrap rounded-md bg-secondary/40 p-3 font-mono text-[11px]">
          {JSON.stringify(plan, null, 2)}
        </pre>
        {approvalsInbox.data && approvalsInbox.data.length > 0 && (
          <p className="mt-2 text-[11px] text-muted-foreground">
            Note: {approvalsInbox.data.length} other approval(s) are currently waiting in the inbox.
          </p>
        )}
      </details>
    </div>
  );
}
