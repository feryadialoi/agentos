"use client";

import { FlaskConical } from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { EmptyState } from "@/components/ui/misc";

export default function EvaluationsPage() {
  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Evaluations"
        description="Quality runs over scenario manifests, checked against regression gates."
      />
      <div className="flex min-h-0 flex-1 flex-col gap-6 overflow-y-auto p-6">
        <EmptyState
          icon={FlaskConical}
          title="Evaluation runs are not exposed by this server build"
          description="agentos-eval runs through the CLI and CI: scenario manifests produce quality vectors checked against regression gates (ADR 0018–0025), and run records live in the eval store. A dashboard over real run records requires the deferred HTTP surface, so no run data or metrics are shown here."
        />
        <section
          aria-label="What exists today"
          className="rounded-lg border bg-card p-4"
        >
          <h2 className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            What exists today
          </h2>
          <ul className="mt-2 flex list-disc flex-col gap-1.5 pl-5 text-xs text-muted-foreground">
            <li>
              CLI: <code className="rounded bg-secondary/60 px-1 py-0.5 font-mono text-[11px] text-foreground">agentos eval</code> — run scenarios and inspect results from the terminal or CI.
            </li>
            <li>
              Scenario manifests define cases; each run records quality vectors and gate verdicts (ADR 0018–0025).
            </li>
            <li>
              Run records persist in the eval store; regressions are caught by comparing vectors against gates.
            </li>
          </ul>
        </section>
      </div>
    </div>
  );
}
