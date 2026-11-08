"use client";

/**
 * Approval Inbox (v0.12): one canonical source — the server's
 * cross-workflow pending-approval aggregation. What it lists is, by
 * construction, exactly what Mission Control counts and what workflow
 * detail derives. An endpoint error renders an error state with retry,
 * never an empty inbox; loading renders skeletons, never an empty list.
 */

import { useMemo, useState } from "react";
import Link from "next/link";
import { useQueryClient } from "@tanstack/react-query";
import { Check, RefreshCw, ShieldCheck, X } from "lucide-react";
import {
  useDecideApproval,
  usePendingApprovals,
  useWorkflowEvents,
  queryKeys,
} from "@/lib/api/hooks";
import { approvalOutcome, deriveWorkflowState } from "@/lib/events/derive";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import { toast } from "@/components/layout/toast";
import type { PendingApproval } from "@/lib/api/types";

export default function ApprovalInboxPage() {
  const approvals = usePendingApprovals();

  const grouped = useMemo(() => {
    const map = new Map<string, PendingApproval[]>();
    for (const approval of approvals.data ?? []) {
      const list = map.get(approval.workflowId) ?? [];
      list.push(approval);
      map.set(approval.workflowId, list);
    }
    // Oldest request first within a workflow, oldest workflow first.
    for (const list of map.values()) {
      list.sort((a, b) => a.requestedAtMs - b.requestedAtMs);
    }
    return [...map.entries()];
  }, [approvals.data]);

  const total = approvals.data?.length ?? 0;

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Approval Inbox"
        description="High-impact actions requested by every workflow on this server."
        actions={
          approvals.isPending ? (
            <Skeleton className="h-[18px] w-16" />
          ) : approvals.isError ? (
            <Badge status="failed">could not load</Badge>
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
        {approvals.isPending ? (
          <div className="grid gap-3">
            <Skeleton className="h-24 w-full" />
            <Skeleton className="h-24 w-full" />
          </div>
        ) : approvals.isError ? (
          <div className="flex flex-col items-start gap-3 rounded-lg border border-failed/40 bg-failed/5 p-4">
            <div className="grid gap-1">
              <p className="text-sm font-medium">The approval inbox could not be loaded</p>
              <p className="text-xs text-muted-foreground">
                {approvals.error instanceof Error
                  ? approvals.error.message
                  : "The server request failed."}{" "}
                Pending approvals are NOT empty — this is a loading failure, and counts elsewhere
                may be ahead of this page.
              </p>
            </div>
            <Button size="sm" variant="outline" onClick={() => void approvals.refetch()}>
              <RefreshCw /> Retry
            </Button>
          </div>
        ) : grouped.length === 0 ? (
          <EmptyState
            icon={ShieldCheck}
            title="Nothing awaiting approval"
            description="High-impact actions (delivery merges, external effects) requested by running workflows appear here."
          />
        ) : (
          grouped.map(([workflowId, items]) => (
            <ApprovalSection key={workflowId} workflowId={workflowId} items={items} />
          ))
        )}
      </div>
    </div>
  );
}

function ApprovalSection({
  workflowId,
  items,
}: {
  workflowId: string;
  items: PendingApproval[];
}) {
  // History (decided approvals) comes from the durable event log; the
  // pending set above stays the server's canonical answer.
  const { data: events } = useWorkflowEvents(workflowId);
  const derived = deriveWorkflowState(events ?? []);
  const meta = items[0];

  return (
    <section className="flex flex-col gap-2" aria-label={`Approvals for ${meta.workflowGoal ?? workflowId.slice(0, 13)}`}>
      <div className="flex flex-wrap items-center gap-2">
        <Link
          href={`/workflows/${workflowId}`}
          className="min-w-0 truncate text-[13px] font-medium underline-offset-4 hover:underline"
        >
          {meta.workflowGoal ?? workflowId}
        </Link>
        <span className="font-mono text-[11px] text-muted-foreground">{workflowId.slice(0, 13)}</span>
        {meta.workflowPhase && (
          <Badge status={meta.workflowPhase === "delivery" ? "approval" : "running"}>
            {meta.workflowPhase}
          </Badge>
        )}
      </div>

      <ul className="flex flex-col gap-2">
        {items.map((a) => (
          <ApprovalRow
            key={a.fingerprint}
            workflowId={workflowId}
            action={typeof a.action === "string" ? a.action : JSON.stringify(a.action)}
            actionKind={a.actionKind}
            fingerprint={a.fingerprint}
            requestedAtMs={a.requestedAtMs}
          />
        ))}
      </ul>

      {derived.approvalHistory.length > 0 && (
        <div>
          <h3 className="mb-1 text-[11px] uppercase tracking-wider text-muted-foreground">History</h3>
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
        </div>
      )}
    </section>
  );
}

function ApprovalRow({
  workflowId,
  action,
  actionKind,
  fingerprint,
  requestedAtMs,
}: {
  workflowId: string;
  action: string;
  actionKind: string;
  fingerprint: string;
  requestedAtMs: number;
}) {
  const [confirming, setConfirming] = useState<{ fingerprint: string; action: string; approved: boolean } | null>(null);
  const [reason, setReason] = useState("");
  const decide = useDecideApproval(workflowId);
  const client = useQueryClient();

  const act = (approved: boolean) => {
    if (!confirming) return;
    decide.mutate(
      { fingerprint: confirming.fingerprint, approved, reason: reason.trim() || undefined },
      {
        onSuccess: (result) => {
          toast("success", result.approved ? "Action approved" : "Action rejected", `${workflowId.slice(0, 13)} continues`);
          setConfirming(null);
          setReason("");
          void client.invalidateQueries({ queryKey: queryKeys.workflow(workflowId) });
          void client.invalidateQueries({ queryKey: queryKeys.workflows });
          void client.invalidateQueries({ queryKey: ["approvals", "pending"] });
        },
        onError: (error) => toast("error", "Decision failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  return (
    <li className="flex flex-col gap-2 rounded-lg border border-approval/40 bg-approval/5 p-3">
      <div className="flex items-center justify-between gap-3">
        <p className="text-[13px] font-medium">
          <span className="mr-2 rounded bg-secondary px-1.5 py-0.5 font-mono text-[10px] uppercase tracking-wide text-muted-foreground">
            {actionKind}
          </span>
          {action}
        </p>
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
        {fingerprint.slice(0, 24)}… · requested {new Date(requestedAtMs).toLocaleTimeString()}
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
    </li>
  );
}
