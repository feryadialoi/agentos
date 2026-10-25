"use client";

import { Plug } from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { EmptyState } from "@/components/ui/misc";

export default function McpPage() {
  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="MCP connections"
        description="External tool servers available to agents through Code Mode."
      />
      <div className="flex min-h-0 flex-1 flex-col gap-6 overflow-y-auto p-6">
        <EmptyState
          icon={Plug}
          title="MCP connections are not exposed by this server build"
          description="MCP servers are configured in agentos.jsonc and consumed by agents through Code Mode (ADR 0027/0028), with per-role grants (mcpServers in team configs). A connection health / configuration surface is deferred, so this build has no HTTP surface to list or manage connections."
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
              CLI: <code className="rounded bg-secondary/60 px-1 py-0.5 font-mono text-[11px] text-foreground">agentos mcp</code> — inspect configured servers from the terminal.
            </li>
            <li>
              Config: MCP servers are declared in <code className="rounded bg-secondary/60 px-1 py-0.5 font-mono text-[11px] text-foreground">agentos.jsonc</code>.
            </li>
            <li>
              Consumption: agents call MCP tools via Code Mode (ADR 0027/0028), scoped by per-role <code className="rounded bg-secondary/60 px-1 py-0.5 font-mono text-[11px] text-foreground">mcpServers</code> grants.
            </li>
          </ul>
        </section>
      </div>
    </div>
  );
}
