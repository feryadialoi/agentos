"use client";

import { useMemo, useState } from "react";
import Link from "next/link";
import { CircleAlert, ExternalLink, FileDiff } from "lucide-react";
import { useWorkflow, useWorkflows } from "@/lib/api/hooks";
import { PageHeader } from "@/components/layout/page-header";
import { Badge, statusTone } from "@/components/ui/badge";
import { EmptyState, Separator, Skeleton } from "@/components/ui/misc";
import { cn, formatDuration, formatTokens, relativeTime } from "@/lib/utils";

export default function ArtifactsPage() {
  const { data, isLoading } = useWorkflows();
  const [selectedId, setSelectedId] = useState<string | null>(null);

  // Delivery reports exist only for workflows that reached the completed phase.
  const finished = useMemo(
    () =>
      (data ?? [])
        .filter((w) => w.phase === "completed")
        .sort((a, b) => b.updatedAtMs - a.updatedAtMs),
    [data],
  );

  // Default to the most recent delivery so the report pane is never empty.
  const activeId =
    selectedId && finished.some((w) => w.id === selectedId)
      ? selectedId
      : (finished[0]?.id ?? null);

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Artifacts"
        description="Delivery reports from finished workflows — changed files, quality gates, and run metrics."
      />
      {isLoading ? (
        <div className="grid gap-2 p-6">
          {[0, 1, 2].map((i) => (
            <Skeleton key={i} className="h-14 w-full" />
          ))}
        </div>
      ) : finished.length === 0 ? (
        <div className="p-6">
          <EmptyState
            icon={FileDiff}
            title="No delivered workflows yet"
            description="When a team workflow completes, its delivery report (changed files, gate verdicts, metrics, integration tip) is archived here."
          />
        </div>
      ) : (
        <div className="flex min-h-0 flex-1">
          <aside className="w-96 shrink-0 overflow-y-auto border-r" aria-label="Delivered workflows">
            <ul className="flex flex-col divide-y">
              {finished.map((w) => (
                <li key={w.id}>
                  <div
                    role="button"
                    tabIndex={0}
                    onClick={() => setSelectedId(w.id)}
                    onKeyDown={(e) => {
                      if (e.key === "Enter" || e.key === " ") setSelectedId(w.id);
                    }}
                    className={cn(
                      "flex cursor-pointer items-center gap-2 px-3 py-2.5 transition-colors hover:bg-accent/50",
                      activeId === w.id && "bg-accent/60",
                    )}
                  >
                    <Badge status={statusTone(w.phase)}>{w.phase}</Badge>
                    <div className="min-w-0 flex-1">
                      <p className="truncate text-[13px] font-medium">{w.goal}</p>
                      <p className="font-mono text-[11px] text-muted-foreground">
                        {w.id.slice(0, 13)} · {relativeTime(w.updatedAtMs)}
                      </p>
                    </div>
                    <Link
                      href={`/workflows/${w.id}`}
                      onClick={(e) => e.stopPropagation()}
                      className="shrink-0 rounded-md p-1 text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
                      aria-label={`Open workflow ${w.id.slice(0, 13)}`}
                    >
                      <ExternalLink className="size-4" />
                    </Link>
                  </div>
                </li>
              ))}
            </ul>
          </aside>
          <ReportPane workflowId={activeId} />
        </div>
      )}
    </div>
  );
}

function ReportPane({ workflowId }: { workflowId: string | null }) {
  const snapshotQuery = useWorkflow(workflowId);
  const snapshot = snapshotQuery.data;

  if (snapshotQuery.isLoading || !snapshot) {
    return (
      <div className="min-w-0 flex-1 overflow-y-auto p-6">
        {snapshotQuery.error ? (
          <EmptyState
            icon={CircleAlert}
            title="Could not load workflow"
            description={
              snapshotQuery.error instanceof Error
                ? snapshotQuery.error.message
                : String(snapshotQuery.error)
            }
          />
        ) : (
          <div className="grid gap-3">
            <Skeleton className="h-8 w-1/3" />
            <div className="grid grid-cols-2 gap-3 md:grid-cols-4">
              {[0, 1, 2, 3].map((i) => (
                <Skeleton key={i} className="h-16 w-full" />
              ))}
            </div>
            <Skeleton className="h-48 w-full" />
          </div>
        )}
      </div>
    );
  }

  const report = snapshot.report;
  if (!report) {
    return (
      <div className="min-w-0 flex-1 overflow-y-auto p-6">
        <EmptyState
          title="No delivery report"
          description="This workflow finished, but the server did not attach a report snapshot to it."
        />
      </div>
    );
  }

  return (
    <div className="min-w-0 flex-1 overflow-y-auto p-6">
      <div className="flex flex-col gap-5">
        <div className="flex items-start justify-between gap-3">
          <div className="min-w-0">
            <p className="truncate text-sm font-semibold">{snapshot.goal}</p>
            <Badge status={statusTone(snapshot.phase)} className="mt-1">
              {snapshot.phase}
            </Badge>
          </div>
          <Link
            href={`/workflows/${snapshot.id}`}
            className="inline-flex shrink-0 items-center gap-1.5 text-xs text-muted-foreground transition-colors hover:text-foreground"
          >
            <ExternalLink className="size-4" /> Open workflow
          </Link>
        </div>

        <section className="grid grid-cols-2 gap-3 md:grid-cols-4">
          <Metric label="Turns" value={report.metrics.turns} />
          <Metric label="Tool calls" value={report.metrics.tool_calls} />
          <Metric
            label="Tokens in / out"
            value={`${formatTokens(report.metrics.input_tokens)} / ${formatTokens(report.metrics.output_tokens)}`}
          />
          <Metric label="Duration" value={formatDuration(report.metrics.duration_ms)} />
          <Metric label="Task executions" value={report.metrics.task_executions} />
          <Metric label="Rework rounds" value={report.metrics.rework_rounds} />
          <Metric label="Conflicts" value={report.metrics.conflicts} />
          <Metric
            label="Integration tip"
            value={report.integration_tip ? `${report.integration_tip.slice(0, 12)}…` : "—"}
            mono
          />
        </section>

        <section>
          <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            Quality gates
          </h2>
          <ul className="flex flex-col gap-1.5">
            {report.gates.map((gate, index) => (
              <li key={index} className="flex items-center gap-2 rounded-md border bg-card p-2.5 text-xs">
                <Badge status={statusTone(gate.verdict)}>{gate.verdict}</Badge>
                <span className="font-medium">{gate.gate}</span>
                <span className="text-muted-foreground">round {gate.round}</span>
              </li>
            ))}
            {report.gates.length === 0 && (
              <p className="text-xs text-muted-foreground">No gate results recorded.</p>
            )}
          </ul>
        </section>

        <section>
          <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            Changed files
          </h2>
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
              <pre className="overflow-x-auto whitespace-pre-wrap font-mono text-[11px] text-muted-foreground">
                {report.diff_stat}
              </pre>
            </>
          )}
        </section>

        {report.unresolved.length > 0 && (
          <section>
            <h2 className="mb-2 flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wider text-failed">
              <CircleAlert className="size-4" /> Unresolved
            </h2>
            <ul className="flex list-disc flex-col gap-1 pl-5 text-xs text-failed">
              {report.unresolved.map((issue, index) => (
                <li key={index}>{issue}</li>
              ))}
            </ul>
          </section>
        )}
      </div>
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
