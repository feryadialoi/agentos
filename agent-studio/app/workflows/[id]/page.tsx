"use client";

import { useMemo, useState } from "react";
import { useParams, useRouter } from "next/navigation";
import { useQueryClient } from "@tanstack/react-query";
import {
  ArrowLeft,
  Ban,
  Check,
  CircleAlert,
  FileDiff,
  GitMerge,
  ListTree,
  MessageSquareText,
  ShieldCheck,
  X,
} from "lucide-react";
import { useWorkflow, useCancelWorkflow, useDecideApproval, usePendingApprovals, queryKeys } from "@/lib/api/hooks";
import { ApiError } from "@/lib/api/client";
import { useWorkflowFeed } from "@/lib/events/use-workflow-feed";
import { approvalOutcome, deriveWorkflowState, isCancelledDecision } from "@/lib/events/derive";
import { WorkflowGraph } from "@/features/workflows/graph";
import { PageHeader } from "@/components/layout/page-header";
import { Badge, statusTone } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogFooter, DialogHeader, DialogTitle, DialogDescription } from "@/components/ui/dialog";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { EmptyState, Skeleton, Separator } from "@/components/ui/misc";
import { formatDuration, formatMs, formatTokens, cn } from "@/lib/utils";
import { toast } from "@/components/layout/toast";
import type { WorkflowTask } from "@/lib/api/types";

export default function WorkflowDetailPage() {
  const params = useParams<{ id: string }>();
  const id = params.id;
  const router = useRouter();
  const snapshotQuery = useWorkflow(id);
  const { events, mode } = useWorkflowFeed(id);
  const [selectedTaskId, setSelectedTaskId] = useState<string | null>(null);

  const snapshot = snapshotQuery.data;
  const derived = useMemo(() => deriveWorkflowState(events), [events]);

  // Pending approvals: the server's canonical aggregation (v0.12) filtered
  // to this workflow, with the event-log derivation as the instant local
  // view while the endpoint poll is in flight. Badge + panel read the
  // same list, so this page cannot disagree with the Approval Inbox.
  const canonicalApprovals = usePendingApprovals();
  const pendingApprovals = useMemo(() => {
    const fromServer = canonicalApprovals.data?.filter((a) => a.workflowId === id);
    if (fromServer && canonicalApprovals.isSuccess) {
      return fromServer.map((a) => ({
        fingerprint: a.fingerprint,
        action:
          typeof a.action === "string"
            ? a.action
            : JSON.stringify(a.action),
        requestedSeq: a.requestedAtMs,
        actionKind: a.actionKind,
      }));
    }
    return derived.pendingApprovals;
  }, [canonicalApprovals.data, canonicalApprovals.isSuccess, derived.pendingApprovals, id]);

  // Live task rows: snapshot is authoritative for stable fields; event
  // transitions override state/assignment between snapshot refreshes.
  const tasks: WorkflowTask[] = useMemo(() => {
    const base = snapshot?.tasks ?? [];
    return base.map((task) => {
      const runtime = derived.tasks.get(task.id);
      if (!runtime) return task;
      return {
        ...task,
        state: runtime.state,
        assignedTo: runtime.assignedTo ?? task.assignedTo,
      };
    });
  }, [snapshot?.tasks, derived]);

  const selectedTask = tasks.find((t) => t.id === selectedTaskId) ?? null;
  const failedDeps = useMemo(() => {
    const failed = new Set(tasks.filter((t) => t.state === "failed").map((t) => t.id));
    return failed;
  }, [tasks]);

  const active = !snapshot || !["completed", "failed", "cancelled"].includes(snapshot.phase);
  const cancel = useCancelWorkflow(id);

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title={
          <button
            onClick={() => router.push("/workflows")}
            className="group inline-flex items-center gap-2 text-left"
          >
            <ArrowLeft className="size-4 text-muted-foreground transition-colors group-hover:text-foreground" />
            <span className="truncate">{snapshot?.goal ?? id}</span>
          </button>
        }
        description={
          snapshot && (
            <span className="flex flex-wrap items-center gap-2" data-testid="workflow-header">
              <Badge status={statusTone(snapshot.phase)} data-testid="phase-badge">
                {snapshot.phase}
              </Badge>
              <span className="font-mono text-[11px]">{id.slice(0, 13)}</span>
              <span>
                {tasks.filter((t) => t.state === "completed").length}/{tasks.length} tasks
              </span>
              <span className={cn("text-[11px]", mode === "sse" ? "text-completed" : "text-blocked")}>
                {mode === "sse" ? "live stream" : "polling fallback"}
              </span>
            </span>
          )
        }
        actions={
          active && (
            <Button
              variant="destructive"
              size="sm"
              onClick={() =>
                cancel.mutate(undefined, {
                  onSuccess: () => toast("info", "Cancel requested", `${id.slice(0, 13)} will wind down`),
                  onError: (error) => toast("error", "Cancel failed", String(error)),
                })
              }
            >
              <Ban /> Cancel workflow
            </Button>
          )
        }
      />

      {snapshotQuery.isLoading ? (
        <div className="grid gap-3 p-6">
          <Skeleton className="h-8 w-1/3" />
          <Skeleton className="h-64 w-full" />
        </div>
      ) : !snapshot ? (
        <div className="p-6">
          <EmptyState
            icon={CircleAlert}
            title={
              snapshotQuery.error instanceof ApiError && snapshotQuery.error.status === 404
                ? "Workflow not found"
                : "Workflow snapshot could not be loaded"
            }
            description={snapshotQuery.error instanceof Error ? snapshotQuery.error.message : undefined}
            action={<Button variant="outline" onClick={() => router.push("/workflows")}>Back to workflows</Button>}
          />
        </div>
      ) : (
        <Tabs defaultValue="graph" className="flex min-h-0 flex-1 flex-col gap-0">
          <div className="border-b px-6 py-2">
            <TabsList>
              <TabsTrigger value="graph">
                <ListTree className="size-3.5" /> Graph
              </TabsTrigger>
              <TabsTrigger value="timeline">Timeline</TabsTrigger>
              <TabsTrigger value="messages">
                <MessageSquareText className="size-3.5" /> Messages
              </TabsTrigger>
              <TabsTrigger value="approvals">
                <ShieldCheck className="size-3.5" /> Approvals
                {pendingApprovals.length > 0 && (
                  <Badge status="approval">{pendingApprovals.length}</Badge>
                )}
              </TabsTrigger>
              <TabsTrigger value="report">
                <FileDiff className="size-3.5" /> Report
              </TabsTrigger>
            </TabsList>
          </div>

          <TabsContent value="graph" className="relative min-h-0 flex-1">
            <div className="absolute inset-0 bottom-0 flex">
              <div className="min-w-0 flex-1">
                <WorkflowGraph
                  tasks={tasks}
                  selectedTaskId={selectedTaskId}
                  onSelectTask={setSelectedTaskId}
                  failedDependencyIds={failedDeps}
                />
              </div>
              {selectedTask && (
                <TaskInspector
                  task={selectedTask}
                  onClose={() => setSelectedTaskId(null)}
                  runtime={derived.tasks.get(selectedTask.id)}
                />
              )}
            </div>
          </TabsContent>

          <TabsContent value="timeline" className="overflow-y-auto px-6 pb-6">
            <EventTimeline events={events} />
          </TabsContent>

          <TabsContent value="messages" className="overflow-y-auto px-6 pb-6">
            <MessageLog messages={derived.messages} />
          </TabsContent>

          <TabsContent value="approvals" className="overflow-y-auto px-6 pb-6">
            <ApprovalPanel workflowId={id} derived={derived} pendingApprovals={pendingApprovals} />
          </TabsContent>

          <TabsContent value="report" className="overflow-y-auto px-6 pb-6">
            <DeliveryReport snapshot={snapshot} />
          </TabsContent>
        </Tabs>
      )}
    </div>
  );
}

// ---------------------------------------------------------------- inspector

function TaskInspector({
  task,
  runtime,
  onClose,
}: {
  task: WorkflowTask;
  runtime?: ReturnType<typeof deriveWorkflowState>["tasks"] extends Map<string, infer V> ? V : never;
  onClose: () => void;
}) {
  return (
    <aside className="flex w-96 shrink-0 flex-col overflow-y-auto border-l bg-card" aria-label={`Task ${task.id} inspector`}>
      <div className="flex items-center justify-between border-b p-3">
        <div className="flex items-center gap-2">
          <Badge status={statusTone(task.state)}>{task.state}</Badge>
          <span className="font-mono text-[11px] text-muted-foreground">{task.id}</span>
        </div>
        <Button variant="ghost" size="icon-sm" onClick={onClose} aria-label="Close inspector">
          <X className="size-3.5" />
        </Button>
      </div>
      <div className="flex flex-col gap-4 p-4 text-[13px]">
        <div>
          <p className="font-medium leading-snug">{task.title}</p>
          <p className="mt-1 text-xs text-muted-foreground">role: {task.role}</p>
        </div>
        <dl className="grid grid-cols-2 gap-2 text-xs">
          <div>
            <dt className="text-muted-foreground">Agent</dt>
            <dd className="font-mono">{task.assignedTo ?? "—"}</dd>
          </div>
          <div>
            <dt className="text-muted-foreground">Attempts</dt>
            <dd className="font-mono">{task.attempts}</dd>
          </div>
          <div>
            <dt className="text-muted-foreground">Rework rounds</dt>
            <dd className="font-mono">{task.reworkRounds}</dd>
          </div>
          <div>
            <dt className="text-muted-foreground">Integrated</dt>
            <dd>{task.integrated ? <GitMerge className="size-3.5 text-completed" /> : "—"}</dd>
          </div>
        </dl>
        {task.deps.length > 0 && (
          <div className="text-xs">
            <p className="text-muted-foreground">Depends on</p>
            <p className="mt-0.5 font-mono">{task.deps.join(", ")}</p>
          </div>
        )}
        {task.detail && (
          <div className="text-xs">
            <p className="text-muted-foreground">Latest detail</p>
            <p className="mt-0.5 whitespace-pre-wrap rounded-md bg-secondary/60 p-2 font-mono text-[11px]">{task.detail}</p>
          </div>
        )}
        {runtime && runtime.transitions.length > 0 && (
          <div className="text-xs">
            <p className="text-muted-foreground">Transitions</p>
            <ol className="mt-1 flex flex-col gap-1">
              {runtime.transitions.map((t, index) => (
                <li key={index} className="flex items-center gap-2">
                  <Badge status={statusTone(t.to)}>{t.to}</Badge>
                  <span className="text-muted-foreground">{t.reason}</span>
                </li>
              ))}
            </ol>
          </div>
        )}
      </div>
    </aside>
  );
}

// ---------------------------------------------------------------- timeline

function EventTimeline({ events }: { events: { seq: number; event: { type: string; [k: string]: unknown } }[] }) {
  if (events.length === 0) {
    return <EmptyState title="No events yet" description="Live events appear here as the workflow executes." />;
  }
  return (
    <ol className="flex flex-col">
      {events.map(({ seq, event }) => (
        <li key={seq} className="flex gap-3 text-xs">
          <div className="flex flex-col items-center">
            <span className="mt-1.5 size-1.5 shrink-0 rounded-full bg-muted-foreground/60" aria-hidden />
            <span className="w-px flex-1 bg-border" aria-hidden />
          </div>
          <div className="flex flex-wrap items-baseline gap-2 pb-4">
            <span className="font-mono text-[10px] text-muted-foreground/70">#{seq}</span>
            <span className="font-mono text-[11px] text-muted-foreground">{event.type}</span>
            <span className="text-foreground/90">{describeEvent(event)}</span>
          </div>
        </li>
      ))}
    </ol>
  );
}

function describeEvent(event: { type: string; [k: string]: unknown }): string {
  switch (event.type) {
    case "workflow_started":
      return String(event.goal ?? "");
    case "workflow_phase_changed":
      return `${event.from} → ${event.to} · ${event.reason}`;
    case "workflow_terminal":
      return `${event.phase} · ${event.detail}`;
    case "task_transition":
      return `${event.task_id}: ${event.from} → ${event.to} · ${event.reason}`;
    case "task_assigned":
      return `${event.task_id} → ${event.agent} (${event.role})`;
    case "gate_evaluated":
      return `${event.gate} = ${event.verdict} (round ${event.round})`;
    case "integration_outcome":
      return `${event.task_id}: ${event.detail}`;
    case "rework_scheduled":
      return `${event.task_id} rework round ${event.round}: ${event.reason}`;
    case "approval_requested":
      return String(event.action ?? "");
    case "approval_decided": {
      const authority = String(event.authority ?? "");
      const cancelled = typeof event.cancelled === "boolean" ? event.cancelled : undefined;
      return approvalOutcome({
        approved: event.approved === true,
        authority,
        cancelled: isCancelledDecision({ cancelled, authority }),
      }).text;
    }
    case "message_recorded": {
      const message = event.message as { from?: string; to?: string } | undefined;
      return `${message?.from ?? "?"} → ${message?.to ?? "?"}`;
    }
    default:
      return "";
  }
}

// ---------------------------------------------------------------- messages

function payloadText(payload: Record<string, unknown> | undefined): string {
  if (!payload) return "";
  if (payload.type === "text") return String(payload.text ?? "");
  if (payload.type === "artifact")
    return `${payload.summary ?? ""}${payload.files_touched ? `\nfiles: ${(payload.files_touched as string[]).join(", ")}` : ""}`;
  if (payload.type === "review")
    return `verdict: ${payload.verdict}\nfindings: ${(payload.findings as string[] | undefined)?.join("; ") || "none"}`;
  if (payload.type === "question") return String(payload.question ?? "");
  if (payload.type === "escalation") return String(payload.reason ?? "");
  return JSON.stringify(payload, null, 2);
}

function MessageLog({ messages }: { messages: { id: string; from: string; to: string; kind: string; taskId?: string | null; createdAtMs: number; payload: Record<string, unknown> }[] }) {
  if (messages.length === 0) {
    return (
      <EmptyState
        icon={MessageSquareText}
        title="No coordination messages recorded"
        description="Agents post assignments, artifacts, reviews, questions and escalations here as the workflow runs."
      />
    );
  }
  return (
    <ol className="flex flex-col gap-3">
      {messages.map((m) => (
        <li key={m.id} className="rounded-lg border bg-card p-3">
          <div className="flex flex-wrap items-center gap-2 text-[11px] text-muted-foreground">
            <span className="font-mono text-foreground">{m.from}</span>
            <span>→</span>
            <span className="font-mono text-foreground">{m.to}</span>
            <Badge status="outline">{m.kind.replace(/_/g, " ")}</Badge>
            {m.taskId ? <span className="font-mono">{m.taskId}</span> : null}
            <span className="ml-auto">{formatMs(m.createdAtMs)}</span>
          </div>
          <p className="mt-1.5 whitespace-pre-wrap font-mono text-xs leading-relaxed">{payloadText(m.payload)}</p>
        </li>
      ))}
    </ol>
  );
}

// ---------------------------------------------------------------- approvals

function ApprovalPanel({
  workflowId,
  derived,
  pendingApprovals,
}: {
  workflowId: string;
  derived: ReturnType<typeof deriveWorkflowState>;
  pendingApprovals: { fingerprint: string; action: string; requestedSeq: number }[];
}) {
  const decide = useDecideApproval(workflowId);
  const client = useQueryClient();
  const [confirming, setConfirming] = useState<{ fingerprint: string; action: string; approved: boolean } | null>(null);
  const [reason, setReason] = useState("");

  const act = (approved: boolean) => {
    if (!confirming) return;
    decide.mutate(
      { fingerprint: confirming.fingerprint, approved, reason: reason.trim() || undefined },
      {
        onSuccess: (result) => {
          toast("success", result.approved ? "Delivery approved" : "Delivery rejected", `${workflowId.slice(0, 13)} continues`);
          setConfirming(null);
          setReason("");
          void client.invalidateQueries({ queryKey: queryKeys.workflow(workflowId) });
        },
        onError: (error) => toast("error", "Decision failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  return (
    <div className="flex flex-col gap-6">
      <section>
        <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">Pending</h2>
        {pendingApprovals.length === 0 ? (
          <EmptyState icon={ShieldCheck} title="No pending approvals" description="High-impact actions (delivery to the parent branch, external side effects) appear here when the workflow requests them." />
        ) : (
          <ul className="flex flex-col gap-2">
            {pendingApprovals.map((a) => (
              <li key={a.fingerprint} className="flex flex-col gap-2 rounded-lg border border-approval/40 bg-approval/5 p-3">
                <div className="flex items-center justify-between gap-3">
                  <p className="text-[13px] font-medium">{a.action}</p>
                  <div className="flex shrink-0 gap-2">
                    <Button
                      size="sm"
                      variant="success"
                      onClick={() => setConfirming({ ...a, approved: true })}
                    >
                      <Check /> Approve
                    </Button>
                    <Button size="sm" variant="destructive" onClick={() => setConfirming({ ...a, approved: false })}>
                      <X /> Reject
                    </Button>
                  </div>
                </div>
                <p className="font-mono text-[10px] text-muted-foreground">{a.fingerprint.slice(0, 24)}…</p>
              </li>
            ))}
          </ul>
        )}
      </section>
      {derived.approvalHistory.length > 0 && (
        <section>
          <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">History</h2>
          <ul className="flex flex-col gap-1 text-xs">
            {derived.approvalHistory.map((h) => {
              const outcome = approvalOutcome(h);
              return (
                <li key={`${h.fingerprint}-${h.seq}`} className="flex items-center gap-2">
                  <Badge status={outcome.tone}>{outcome.label}</Badge>
                  <span className="font-mono text-[10px] text-muted-foreground">{h.fingerprint.slice(0, 24)}…</span>
                  {outcome.by && <span className="text-muted-foreground">by {outcome.by}</span>}
                </li>
              );
            })}
          </ul>
        </section>
      )}

      <Dialog open={confirming !== null} onOpenChange={(open) => !open && setConfirming(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>{confirming?.approved ? "Approve this action?" : "Reject this action?"}</DialogTitle>
            <DialogDescription>
              {confirming?.approved
                ? "The engine resumes the requested operation. Decisions are enforced by the server; this dialog records intent."
                : "The workflow escalates or winds down along its failure policy."}
            </DialogDescription>
          </DialogHeader>
          <p className="rounded-md bg-secondary/60 p-2.5 font-mono text-[11px]">{confirming?.action}</p>
          <label className="mt-2 flex flex-col gap-1 text-xs text-muted-foreground">
            Reason (optional, saved with the decision)
            <input
              value={reason}
              maxLength={500}
              onChange={(e) => setReason(e.target.value)}
              className="h-8 rounded-md border border-input bg-transparent px-2.5 text-[13px] text-foreground"
              placeholder="context for the audit trail"
            />
          </label>
          <DialogFooter>
            <Button variant="outline" onClick={() => setConfirming(null)}>Cancel</Button>
            <Button
              variant={confirming?.approved ? "success" : "destructive"}
              disabled={decide.isPending}
              onClick={() => act(confirming!.approved)}
            >
              {confirming?.approved ? "Approve" : "Reject"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
}

// ---------------------------------------------------------------- report

function DeliveryReport({ snapshot }: { snapshot: NonNullable<ReturnType<typeof useWorkflow>["data"]> }) {
  const report = snapshot.report;
  if (!report) {
    return (
      <EmptyState
        title="No delivery report yet"
        description="The report (changed files, gates, metrics, integration tip) is produced when the workflow reaches delivery."
      />
    );
  }
  return (
    <div className="flex flex-col gap-5">
      <section className="grid grid-cols-2 gap-3 md:grid-cols-4">
        <Metric label="Turns" value={report.metrics.turns} />
        <Metric label="Tool calls" value={report.metrics.tool_calls} />
        <Metric label="Tokens in / out" value={`${formatTokens(report.metrics.input_tokens)} / ${formatTokens(report.metrics.output_tokens)}`} />
        <Metric label="Duration" value={formatDuration(report.metrics.duration_ms)} />
        <Metric label="Task executions" value={report.metrics.task_executions} />
        <Metric label="Rework rounds" value={report.metrics.rework_rounds} />
        <Metric label="Conflicts" value={report.metrics.conflicts} />
        <Metric label="Integration tip" value={report.integration_tip ? `${report.integration_tip.slice(0, 12)}…` : "—"} mono />
      </section>

      <section>
        <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">Quality gates</h2>
        <ul className="flex flex-col gap-1.5">
          {report.gates.map((gate, index) => (
            <li key={index} className="flex items-center gap-2 rounded-md border bg-card p-2.5 text-xs">
              <Badge status={statusTone(gate.verdict)}>{gate.verdict}</Badge>
              <span className="font-medium">{gate.gate}</span>
              <span className="text-muted-foreground">round {gate.round}</span>
            </li>
          ))}
          {report.gates.length === 0 && <p className="text-xs text-muted-foreground">No gate results recorded.</p>}
        </ul>
      </section>

      <section>
        <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">Changed files</h2>
        {report.changed_files.length > 0 ? (
          <ul className="rounded-md border bg-card font-mono text-xs">
            {report.changed_files.map((file, index) => (
              <li key={file} className={cn("px-3 py-1.5", index % 2 === 1 && "bg-secondary/40")}>
                {file}
              </li>
            ))}
          </ul>
        ) : (
          <p className="text-xs text-muted-foreground">No file changes recorded.</p>
        )}
        {report.diff_stat && (
          <>
            <Separator className="my-2" />
            <pre className="overflow-x-auto whitespace-pre-wrap font-mono text-[11px] text-muted-foreground">{report.diff_stat}</pre>
          </>
        )}
      </section>

      {report.unresolved.length > 0 && (
        <section>
          <h2 className="mb-2 flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wider text-failed">
            <CircleAlert className="size-3.5" /> Unresolved
          </h2>
          <ul className="flex list-disc flex-col gap-1 pl-5 text-xs text-failed">
            {report.unresolved.map((issue, index) => (
              <li key={index}>{issue}</li>
            ))}
          </ul>
        </section>
      )}
    </div>
  );
}

function Metric({ label, value, mono }: { label: string; value: string | number; mono?: boolean }) {
  return (
    <div className="rounded-lg border bg-card p-3">
      <p className="text-[10px] uppercase tracking-wider text-muted-foreground">{label}</p>
      <p className={cn("mt-1 text-sm font-semibold", mono && "font-mono text-xs")}>{value}</p>
    </div>
  );
}
