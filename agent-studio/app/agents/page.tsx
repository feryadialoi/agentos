"use client";

/**
 * Agent Workspace: a directory of the agents in flight. The server keeps
 * no agent registry — agents exist per workflow, discovered from
 * task_assigned events and task runtime assignments. This page aggregates
 * one selected active workflow's agents: their tasks, coordination
 * messages and state counts.
 */

import { useMemo, useState } from "react";
import Link from "next/link";
import { Bot } from "lucide-react";
import { useWorkflows, useWorkflowEvents } from "@/lib/api/hooks";
import { deriveWorkflowState, type DerivedWorkflowState, type TaskRuntime } from "@/lib/events/derive";
import { PageHeader } from "@/components/layout/page-header";
import { Badge, statusTone } from "@/components/ui/badge";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import { cn, formatMs } from "@/lib/utils";
import type { AgentMessage, SequencedEvent } from "@/lib/api/types";

const TERMINAL_PHASES = ["completed", "failed", "cancelled"];

export default function AgentWorkspacePage() {
  const workflowsQuery = useWorkflows();
  const workflows = useMemo(() => workflowsQuery.data ?? [], [workflowsQuery.data]);
  const active = useMemo(
    () => workflows.filter((w) => !TERMINAL_PHASES.includes(w.phase)),
    [workflows],
  );

  const [selectedId, setSelectedId] = useState<string | null>(null);
  // Fall back to the first active workflow whenever the selection leaves
  // the active set (e.g. the selected workflow reached a terminal phase).
  const currentId =
    selectedId !== null && active.some((w) => w.id === selectedId)
      ? selectedId
      : active[0]?.id ?? null;

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Agent Workspace"
        description="Agents discovered across active team workflows — assignments, coordination messages and task state."
      />

      {active.length > 1 && (
        <div className="flex flex-wrap items-center gap-1.5 border-b px-6 py-2" role="tablist" aria-label="Active workflows">
          <span className="mr-1 text-[11px] uppercase tracking-wider text-muted-foreground">Workflow</span>
          {active.map((w, index) => (
            <button
              key={w.id}
              type="button"
              role="tab"
              id={`agent-tab-${w.id}`}
              aria-selected={w.id === currentId}
              aria-controls="agent-workflow-panel"
              tabIndex={w.id === currentId ? 0 : -1}
              onKeyDown={(event) => {
                // Roving focus: arrows move selection, Home/End jump.
                const delta = event.key === "ArrowRight" ? 1 : event.key === "ArrowLeft" ? -1 : 0;
                if (delta === 0) return;
                event.preventDefault();
                const next = (index + delta + active.length) % active.length;
                setSelectedId(active[next].id);
                document.getElementById(`agent-tab-${active[next].id}`)?.focus();
              }}
              onClick={() => setSelectedId(w.id)}
              title={w.goal}
              className={cn(
                "max-w-72 truncate rounded-md px-2.5 py-1 text-xs font-medium transition-colors focus-visible:outline focus-visible:outline-2 focus-visible:outline-primary",
                w.id === currentId
                  ? "bg-secondary text-foreground"
                  : "text-muted-foreground hover:bg-accent hover:text-foreground",
              )}
            >
              {w.goal}
            </button>
          ))}
        </div>
      )}

      <div
        id="agent-workflow-panel"
        role="tabpanel"
        aria-labelledby={`agent-tab-${currentId}`}
        className="flex flex-col gap-4 overflow-y-auto p-6"
      >
        {workflowsQuery.isLoading ? (
          <div className="grid gap-3">
            <Skeleton className="h-40 w-full" />
            <Skeleton className="h-40 w-full" />
          </div>
        ) : active.length === 0 ? (
          <EmptyState
            icon={Bot}
            title="No agents in flight"
            description="Agents appear here while a team workflow executes."
          />
        ) : (
          <WorkflowAgents workflowId={currentId} />
        )}

        <p className="text-xs text-muted-foreground">
          Per-agent token usage is not reported by the team workflow surface; token totals live in each workflow&apos;s delivery report.
        </p>
      </div>
    </div>
  );
}

interface AgentCardModel {
  name: string;
  role: string | null;
  tasks: TaskRuntime[];
  messages: AgentMessage[];
  counts: { running: number; completed: number; failed: number };
}

/** Agents exist only as task assignments + message traffic in the event
 * log: group task runtimes by assignedTo, attach roles (task_assigned)
 * and each agent's side of the message log. */
function buildAgents(events: SequencedEvent[], derived: DerivedWorkflowState): AgentCardModel[] {
  const roles = new Map<string, string>();
  for (const { event } of events) {
    if (event.type === "task_assigned") roles.set(event.agent, event.role);
  }

  const byAgent = new Map<string, TaskRuntime[]>();
  for (const task of derived.tasks.values()) {
    if (!task.assignedTo) continue;
    const list = byAgent.get(task.assignedTo);
    if (list) list.push(task);
    else byAgent.set(task.assignedTo, [task]);
  }

  return [...byAgent.entries()]
    .map(([name, tasks]) => ({
      name,
      role: roles.get(name) ?? null,
      tasks,
      messages: derived.messages.filter((m) => m.from === name || m.to === name),
      counts: {
        running: tasks.filter((t) => t.state === "running" || t.state === "assigned").length,
        completed: tasks.filter((t) => t.state === "completed").length,
        failed: tasks.filter((t) => t.state === "failed").length,
      },
    }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

function WorkflowAgents({ workflowId }: { workflowId: string | null }) {
  const { data: events } = useWorkflowEvents(workflowId);
  const derived = useMemo(() => deriveWorkflowState(events ?? []), [events]);
  const agents = useMemo(() => buildAgents(events ?? [], derived), [events, derived]);

  if (!workflowId) return null;
  if (agents.length === 0) {
    return (
      <EmptyState
        icon={Bot}
        title="No agents in flight"
        description="Agents appear here while a team workflow executes."
      />
    );
  }
  return (
    <ul className="flex flex-col gap-3" aria-label="Agents">
      {agents.map((agent) => (
        <AgentCard key={agent.name} agent={agent} workflowId={workflowId} />
      ))}
    </ul>
  );
}

const MESSAGE_PAGE = 10;

function AgentCard({ agent, workflowId }: { agent: AgentCardModel; workflowId: string }) {
  const [showAll, setShowAll] = useState(false);
  const visible = showAll ? agent.messages : agent.messages.slice(-MESSAGE_PAGE);

  return (
    <li className="flex flex-col gap-3 rounded-lg border bg-card p-4">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-mono text-[13px] font-semibold">{agent.name}</span>
        {agent.role && <Badge status="outline">{agent.role}</Badge>}
        <span className="ml-auto flex items-center gap-3 text-[11px]">
          <Count value={agent.counts.running} label="running" tone="text-running" />
          <Count value={agent.counts.completed} label="completed" tone="text-completed" />
          <Count value={agent.counts.failed} label="failed" tone="text-failed" />
          <Link
            href={`/workflows/${workflowId}`}
            className="text-xs font-medium text-primary underline-offset-4 hover:underline"
          >
            Open workflow →
          </Link>
        </span>
      </div>

      {agent.tasks.length > 0 && (
        <ul className="flex flex-col divide-y rounded-md border">
          {agent.tasks.map((t) => (
            <li key={t.taskId} className="flex items-center gap-2 px-3 py-1.5 text-xs">
              <Badge status={statusTone(t.state)}>{t.state}</Badge>
              <span className="font-mono">{t.taskId}</span>
              <span className="ml-auto text-[11px] text-muted-foreground">
                {t.transitions.length} transition{t.transitions.length === 1 ? "" : "s"}
              </span>
            </li>
          ))}
        </ul>
      )}

      {agent.messages.length > 0 && (
        <div className="flex flex-col gap-1.5">
          <p className="text-[11px] uppercase tracking-wider text-muted-foreground">Messages</p>
          <ul className="flex flex-col gap-1.5">
            {visible.map((m) => (
              <li key={m.id} className="rounded-md bg-secondary/60 px-2.5 py-1.5">
                <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
                  <span className="font-mono text-foreground">{m.from}</span>
                  <span>→</span>
                  <span className="font-mono text-foreground">{m.to}</span>
                  <Badge status="outline">{m.kind.replace(/_/g, " ")}</Badge>
                  {m.taskId ? <span className="font-mono">{m.taskId}</span> : null}
                  <span className="ml-auto">{formatMs(m.createdAtMs)}</span>
                </div>
                <p className="mt-1 whitespace-pre-wrap font-mono text-xs leading-relaxed">{payloadSummary(m.payload)}</p>
              </li>
            ))}
          </ul>
          {agent.messages.length > MESSAGE_PAGE && (
            <button
              type="button"
              onClick={() => setShowAll((v) => !v)}
              className="self-start text-xs font-medium text-primary underline-offset-4 hover:underline"
            >
              {showAll ? "Show latest 10" : `Show all ${agent.messages.length} messages`}
            </button>
          )}
        </div>
      )}
    </li>
  );
}

function Count({ value, label, tone }: { value: number; label: string; tone: string }) {
  return (
    <span className={cn(value > 0 ? tone : "text-muted-foreground")}>
      {value} {label}
    </span>
  );
}

/** One-line summary of a message payload, mirroring the wire payload kinds. */
function payloadSummary(payload: Record<string, unknown> | undefined): string {
  if (!payload) return "";
  if (payload.type === "text") return String(payload.text ?? "");
  if (payload.type === "artifact") return String(payload.summary ?? "");
  if (payload.type === "review") return `verdict: ${payload.verdict ?? "—"}`;
  if (payload.type === "question") return String(payload.question ?? "");
  if (payload.type === "escalation") return String(payload.reason ?? "");
  return JSON.stringify(payload);
}
