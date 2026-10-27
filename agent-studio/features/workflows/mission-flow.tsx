"use client";

/**
 * Mission-first flow (v0.12, default): one prompt → one AI proposal
 * (team + plan) → one review screen → one approval. The AI drafts;
 * deterministic server validation gates everything; the human approves.
 * "Adjust tasks" expands the same card editor the advanced flow uses —
 * hand-crafting is an adjustment, never the entry cost.
 */

import { useEffect, useMemo, useState } from "react";
import { useRouter } from "next/navigation";
import { Check, RefreshCw, ShieldCheck, Sparkles, Wand2, ListChecks, Pencil } from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input, Textarea } from "@/components/ui/input";
import { Card, CardContent } from "@/components/ui/card";
import { toast } from "@/components/layout/toast";
import {
  useModelRegistry,
  useProposeMission,
  useStartWorkflow,
  useValidateWorkflow,
  useValidateWorkspace,
} from "@/lib/api/hooks";
import { useTeamLibrary, newId } from "@/lib/store/teams";
import {
  draftFromProposedPlan,
  emptyTask,
  planFromDraft,
  topologicalUidOrder,
  workflowDraftIssues,
  type WorkflowDraft,
} from "@/lib/workflow-builder/draft";
import { TaskCards } from "@/features/workflows/steps";
import { cn } from "@/lib/utils";
import type { MissionProposal } from "@/lib/api/types";

const MISSION_DRAFT_KEY = "agent-studio-mission-draft";

/** Proposal + workspace → the editable plan editor state (mount-time). */
function makeEditor(
  proposal: MissionProposal,
  draft: MissionDraft,
): { draft: WorkflowDraft } {
  const base: WorkflowDraft = {
    teamId: null,
    title: "",
    goal: String(proposal.plan?.goal ?? draft.goal),
    constraints: draft.constraints,
    definitionOfDone: draft.definitionOfDone,
    files: draft.files,
    maxTasks: null,
    mode: "agentos",
    tasks: [emptyTask()],
    workspace: draft.workspace,
    recents: [],
  };
  if (!proposal.plan) return { draft: base };
  return { draft: draftFromProposedPlan(base, proposal.plan as Record<string, unknown>) };
}

interface MissionDraft {
  goal: string;
  constraints: string;
  definitionOfDone: string;
  files: string;
  maxTasks: number | null;
  workspace: string;
  recents: string[];
}

function loadMissionDraft(): MissionDraft {
  if (typeof window !== "undefined") {
    try {
      const raw = window.localStorage.getItem(MISSION_DRAFT_KEY);
      if (raw) return (JSON.parse(raw) as MissionDraft) ?? null;
    } catch {
      // best-effort draft
    }
  }
  return { goal: "", constraints: "", definitionOfDone: "", files: "", maxTasks: null, workspace: "", recents: [] };
}

export function MissionFirstFlow({ onAdvanced }: { onAdvanced: () => void }) {
  const propose = useProposeMission();
  const [draft, setDraft] = useState<MissionDraft>(loadMissionDraft);
  const [proposal, setProposal] = useState<MissionProposal | null>(null);
  const [adjusting, setAdjusting] = useState(false);

  const patch = (partial: Partial<MissionDraft>) => {
    setDraft((prev) => {
      const next = { ...prev, ...partial };
      try {
        window.localStorage.setItem(MISSION_DRAFT_KEY, JSON.stringify(next));
      } catch {
        // best-effort
      }
      return next;
    });
  };

  const proposeNow = () => {
    propose.mutate(
      {
        goal: draft.goal,
        constraints: draft.constraints || undefined,
        definitionOfDone: draft.definitionOfDone || undefined,
        files: draft.files || undefined,
        maxTasks: draft.maxTasks ?? undefined,
      },
      {
        onSuccess: (result) => {
          setProposal(result);
          if (result.ok) toast("success", "Proposal ready", "Review the team and plan, then approve to start.");
          else toast("error", "The proposal needs attention", result.issues[0]?.message ?? "Try again or adjust the mission.");
        },
        onError: (error) => toast("error", "Proposing failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  const canPropose = draft.goal.trim().length > 3 && !propose.isPending;

  return (
    <>
      <PageHeader
        title="New mission"
        description="Describe what should be accomplished — AgentOS drafts the team and the plan, you review and approve. Nothing runs before you approve."
        actions={
          <Button size="sm" variant="outline" onClick={onAdvanced}>
            <Pencil /> Use an existing team
          </Button>
        }
      />
      <div className="flex-1 overflow-y-auto p-6">
        <div className="mx-auto grid w-full max-w-3xl gap-5">
          {/* Step 1 — the mission prompt */}
          <Card>
            <CardContent className="grid gap-3 p-5">
              <p className="text-[15px] font-medium">What should this team accomplish?</p>
              <Textarea
                value={draft.goal}
                onChange={(e) => patch({ goal: e.target.value })}
                placeholder="Build a single-page landing site for AgentOS: a modern dark-themed landing page with hero, features, how-it-works, and a call-to-action section."
                className="min-h-24 text-sm"
                aria-label="Mission goal"
              />
              <details className="rounded-md border p-3">
                <summary className="cursor-pointer text-xs font-medium">Add detail (constraints, definition of done, files)</summary>
                <div className="mt-3 grid gap-3">
                  <label className="grid gap-1 text-xs">
                    <span className="font-medium">Constraints</span>
                    <Textarea value={draft.constraints} onChange={(e) => patch({ constraints: e.target.value })} placeholder="No new dependencies; keep the public API stable." className="min-h-12 text-xs" />
                  </label>
                  <label className="grid gap-1 text-xs">
                    <span className="font-medium">Definition of done</span>
                    <Textarea value={draft.definitionOfDone} onChange={(e) => patch({ definitionOfDone: e.target.value })} placeholder="Renders standalone in a browser; responsive down to mobile." className="min-h-12 text-xs" />
                  </label>
                  <div className="grid gap-3 md:grid-cols-2">
                    <label className="grid gap-1 text-xs">
                      <span className="font-medium">Relevant files or subsystems</span>
                      <Input value={draft.files} onChange={(e) => patch({ files: e.target.value })} placeholder="index.html" className="font-mono text-xs" />
                    </label>
                    <label className="grid gap-1 text-xs">
                      <span className="font-medium">Max tasks for the plan</span>
                      <Input type="number" min={1} max={8} value={draft.maxTasks ?? ""} onChange={(e) => patch({ maxTasks: e.target.value === "" ? null : Number(e.target.value) })} className="w-32" />
                    </label>
                  </div>
                </div>
              </details>
              <div className="flex flex-wrap items-center gap-2 pt-1">
                <Button size="sm" disabled={!canPropose} onClick={proposeNow}>
                  {propose.isPending ? <RefreshCw className="animate-spin" /> : <Sparkles />}
                  {propose.isPending ? "Drafting the team and plan…" : proposal ? "Regenerate proposal" : "Propose with AgentOS"}
                </Button>
                <span className="text-[11px] text-muted-foreground">
                  One planning call drafts both the team and the plan — generation is not execution.
                </span>
              </div>
              {propose.isError && (
                <p className="rounded-md border border-failed/40 bg-failed/5 p-2.5 text-xs text-failed">
                  {propose.error instanceof Error ? propose.error.message : "The planning call failed."}
                </p>
              )}
            </CardContent>
          </Card>

          {/* Step 1b — workspace (validating here keeps the review honest) */}
          <Card>
            <CardContent className="p-5">
              <WorkspaceInline draft={draft} patch={patch} />
            </CardContent>
          </Card>

          {/* Step 2 — the single review screen */}
          {propose.isPending && (
            <Card>
              <CardContent className="grid gap-2 p-5 text-xs text-muted-foreground">
                <p className="flex items-center gap-2 text-[13px] font-medium text-foreground">
                  <Wand2 className="size-4" /> Drafting…
                </p>
                <p>Choosing roles and permissions · shaping the task graph · binding verified models.</p>
              </CardContent>
            </Card>
          )}
          {proposal && (
            <ProposalReview
              key={JSON.stringify(proposal.plan ?? {})}
              proposal={proposal}
              draft={draft}
              adjusting={adjusting}
              setAdjusting={setAdjusting}
              onRegenerate={proposeNow}
            />
          )}
        </div>
      </div>
    </>
  );
}

// ------------------------------------------------------------------ workspace inline

function WorkspaceInline({
  draft,
  patch,
}: {
  draft: MissionDraft;
  patch: (partial: Partial<MissionDraft>) => void;
}) {
  const validate = useValidateWorkspace();
  const [path, setPath] = useState(draft.workspace);
  const info = validate.data;
  return (
    <div className="grid gap-3">
      <p className="text-[13px] font-medium">Where should it run?</p>
      <label className="grid gap-1 text-xs">
        <span className="font-medium">Repository path</span>
        <Input value={path} onChange={(e) => setPath(e.target.value)} placeholder="/absolute/path/to/repo" className="font-mono text-xs" autoComplete="off" />
      </label>
      <div className="flex flex-wrap items-center gap-2">
        <Button
          size="sm"
          variant="outline"
          disabled={path.trim() === "" || validate.isPending}
          onClick={() =>
            validate.mutate(path.trim(), {
              onSuccess: (result) => {
                if (result.isGitRepo) {
                  patch({
                    workspace: path.trim(),
                    recents: [path.trim(), ...draft.recents.filter((r) => r !== path.trim())].slice(0, 4),
                  });
                }
              },
            })
          }
        >
          {validate.isPending ? <RefreshCw className="animate-spin" /> : <Check />} Validate
        </Button>
        {draft.recents.filter((r) => r !== path).slice(0, 2).map((recent) => (
          <button key={recent} type="button" onClick={() => setPath(recent)} className="truncate rounded-md border px-2 py-1 font-mono text-[11px] text-muted-foreground hover:bg-accent">
            {recent}
          </button>
        ))}
      </div>
      {info && (
        <p className={cn("text-xs", info.isGitRepo ? "text-muted-foreground" : "text-failed")}>
          {info.isGitRepo
            ? `Valid: branch ${info.branch ?? "?"}, ${info.dirty ? `${info.dirtyCount} uncommitted path(s)` : "clean tree"}, worktrees ${info.worktreeCompatible ? "supported" : "unavailable"}.`
            : (info.error ?? "Not a git repository.")}
        </p>
      )}
      {validate.isError && (
        <p className="text-xs text-failed">
          Validation request failed: {validate.error instanceof Error ? validate.error.message : "unknown"}
        </p>
      )}
    </div>
  );
}

// ------------------------------------------------------------------ review + approve

function ProposalReview({
  proposal,
  draft,
  adjusting,
  setAdjusting,
  onRegenerate,
}: {
  proposal: MissionProposal;
  draft: MissionDraft;
  adjusting: boolean;
  setAdjusting: (v: boolean) => void;
  onRegenerate: () => void;
}) {
  const library = useTeamLibrary();
  const registry = useModelRegistry();
  const validate = useValidateWorkflow();
  const start = useStartWorkflow();
  const router = useRouter();
  const teamAgents = useMemo(
    () => (proposal.team?.agents as Record<string, unknown>[] | undefined) ?? [],
    [proposal.team],
  );
  const teamRoles = useMemo(
    () =>
      teamAgents
        .map((a) => String(a.role ?? ""))
        .filter(Boolean),
    [teamAgents],
  );
  const workflowPolicy = useMemo(
    () => (proposal.team?.workflow as Record<string, unknown> | undefined) ?? {},
    [proposal.team],
  );

  // The proposal's plan draft → editable card draft. Seeded on mount;
  // the parent remounts this review on regenerate (keyed by the plan
  // JSON), so no re-seed effect is ever needed.
  const [editor, setEditor] = useState(() => makeEditor(proposal, draft));
  const patchCards = (partial: Partial<WorkflowDraft>) =>
    setEditor((prev) => ({ ...prev, draft: { ...prev.draft, ...partial } }));
  const cards = editor.draft;
  const { plan, idByUid } = useMemo(() => planFromDraft(cards), [cards]);
  const issues = useMemo(() => workflowDraftIssues(cards, teamRoles), [cards, teamRoles]);
  const layers = useMemo(() => {
    const order = topologicalUidOrder(cards.tasks);
    if (!order) return [];
    const depth = new Map<string, number>();
    for (const uid of order) {
      const task = cards.tasks.find((t) => t.uid === uid);
      const parentDepth = Math.max(-1, ...(task?.deps.map((d) => depth.get(d) ?? -1) ?? []));
      depth.set(uid, parentDepth + 1);
    }
    const groups: string[][] = [];
    for (const [uid, level] of depth) (groups[level] ??= []).push(uid);
    return groups.filter(Boolean);
  }, [cards.tasks]);

  // Server validation runs as soon as the review screen exists — the
  // human should never wonder whether the proposal is startable.
  const [serverOk, setServerOk] = useState<boolean | null>(null);
  const [serverIssues, setServerIssues] = useState<{ path: string; message: string; severity: string }[]>([]);
  useEffect(() => {
    if (!proposal.team) return;
    let cancelled = false;
    validate.mutate(
      { team: proposal.team, plan, workspace: draft.workspace || undefined },
      {
        onSuccess: (result) => {
          if (!cancelled) {
            setServerOk(result.ok);
            setServerIssues(result.issues);
          }
        },
        onError: () => !cancelled && setServerOk(false),
      },
    );
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [proposal, cards.tasks]);

  const approveAndStart = () => {
    if (!proposal.team) return;
    // The proposed team joins the library (reusable, D1) named by the
    // proposal, then the workflow starts with the adjusted plan.
    const config = proposal.team as Record<string, unknown>;
    library.upsert({
      id: newId(),
      name: String(config.name ?? "proposed team"),
      description: String(proposal.rationale ?? "").slice(0, 140),
      config: config as never,
      source: JSON.stringify(config, null, 2),
      createdAtMs: Date.now(),
      updatedAtMs: Date.now(),
    });
    start.mutate(
      { team: config, plan, workspace: draft.workspace || undefined },
      {
        onSuccess: (result) => {
          window.localStorage.removeItem(MISSION_DRAFT_KEY);
          toast("success", "Mission started", "The approved plan is now executing.");
          router.push(`/workflows/${result.id}`);
        },
        onError: (error) => toast("error", "Start failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  const modelSpecs = (() => {
    const specs = new Set<string>();
    const teamDefault = proposal.team?.defaultModel;
    if (typeof teamDefault === "string") specs.add(teamDefault);
    for (const agent of teamAgents) if (typeof agent.model === "string") specs.add(agent.model);
    return [...specs].map((spec) => ({
      spec,
      entry: registry.data?.models.find((m) => `${m.provider}/${m.model}` === spec),
    }));
  })();

  const localIssues = issues.filter((i) => !i.message.startsWith("Pick the team"));
  const canStart = proposal.ok && serverOk === true && localIssues.length === 0 && !start.isPending;

  return (
    <Card aria-label="Proposal review">
      <CardContent className="grid gap-4 p-5">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <p className="flex items-center gap-2 text-[15px] font-medium">
            <ShieldCheck className="size-4 text-primary" /> Review the proposal
          </p>
          <Button size="sm" variant="outline" onClick={onRegenerate}>
            <RefreshCw /> Regenerate
          </Button>
        </div>
        {proposal.rationale && (
          <p className="rounded-md bg-secondary/50 p-3 text-xs italic text-muted-foreground">
            “{proposal.rationale}”
          </p>
        )}
        {!proposal.ok && (
          <div className="rounded-md border border-approval/40 bg-approval/5 p-3 text-xs">
            <p className="font-medium">The draft needs adjustments</p>
            <ul className="mt-1 list-disc pl-4 text-muted-foreground">
              {proposal.issues.map((issue) => (
                <li key={issue.path + issue.message}>
                  <span className="font-mono text-[10px]">{issue.path}</span> — {issue.message}
                </li>
              ))}
            </ul>
            <p className="mt-2 text-muted-foreground">
              Adjust the tasks below or regenerate. Nothing has started.
            </p>
            {proposal.raw && !proposal.plan && (
              <pre className="mt-2 max-h-40 overflow-auto whitespace-pre-wrap rounded bg-secondary/40 p-2 font-mono text-[10px]">{proposal.raw}</pre>
            )}
          </div>
        )}

        {/* Team summary */}
        <div className="grid gap-2 rounded-lg border p-3 text-xs">
          <p className="text-[13px] font-medium">Proposed team</p>
          <div className="grid gap-2 md:grid-cols-2">
            {teamAgents.map((agent, index) => (
              <div key={index} className="rounded-md border p-2.5">
                <p className="flex flex-wrap items-center gap-1.5 text-[13px] font-medium">
                  {String(agent.name ?? "?")}
                  <Badge status="pending">{String(agent.role ?? "?")}</Badge>
                  <Badge status={String(agent.isolation) === "git_worktree" ? "running" : "pending"}>
                    {String(agent.isolation) === "git_worktree" ? "own worktree" : "shared"}
                  </Badge>
                </p>
                <p className="mt-1 font-mono text-[11px] text-muted-foreground">
                  {String(agent.model ?? proposal.team?.defaultModel ?? "server default")}
                  {modelSpecs.find((m) => m.spec === String(agent.model ?? proposal.team?.defaultModel))?.entry && (
                    <span className="ml-1 text-completed">· in registry</span>
                  )}
                </p>
                <p className="mt-1 text-[11px] text-muted-foreground">
                  {(() => {
                    const permissions = (agent.permissions as string[] | undefined) ?? [];
                    return `${permissions.length} tool grants · ${permissions.slice(0, 4).join(", ")}${permissions.length > 4 ? "…" : ""}`;
                  })()}
                </p>
              </div>
            ))}
          </div>
          <p className="text-muted-foreground">
            Policy: {String(workflowPolicy.maxConcurrent ?? 2)} parallel tasks · {String(workflowPolicy.reworkRounds ?? 1)} rework
            round(s) · approvals: {(workflowPolicy.approvals as string[] | undefined)?.join(", ") || "none"}
          </p>
        </div>

        {/* Plan DAG summary */}
        <div className="grid gap-2 rounded-lg border p-3 text-xs">
          <div className="flex items-center justify-between">
            <p className="text-[13px] font-medium">Proposed plan</p>
            <Button size="sm" variant="ghost" onClick={() => setAdjusting(!adjusting)}>
              <Pencil /> {adjusting ? "Done adjusting" : "Adjust tasks"}
            </Button>
          </div>
          {adjusting ? (
            <TaskCards draft={cards} patch={patchCards} roles={teamRoles} issues={localIssues} />
          ) : (
            <ol className="grid gap-1.5">
              {layers.map((layer, stage) =>
                layer.map((uid) => {
                  const task = cards.tasks.find((t) => t.uid === uid);
                  if (!task) return null;
                  return (
                    <li key={uid} className="flex flex-wrap items-center gap-2">
                      <span className="rounded bg-secondary px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                        {idByUid[uid] ?? "—"}
                      </span>
                      {stage > 0 && <span className="text-[10px] uppercase tracking-wider text-muted-foreground">stage {stage + 1}</span>}
                      <span className="font-medium">{task.title || "untitled"}</span>
                      <Badge status="pending">{task.role}</Badge>
                      {task.deps.length > 0 && (
                        <span className="text-muted-foreground">after {task.deps.map((d) => idByUid[d]).filter(Boolean).join(", ")}</span>
                      )}
                    </li>
                  );
                }),
              )}
            </ol>
          )}
        </div>

        {/* Server validation verdict */}
        {serverOk === null && (
          <p className="flex items-center gap-2 text-xs text-muted-foreground">
            <RefreshCw className="size-3 animate-spin" /> Checking the proposal with the server…
          </p>
        )}
        {serverOk === false && (
          <div className="rounded-md border border-failed/40 bg-failed/5 p-3 text-xs">
            <p className="font-medium">The server found problems:</p>
            <ul className="mt-1 list-disc pl-4 text-muted-foreground">
              {serverIssues.map((issue) => (
                <li key={issue.path + issue.message}>
                  <span className="font-mono text-[10px]">{issue.path}</span> — {issue.message}
                </li>
              ))}
            </ul>
          </div>
        )}
        {serverOk === true && (
          <p className="flex items-center gap-1.5 text-xs text-completed">
            <Check className="size-3.5" /> The server accepts this proposal as configured.
          </p>
        )}

        <details className="rounded-lg border p-3">
          <summary className="cursor-pointer text-xs font-medium">Generated JSON (inspection & export)</summary>
          <pre className="mt-2 max-h-72 overflow-auto whitespace-pre-wrap rounded-md bg-secondary/40 p-3 font-mono text-[11px]">
            {JSON.stringify({ team: proposal.team, plan }, null, 2)}
          </pre>
        </details>

        <div className="flex items-center justify-end gap-3">
          {!canStart && (serverOk === false || localIssues.length > 0) && (
            <span className="text-[11px] text-muted-foreground">Fix or regenerate before starting.</span>
          )}
          <Button size="sm" disabled={!canStart} onClick={approveAndStart}>
            <ListChecks /> {start.isPending ? "Starting…" : "Approve & start"}
          </Button>
        </div>
      </CardContent>
    </Card>
  );
}
