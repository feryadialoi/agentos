"use client";

/**
 * Approval Inbox: every active workflow's pending approvals, aggregated.
 * Each workflow contributes its own event-log subscription (the active
 * set is small, bounded by server concurrency, so the fan-out stays
 * bounded). Decisions are enforced by the AgentOS server; this page only
 * records operator intent.
 */

import { useCallback, useEffect, useMemo, useState } from "react";
import Link from "next/link";
import { useQueryClient } from "@tanstack/react-query";
import { Check, ShieldCheck, X } from "lucide-react";
import { useDecideApproval, useWorkflows, useWorkflowEvents, queryKeys } from "@/lib/api/hooks";
import { deriveWorkflowState } from "@/lib/events/derive";
import { PageHeader } from "@/components/layout/page-header";
import { Badge, statusTone } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import { toast } from "@/components/layout/toast";
import type { WorkflowPhase } from "@/lib/api/types";

const TERMINAL_PHASES = ["completed", "failed", "cancelled"];

export default function ApprovalInboxPage() {
  const workflowsQuery = useWorkflows();
  const workflows = useMemo(() => workflowsQuery.data ?? [], [workflowsQuery.data]);
  const active = useMemo(
    () => workflows.filter((w) => !TERMINAL_PHASES.includes(w.phase)),
    [workflows],
  );

  // Each section reports its derived pending count up; the header badge
  // sums the active set (stale entries for finished workflows are ignored).
  const [counts, setCounts] = useState<Record<string, number>>({});
  const reportCount = useCallback((workflowId: string, count: number) => {
    setCounts((prev) => (prev[workflowId] === count ? prev : { ...prev, [workflowId]: count }));
  }, []);

  const countsKnown = active.length > 0 && active.every((w) => counts[w.id] !== undefined);
  const total = active.reduce((sum, w) => sum + (counts[w.id] ?? 0), 0);
  const empty = active.length === 0 || (countsKnown && total === 0);

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Approval Inbox"
        description="High-impact actions requested by every running workflow on this server."
        actions={
          workflowsQuery.data === undefined ? (
            <Skeleton className="h-[18px] w-16" />
          ) : (
            <Badge status="approval">{total} pending</Badge>
          )
        }
      >
        <p className="mt-1 text-xs text-muted-foreground">
          Approvals are enforced by the AgentOS server; the UI only records operator decisions.
        </p>
      </PageHeader>

      <div className="flex flex-col gap-6 overflow-y-auto p-6">
        {workflowsQuery.isLoading ? (
          <div className="grid gap-3">
            <Skeleton className="h-24 w-full" />
            <Skeleton className="h-24 w-full" />
          </div>
        ) : empty ? (
          <EmptyState
            icon={ShieldCheck}
            title="Nothing awaiting approval"
            description="High-impact actions (delivery merges, external effects) requested by running workflows appear here."
          />
        ) : (
          active.map((workflow) => (
            <ApprovalSection
              key={workflow.id}
              workflowId={workflow.id}
              goal={workflow.goal}
              phase={workflow.phase}
              onPendingCount={reportCount}
            />
          ))
        )}
      </div>
    </div>
  );
}

function ApprovalSection({
  workflowId,
  goal,
  phase,
  onPendingCount,
}: {
  workflowId: string;
  goal: string;
  phase: WorkflowPhase;
  onPendingCount: (workflowId: string, count: number) => void;
}) {
  const { data: events } = useWorkflowEvents(workflowId);
  const derived = useMemo(() => deriveWorkflowState(events ?? []), [events]);

  useEffect(() => {
    onPendingCount(workflowId, derived.pendingApprovals.length);
  }, [workflowId, derived.pendingApprovals.length, onPendingCount]);

  return (
    <section className="flex flex-col gap-2" aria-label={`Approvals for ${workflowId.slice(0, 13)}`}>
      <div className="flex flex-wrap items-center gap-2">
        <Link
          href={`/workflows/${workflowId}`}
          className="min-w-0 truncate text-[13px] font-medium underline-offset-4 hover:underline"
        >
          {goal}
        </Link>
        <span className="font-mono text-[11px] text-muted-foreground">{workflowId.slice(0, 13)}</span>
        <Badge status={statusTone(phase)}>{phase}</Badge>
      </div>

      {events === undefined ? (
        <Skeleton className="h-16 w-full" />
      ) : derived.pendingApprovals.length === 0 ? (
        <p className="text-xs text-muted-foreground">Nothing pending from this workflow.</p>
      ) : (
        <ul className="flex flex-col gap-2">
          {derived.pendingApprovals.map((a) => (
            <ApprovalRow key={a.fingerprint} workflowId={workflowId} action={a.action} fingerprint={a.fingerprint} requestedSeq={a.requestedSeq} />
          ))}
        </ul>
      )}

      {derived.approvalHistory.length > 0 && (
        <div>
          <h3 className="mb-1 text-[11px] uppercase tracking-wider text-muted-foreground">History</h3>
          <ul className="flex flex-col gap-1 text-xs">
            {derived.approvalHistory.map((h) => (
              <li key={`${h.fingerprint}-${h.seq}`} className="flex items-center gap-2">
                <Badge status={h.approved ? "completed" : "failed"}>{h.approved ? "approved" : "rejected"}</Badge>
                <span className="font-mono text-[10px] text-muted-foreground">{h.fingerprint.slice(0, 24)}…</span>
                <span className="text-muted-foreground">by {h.authority}</span>
              </li>
            ))}
          </ul>
        </div>
      )}
    </section>
  );
}

function ApprovalRow({
  workflowId,
  action,
  fingerprint,
  requestedSeq,
}: {
  workflowId: string;
  action: string;
  fingerprint: string;
  requestedSeq: number;
}) {
  const [confirming, setConfirming] = useState<{ fingerprint: string; action: string; approved: boolean } | null>(null);
  const [reason, setReason] = useState("");
  const decide = useDecideApproval(workflowId);
  const client = useQueryClient();

  const act = (approved: boolean) => {
    if (!confirming) return;
    decide.mutate(
      { fingerprint: confirming.fingerprint, approved },
      {
        onSuccess: (result) => {
          toast("success", result.approved ? "Delivery approved" : "Delivery rejected", `${workflowId.slice(0, 13)} continues`);
          setConfirming(null);
          setReason("");
          void client.invalidateQueries({ queryKey: queryKeys.workflow(workflowId) });
          void client.invalidateQueries({ queryKey: queryKeys.workflows });
        },
        onError: (error) => toast("error", "Decision failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  return (
    <li className="flex flex-col gap-2 rounded-lg border border-approval/40 bg-approval/5 p-3">
      <div className="flex items-center justify-between gap-3">
        <p className="text-[13px] font-medium">{action}</p>
        <div className="flex shrink-0 gap-2">
          <Button size="sm" variant="success" onClick={() => setConfirming({ fingerprint, action, approved: true })}>
            <Check /> Approve
          </Button>
          <Button size="sm" variant="destructive" onClick={() => setConfirming({ fingerprint, action, approved: false })}>
            <X /> Reject
          </Button>
        </div>
      </div>
      <p className="font-mono text-[10px] text-muted-foreground">
        {fingerprint.slice(0, 24)}… · requested #{requestedSeq}
      </p>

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
            Reason (advisory — the current server decision API does not persist it)
            <input
              value={reason}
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
    </li>
  );
}
