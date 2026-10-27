"use client";

/**
 * Shared builder steps (v0.12): the task-card editor and the workspace
 * validation step, used by BOTH the mission-first flow (AI proposes,
 * human adjusts) and the advanced guided flow (existing team).
 */

import { useState } from "react";
import { Check, Copy, GitBranch, RefreshCw, Scissors, Trash2, Plus } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input, Textarea } from "@/components/ui/input";
import { Card, CardContent } from "@/components/ui/card";
import { useValidateWorkspace } from "@/lib/api/hooks";
import type { WorkflowDraft, TaskCardDraft } from "@/lib/workflow-builder/draft";
import { emptyTask } from "@/lib/workflow-builder/draft";
import { cn } from "@/lib/utils";

export function idByUidRef(draft: WorkflowDraft, uid: string): string {
  const index = draft.tasks.findIndex((t) => t.uid === uid);
  return index === -1 ? "—" : `t${index + 1}`;
}

export function TaskCards({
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
  const roleFor = (index: number) => roles[index % Math.max(1, roles.length)] || "developer";

  const update = (uid: string, partial: Partial<TaskCardDraft>) =>
    patch({ tasks: draft.tasks.map((t) => (t.uid === uid ? { ...t, ...partial } : t)) });

  const toggleDep = (uid: string, depUid: string) => {
    if (uid === depUid) return;
    patch({
      tasks: draft.tasks.map((t) =>
        t.uid === uid
          ? {
              ...t,
              deps: t.deps.includes(depUid)
                ? t.deps.filter((d) => d !== depUid)
                : [...t.deps, depUid],
            }
          : t,
      ),
    });
  };

  const split = (uid: string) => {
    const index = draft.tasks.findIndex((t) => t.uid === uid);
    const task = draft.tasks[index];
    const sentences = task.description.split(/(?<=\.)\s+/).filter(Boolean);
    const half = Math.max(1, Math.ceil(sentences.length / 2));
    const first: TaskCardDraft = {
      ...task,
      title: `${task.title || "Task"} (part 1)`,
      description: sentences.slice(0, half).join(" ") || task.description,
      criteria: task.criteria.slice(0, Math.max(1, Math.ceil(task.criteria.length / 2))),
      deps: [...task.deps],
    };
    const second: TaskCardDraft = {
      ...emptyTask(task.role),
      title: `${task.title || "Task"} (part 2)`,
      description: sentences.slice(half).join(" ") || task.description,
      criteria: task.criteria.slice(Math.max(1, Math.ceil(task.criteria.length / 2))),
      deps: [],
    };
    const tasks = [...draft.tasks];
    tasks.splice(index, 1, first, second);
    second.deps = [first.uid];
    patch({ tasks });
  };

  const merge = (uid: string) => {
    const index = draft.tasks.findIndex((t) => t.uid === uid);
    const next = draft.tasks[index + 1];
    if (!next) return;
    const task = draft.tasks[index];
    const merged: TaskCardDraft = {
      uid: task.uid,
      title: `${task.title} + ${next.title}`,
      description: `${task.description}\n\n${next.description}`.trim(),
      role: task.role,
      criteria: [...task.criteria, ...next.criteria],
      deps: [...task.deps],
      extra: task.extra,
    };
    const tasks = draft.tasks
      .map((t) =>
        t.uid === merged.uid
          ? merged
          : { ...t, deps: t.deps.map((d) => (d === next.uid ? task.uid : d)) },
      )
      .filter((t) => t.uid !== next.uid);
    patch({ tasks });
  };

  return (
    <div className="grid gap-4">
      <p className="text-xs text-muted-foreground">
        Tasks run in dependency order; ids (t1, t2…) are assigned automatically in card order and
        only exist inside the JSON. Dependencies never form cycles — the builder and the server both
        refuse them.
      </p>
      {draft.tasks.map((task, index) => {
        const fieldIssues = (path: string) => issues.filter((i) => i.path === path || i.path.startsWith(`${path}.`) || i.path.startsWith(`${path}[`));
        const after = draft.tasks[index + 1];
        return (
          <Card key={task.uid}>
            <CardContent className="grid gap-3 p-4">
              <div className="flex items-center justify-between gap-2">
                <span className="flex items-center gap-2 text-[13px] font-medium">
                  <span className="rounded bg-secondary px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
                    {idByUidRef(draft, task.uid)}
                  </span>
                  Task {index + 1}
                </span>
                <div className="flex items-center gap-1">
                  <Button size="sm" variant="ghost" aria-label="Split task" disabled={draft.tasks.length >= 8} onClick={() => split(task.uid)}>
                    <Scissors /> Split
                  </Button>
                  <Button size="sm" variant="ghost" aria-label="Merge into next task" disabled={!after} onClick={() => merge(task.uid)}>
                    Merge into next
                  </Button>
                  <Button size="sm" variant="ghost" aria-label="Duplicate task" onClick={() => {
                    const copy: TaskCardDraft = { ...task, uid: `${task.uid}-copy-${Math.random().toString(36).slice(2)}`, deps: [...task.deps], extra: { ...task.extra }, criteria: [...task.criteria] };
                    const tasks = [...draft.tasks];
                    tasks.splice(index + 1, 0, copy);
                    patch({ tasks });
                  }}>
                    <Copy /> Duplicate
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-label="Delete task"
                    disabled={draft.tasks.length === 1}
                    onClick={() =>
                      patch({
                        tasks: draft.tasks
                          .filter((t) => t.uid !== task.uid)
                          .map((t) => ({ ...t, deps: t.deps.filter((d) => d !== task.uid) })),
                      })
                    }
                  >
                    <Trash2 />
                  </Button>
                </div>
              </div>
              <div className="grid gap-3 md:grid-cols-2">
                <label className="grid gap-1 text-xs">
                  <span className="font-medium">Title</span>
                  <Input value={task.title} onChange={(e) => update(task.uid, { title: e.target.value })} placeholder="Migrate the queue client" />
                  {fieldIssues(`tasks[${index}].title`).map((i) => (
                    <span key={i.message} className="text-failed">{i.message}</span>
                  ))}
                </label>
                <label className="grid gap-1 text-xs">
                  <span className="font-medium">Assigned role</span>
                  <select
                    value={task.role}
                    onChange={(e) => update(task.uid, { role: e.target.value })}
                    className="h-9 rounded-md border border-input bg-transparent px-2.5 text-[13px] text-foreground"
                  >
                    {roles.map((role) => (
                      <option key={role} value={role}>{role}</option>
                    ))}
                    {!roles.includes(task.role) && <option value={task.role}>{task.role || "pick a role"}</option>}
                  </select>
                  {fieldIssues(`tasks[${index}].role`).map((i) => (
                    <span key={i.message} className="text-failed">{i.message}</span>
                  ))}
                </label>
              </div>
              <label className="grid gap-1 text-xs">
                <span className="font-medium">What the agent should do</span>
                <Textarea value={task.description} onChange={(e) => update(task.uid, { description: e.target.value })} className="min-h-20 text-xs" />
                {fieldIssues(`tasks[${index}].description`).map((i) => (
                  <span key={i.message} className="text-failed">{i.message}</span>
                ))}
              </label>
              <label className="grid gap-1 text-xs">
                <span className="font-medium">Acceptance criteria (one per line)</span>
                <Textarea
                  value={task.criteria.join("\n")}
                  onChange={(e) => update(task.uid, { criteria: e.target.value.split("\n") })}
                  placeholder={"integration tests pass\nrunbook updated"}
                  className="min-h-16 font-mono text-xs"
                />
                {fieldIssues(`tasks[${index}].criteria`).map((i) => (
                  <span key={i.message} className="text-failed">{i.message}</span>
                ))}
              </label>
              <div className="grid gap-1 text-xs">
                <span className="font-medium">Depends on</span>
                <div className="flex flex-wrap gap-1.5">
                  {draft.tasks.filter((t) => t.uid !== task.uid).map((other) => {
                    const active = task.deps.includes(other.uid);
                    return (
                      <button
                        key={other.uid}
                        type="button"
                        aria-pressed={active}
                        onClick={() => toggleDep(task.uid, other.uid)}
                        className={cn(
                          "rounded-md border px-2 py-1 text-[11px]",
                          active ? "border-primary bg-primary/10 text-foreground" : "text-muted-foreground",
                        )}
                      >
                        {other.title || idByUidRef(draft, other.uid)}
                      </button>
                    );
                  })}
                  {draft.tasks.length === 1 && <span className="text-muted-foreground">No other tasks yet.</span>}
                </div>
                {fieldIssues(`tasks[${index}].deps`).map((i) => (
                  <span key={i.message} className="text-failed">{i.message}</span>
                ))}
              </div>
            </CardContent>
          </Card>
        );
      })}
      <Button
        variant="outline"
        size="sm"
        className="justify-self-start"
        onClick={() => patch({ tasks: [...draft.tasks, emptyTask(roleFor(draft.tasks.length))] })}
      >
        <Plus /> Add task
      </Button>
      {issues.some((i) => i.path === "tasks" && i.message.includes("cycle")) && (
        <p className="rounded-md border border-failed/40 bg-failed/5 p-2.5 text-xs text-failed">
          The dependencies form a cycle — no task in the loop can ever start. Remove a dependency to
          break it.
        </p>
      )}
    </div>
  );
}

export function WorkspaceStep({ draft, patch }: { draft: WorkflowDraft; patch: (partial: Partial<WorkflowDraft>) => void }) {
  const validate = useValidateWorkspace();
  const [path, setPath] = useState(draft.workspace);
  const info = validate.data;

  return (
    <div className="grid gap-4">
      <p className="text-xs text-muted-foreground">
        The server runs the workflow inside a git repository and integrates each task by merging its
        worktree. Pick a validated workspace or enter a path — the server checks it either way.
      </p>
      {draft.recents.length > 0 && (
        <div className="grid gap-1.5">
          <p className="text-xs font-medium">Known workspaces</p>
          {draft.recents.map((recent) => (
            <button
              key={recent}
              type="button"
              onClick={() => setPath(recent)}
              className="truncate rounded-md border px-2.5 py-1.5 text-left font-mono text-[11px] text-muted-foreground hover:bg-accent"
            >
              {recent}
            </button>
          ))}
        </div>
      )}
      <label className="grid gap-1 text-xs">
        <span className="font-medium">Repository path</span>
        <Input
          value={path}
          onChange={(e) => setPath(e.target.value)}
          placeholder="/absolute/path/to/repo"
          className="font-mono text-xs"
          autoComplete="off"
        />
      </label>
      <div className="flex gap-2">
        <Button
          size="sm"
          variant="outline"
          disabled={path.trim() === "" || validate.isPending}
          onClick={() =>
            validate.mutate(path.trim(), {
              onSuccess: (result) => {
                if (result.isGitRepo) {
                  // Confirm-only: choosing the workspace stays an explicit
                  // operator decision (the engine integrates into it).
                  patch({
                    recents: [path.trim(), ...draft.recents.filter((r) => r !== path.trim())].slice(0, 4),
                  });
                } else {
                  patch({ workspace: "" });
                }
              },
            })
          }
        >
          {validate.isPending ? <RefreshCw className="animate-spin" /> : <GitBranch />} Validate workspace
        </Button>
        {info?.isGitRepo && !validate.isPending && (
          <Button size="sm" onClick={() => patch({ workspace: info.path })} variant={draft.workspace === info.path ? "default" : "outline"}>
            {draft.workspace === info.path ? (
              <>
                <Check /> Workspace selected
              </>
            ) : (
              "Use this workspace"
            )}
          </Button>
        )}
      </div>
      {validate.isError && (
        <p className="rounded-md border border-failed/40 bg-failed/5 p-2.5 text-xs text-failed">
          The workspace could not be validated: {validate.error instanceof Error ? validate.error.message : "request failed"}
        </p>
      )}
      {info && (
        <div className="grid gap-1 rounded-md border p-3 text-xs">
          <p className="font-medium">{info.isGitRepo ? "Valid workspace" : "Cannot use this path"}</p>
          {info.isGitRepo ? (
            <>
              <p className="text-muted-foreground">Branch: <span className="font-mono">{info.branch ?? "?"}</span></p>
              <p className="text-muted-foreground">Integration target: <span className="font-mono">{info.branch ?? "?"}</span></p>
              <p className="text-muted-foreground">
                Working tree: {info.dirty ? `${info.dirtyCount} uncommitted path(s) — the integrator needs a clean tree at delivery` : "clean"}
              </p>
              <p className="text-muted-foreground">Worktrees: {info.worktreeCompatible ? "supported" : "unavailable (required for isolation)"}</p>
            </>
          ) : (
            <p className="text-failed">{info.error}</p>
          )}
        </div>
      )}
    </div>
  );
}
