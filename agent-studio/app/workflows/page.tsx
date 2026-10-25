"use client";

import { useMemo, useState } from "react";
import { useRouter } from "next/navigation";
import Link from "next/link";
import { Plus, Search, Workflow as WorkflowIcon } from "lucide-react";import { useWorkflows } from "@/lib/api/hooks";
import { PageHeader } from "@/components/layout/page-header";
import { Badge, statusTone } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import { relativeTime } from "@/lib/utils";
import { workflowPhaseSchema } from "@/lib/api/types";

export default function WorkflowsPage() {
  const { data, isLoading } = useWorkflows();
  const router = useRouter();
  const [filter, setFilter] = useState("");
  const [phase, setPhase] = useState<string>("all");

  const filtered = useMemo(() => {
    const workflows = data ?? [];
    return workflows
      .filter((w) => (phase === "all" ? true : w.phase === phase))
      .filter((w) =>
        filter
          ? (w.name ?? "").toLowerCase().includes(filter.toLowerCase()) ||
            w.goal.toLowerCase().includes(filter.toLowerCase())
          : true,
      )
      .sort((a, b) => b.updatedAtMs - a.updatedAtMs);
  }, [data, filter, phase]);

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Workflows"
        description="Autonomous team executions — live status, phase, and last activity."
        actions={
          <Link href="/workflows/new">
            <Button size="sm">
              <Plus /> New workflow
            </Button>
          </Link>
        }
      >
        <div className="mt-3 flex items-center gap-2">
          <div className="relative w-72">
            <Search className="pointer-events-none absolute left-2 top-1/2 size-3.5 -translate-y-1/2 text-muted-foreground" />
            <Input
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
              placeholder="Filter by goal or name…"
              className="pl-7"
              aria-label="Filter workflows"
            />
          </div>
          <div className="flex gap-1" role="tablist" aria-label="Phase filter">
            {["all", ...workflowPhaseSchema.options].map((p) => (
              <button
                key={p}
                role="tab"
                aria-selected={phase === p}
                onClick={() => setPhase(p)}
                className={`rounded-md px-2 py-1 text-xs transition-colors ${
                  phase === p ? "bg-secondary font-medium text-foreground" : "text-muted-foreground hover:text-foreground"
                }`}
              >
                {p}
              </button>
            ))}
          </div>
        </div>
      </PageHeader>

      <div className="p-6">
        {isLoading ? (
          <div className="grid gap-2">
            {[0, 1, 2].map((i) => (
              <Skeleton key={i} className="h-16 w-full" />
            ))}
          </div>
        ) : filtered.length === 0 ? (
          <EmptyState
            icon={WorkflowIcon}
            title={data?.length ? "No workflows match the filter" : "No workflows yet"}
            description={
              data?.length
                ? undefined
                : "Start an autonomous team workflow: pick a team, submit a mission, and watch the plan execute."
            }
            action={
              !data?.length && (
                <Button onClick={() => router.push("/workflows/new")}>
                  <Plus /> Start your first workflow
                </Button>
              )
            }
          />
        ) : (
          <ul className="flex flex-col divide-y rounded-lg border bg-card">
            {filtered.map((w) => (
              <li key={w.id}>
                <Link
                  href={`/workflows/${w.id}`}
                  className="flex items-center gap-3 px-4 py-3 transition-colors hover:bg-accent/50"
                >
                  <Badge status={statusTone(w.phase)}>{w.phase}</Badge>
                  <div className="min-w-0 flex-1">
                    <p className="truncate text-[13px] font-medium">{w.goal}</p>
                    {w.name ? <p className="text-[11px] text-muted-foreground">{w.name}</p> : null}
                  </div>
                  <span className="shrink-0 font-mono text-[11px] text-muted-foreground">{relativeTime(w.updatedAtMs)}</span>
                </Link>
              </li>
            ))}
          </ul>
        )}
      </div>
    </div>
  );
}
