"use client";

import { Library } from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { EmptyState } from "@/components/ui/misc";

export default function KnowledgePage() {
  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Knowledge Explorer"
        description="What agents know and where it comes from."
      />
      <div className="flex min-h-0 flex-1 flex-col gap-6 overflow-y-auto p-6">
        <EmptyState
          icon={Library}
          title="Knowledge Base is not exposed by this server build"
          description="AgentOS ships a hierarchical knowledge base (global / workspace / project / repo scopes, ADR 0029/0030) that agents read through role grants (knowledgeScopes in team configs) and that you manage with the CLI agentos knowledge. This v0.11 build does not expose an HTTP surface for it yet, so there is nothing to browse here."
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
              CLI: <code className="rounded bg-secondary/60 px-1 py-0.5 font-mono text-[11px] text-foreground">agentos knowledge</code> — inspect and manage KB entries across scopes.
            </li>
            <li>
              Role grants: agents receive knowledge through <code className="rounded bg-secondary/60 px-1 py-0.5 font-mono text-[11px] text-foreground">knowledgeScopes</code> in team configs.
            </li>
            <li>
              Scopes: global → workspace → project → repo resolution (ADR 0029/0030), consumed by agents at run time.
            </li>
          </ul>
        </section>
      </div>
    </div>
  );
}
