"use client";

/**
 * Mission Control: the operating overview. Everything shown is derived
 * from real server data — the workflow list plus each active workflow's
 * durable event log (approvals pending, blocked/failed tasks, phase).
 * No synthetic metrics.
 */
"use client";

import { useMemo } from "react";
import Link from "next/link";
import {
  Activity,
  CircleAlert,
  ShieldCheck,
  Workflow as WorkflowIcon,
  Clock,
} from "lucide-react";
import { useWorkflows, useWorkflowEvents, usePendingApprovals } from "@/lib/api/hooks";
import { deriveWorkflowState } from "@/lib/events/derive";
import { PageHeader } from "@/components/layout/page-header";
import { Badge, statusTone } from "@/components/ui/badge";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import { relativeTime } from "@/lib/utils";
import type { WorkflowSummary } from "@/lib/api/types";

export default function MissionControlPage() {
  const workflowsQuery = useWorkflows();
  const workflows = workflowsQuery.data ?? [];
  const active = workflows.filter((w) => !["completed", "failed", "cancelled"].includes(w.phase));
  const terminal = workflows.filter((w) => ["completed", "failed", "cancelled"].includes(w.phase));

  // Canonical count: the server's cross-workflow pending-approval
  // aggregation (v0.12) — the same source the Approval Inbox and
  // workflow detail read, so the numbers cannot disagree.
  const approvals = usePendingApprovals();

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Mission Control"
        description="Live state of every autonomous team execution on this server."
      />
      <div className="flex flex-col gap-6 p-6">
        <section className="grid grid-cols-2 gap-3 md:grid-cols-3" aria-label="Totals">
          <Link href="/workflows">
            <Total icon={WorkflowIcon} label="Active workflows" value={active.length} />
          </Link>
          <Link href="/approvals">
            {approvals.isError ? (
              <Total
                icon={ShieldCheck}
                label="Approvals waiting — could not load"
                value="?"
                tone="approval"
              />
            ) : (
              <Total
                icon={ShieldCheck}
                label="Approvals waiting"
                value={approvals.isPending ? "…" : (approvals.data?.length ?? 0)}
                tone={(approvals.data?.length ?? 0) > 0 ? "approval" : undefined}
              />
            )}
          </Link>
          <Link href="/workflows">
            <Total icon={Activity} label="On record" value={workflows.length} />
          </Link>
        </section>

        <section>
          <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            Active executions
          </h2>
          {workflowsQuery.isLoading ? (
            <div className="grid gap-2">
              <Skeleton className="h-14 w-full" />
              <Skeleton className="h-14 w-full" />
            </div>
          ) : active.length === 0 ? (
            <EmptyState
              icon={Activity}
              title="Nothing in flight"
              description="Start an autonomous team workflow to see live execution here."
              action={
                <Link
                  href="/workflows/new"
                  className="text-xs font-medium text-primary underline-offset-4 hover:underline"
                >
                  Start a workflow →
                </Link>
              }
            />
          ) : (
            <ul className="grid gap-2">
              {active.map((workflow) => (
                <ActiveWorkflowRow
                  key={workflow.id}
                  workflow={workflow}
                  pendingApprovals={
                    approvals.data?.filter((a) => a.workflowId === workflow.id).length
                  }
                />
              ))}
            </ul>
          )}
        </section>

        {terminal.length > 0 && (
          <section>
            <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">
              Recently finished
            </h2>
            <ul className="flex flex-col divide-y rounded-lg border bg-card">
              {terminal.slice(0, 6).map((workflow) => (
                <li key={workflow.id}>
                  <Link
                    href={`/workflows/${workflow.id}`}
                    className="flex items-center gap-3 px-4 py-2.5 hover:bg-accent/50"
                  >
                    <Badge status={statusTone(workflow.phase)}>{workflow.phase}</Badge>
                    <p className="min-w-0 flex-1 truncate text-[13px]">{workflow.goal}</p>
                    <span className="shrink-0 font-mono text-[11px] text-muted-foreground">
                      {relativeTime(workflow.updatedAtMs)}
                    </span>
                  </Link>
                </li>
              ))}
            </ul>
          </section>
        )}
      </div>
    </div>
  );
}

function Total({
  icon: Icon,
  label,
  value,
  tone,
}: {
  icon: React.ComponentType<{ className?: string }>;
  label: string;
  value: string | number;
  tone?: "approval";
}) {
  return (
    <div className="flex items-center gap-3 rounded-lg border bg-card p-4">
      <Icon className={tone === "approval" ? "size-4 text-approval" : "size-4 text-muted-foreground"} />
      <div>
        <p className="text-lg font-semibold leading-5">{value}</p>
        <p className="text-[11px] text-muted-foreground">{label}</p>
      </div>
    </div>
  );
}

/** Each active workflow contributes its own event-log subscription; the
 * active set is small (bounded by server concurrency), so fan-out stays
 * bounded. Per-workflow pending counts here come from the same canonical
 * derivation the detail page uses. */

function ActiveWorkflowRow({
  workflow,
  pendingApprovals,
}: {
  workflow: WorkflowSummary;
  /** Count from the canonical pending-approvals endpoint (undefined while loading). */
  pendingApprovals?: number;
}) {
  const { data: events } = useWorkflowEvents(workflow.id);
  const derived = useMemo(() => deriveWorkflowState(events ?? []), [events]);

  const tasks = [...derived.tasks.values()];
  const blocked = tasks.filter((t) => t.state === "blocked").length;
  const failed = tasks.filter((t) => t.state === "failed").length;
  const running = tasks.filter((t) => t.state === "running" || t.state === "assigned").length;
  const approvals = pendingApprovals ?? derived.pendingApprovals.length;

  return (
    <li>
      <Link
        href={`/workflows/${workflow.id}`}
        className="flex flex-col gap-1.5 rounded-lg border bg-card px-4 py-3 transition-colors hover:bg-accent/50"
      >
        <div className="flex items-center gap-3">
          <Badge status={statusTone(workflow.phase)}>{workflow.phase}</Badge>
          <p className="min-w-0 flex-1 truncate text-[13px] font-medium">{workflow.goal}</p>
          <span className="flex shrink-0 items-center gap-1 font-mono text-[11px] text-muted-foreground">
            <Clock className="size-3" />
            {relativeTime(workflow.updatedAtMs)}
          </span>
        </div>
        <div className="flex items-center gap-3 text-[11px] text-muted-foreground">
          <span className="font-mono">{workflow.id.slice(0, 13)}</span>
          {running > 0 && <span className="text-running">{running} running</span>}
          {blocked > 0 && <span className="text-blocked">{blocked} blocked</span>}
          {failed > 0 && (
            <span className="flex items-center gap-1 text-failed">
              <CircleAlert className="size-3" />
              {failed} failed
            </span>
          )}
          {approvals > 0 && (
            <span className="flex items-center gap-1 text-approval">
              <ShieldCheck className="size-3" />
              {approvals} approval{approvals > 1 ? "s" : ""} waiting
            </span>
          )}
        </div>
      </Link>
    </li>
  );
}
