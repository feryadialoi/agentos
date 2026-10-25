"use client";

import { useMemo, useState } from "react";
import {
  ChevronDown,
  ChevronRight,
  CircleAlert,
  Puzzle,
  Search,
  TriangleAlert,
} from "lucide-react";
import { useSkill, useSkills } from "@/lib/api/hooks";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import { cn } from "@/lib/utils";

export default function SkillsPage() {
  const { data, isLoading } = useSkills();
  const [selectedName, setSelectedName] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const [showInvalid, setShowInvalid] = useState(false);

  const skills = useMemo(() => data?.skills ?? [], [data]);
  const invalid = useMemo(() => data?.invalid ?? [], [data]);

  const filtered = useMemo(() => {
    const query = filter.trim().toLowerCase();
    const list = [...skills].sort((a, b) => a.name.localeCompare(b.name));
    if (!query) return list;
    return list.filter(
      (s) =>
        s.name.toLowerCase().includes(query) || s.description.toLowerCase().includes(query),
    );
  }, [skills, filter]);

  // Default to the first visible skill so the detail pane is never empty.
  const activeName = filtered.some((s) => s.name === selectedName)
    ? selectedName
    : (filtered[0]?.name ?? null);

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Skills"
        description="SKILL.md packages discovered by this server — read-only reference, agent-authored content rendered as plain text."
      />
      <div className="flex min-h-0 flex-1">
        <aside className="flex w-96 shrink-0 flex-col overflow-y-auto border-r" aria-label="Discovered skills">
          <div className="border-b p-2.5">
            <div className="relative">
              <Search className="pointer-events-none absolute left-2 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" />
              <Input
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
                placeholder="Filter by name or description…"
                className="pl-8"
                aria-label="Filter skills"
              />
            </div>
          </div>

          {isLoading ? (
            <div className="grid gap-2 p-2.5">
              {[0, 1, 2, 3].map((i) => (
                <Skeleton key={i} className="h-14 w-full" />
              ))}
            </div>
          ) : filtered.length === 0 ? (
            <div className="p-4">
              <EmptyState
                icon={Puzzle}
                title={skills.length ? "No skills match the filter" : "No skills discovered"}
                description={
                  skills.length
                    ? undefined
                    : "The server discovers SKILL.md packages under the workspace .agents/skills directory and configured skill directories."
                }
              />
            </div>
          ) : (
            <ul className="flex flex-col divide-y">
              {filtered.map((s) => (
                <li key={s.name}>
                  <button
                    onClick={() => setSelectedName(s.name)}
                    className={cn(
                      "flex w-full flex-col items-start gap-1 px-3 py-2.5 text-left transition-colors hover:bg-accent/50",
                      activeName === s.name && "bg-accent/60",
                    )}
                  >
                    <span className="flex w-full items-center gap-2">
                      <span className="truncate text-[13px] font-medium">{s.name}</span>
                      <Badge status="outline" className="ml-auto shrink-0">
                        {s.source}
                      </Badge>
                    </span>
                    <span className="w-full truncate text-xs text-muted-foreground">{s.description}</span>
                    {s.shadowedBy ? (
                      <Badge status="blocked">shadowed by {s.shadowedBy}</Badge>
                    ) : null}
                  </button>
                </li>
              ))}
            </ul>
          )}

          {invalid.length > 0 && (
            <div className="mt-auto border-t bg-secondary/30">
              <button
                onClick={() => setShowInvalid((v) => !v)}
                aria-expanded={showInvalid}
                className="flex w-full items-center gap-2 px-3 py-2 text-left text-xs text-muted-foreground transition-colors hover:text-foreground"
              >
                {showInvalid ? (
                  <ChevronDown className="size-4 shrink-0" />
                ) : (
                  <ChevronRight className="size-4 shrink-0" />
                )}
                <span className="font-medium">Unavailable (invalid)</span>
                <Badge status="failed">{invalid.length}</Badge>
              </button>
              {showInvalid && (
                <ul className="flex flex-col gap-2 px-3 pb-3">
                  {invalid.map((c) => (
                    <li key={c.path} className="rounded-md border bg-card p-2 text-xs">
                      <span className="flex items-center gap-2">
                        <span className="truncate font-mono text-[11px]">{c.identity}</span>
                        <Badge status="outline" className="ml-auto shrink-0">
                          {c.source}
                        </Badge>
                      </span>
                      <p className="mt-0.5 break-all text-[11px] text-muted-foreground">{c.path}</p>
                      <p className="mt-1 text-[11px] text-failed">{c.error}</p>
                    </li>
                  ))}
                </ul>
              )}
            </div>
          )}
        </aside>

        <SkillPane name={activeName} />
      </div>
    </div>
  );
}

function SkillPane({ name }: { name: string | null }) {
  const detailQuery = useSkill(name);
  const detail = detailQuery.data;

  if (detailQuery.isLoading || !detail) {
    return (
      <div className="min-w-0 flex-1 overflow-y-auto p-6">
        {detailQuery.error ? (
          <EmptyState
            icon={CircleAlert}
            title="Could not load skill"
            description={
              detailQuery.error instanceof Error
                ? detailQuery.error.message
                : String(detailQuery.error)
            }
          />
        ) : (
          <div className="grid gap-3">
            <Skeleton className="h-8 w-1/4" />
            <Skeleton className="h-24 w-full" />
            <Skeleton className="h-64 w-full" />
          </div>
        )}
      </div>
    );
  }

  return (
    <div className="min-w-0 flex-1 overflow-y-auto p-6">
      <div className="flex flex-col gap-5">
        <div className="flex flex-wrap items-center gap-2">
          <h2 className="text-sm font-semibold">{detail.name}</h2>
          <Badge status="outline">{detail.source}</Badge>
          {detail.shadowedBy ? <Badge status="blocked">shadowed by {detail.shadowedBy}</Badge> : null}
        </div>

        <p className="max-w-3xl text-[13px] leading-relaxed">{detail.description}</p>

        <dl className="grid grid-cols-2 gap-2 text-xs">
          <div>
            <dt className="text-muted-foreground">License</dt>
            <dd className="font-mono">{detail.license ?? "—"}</dd>
          </div>
          <div>
            <dt className="text-muted-foreground">Shadows</dt>
            <dd className="font-mono">{detail.shadows.length > 0 ? detail.shadows.join(", ") : "—"}</dd>
          </div>
        </dl>

        <div className="text-xs">
          <p className="text-muted-foreground">SKILL.md</p>
          <p className="mt-0.5 break-all font-mono text-[11px]">{detail.skillMdPath}</p>
        </div>

        <div className="text-xs">
          <p className="text-muted-foreground">Root</p>
          <p className="mt-0.5 break-all font-mono text-[11px]">{detail.root}</p>
        </div>

        <div className="text-xs">
          <p className="text-muted-foreground">Allowed tools</p>
          {detail.allowedTools.length > 0 ? (
            <ul className="mt-1 flex flex-wrap gap-1">
              {detail.allowedTools.map((tool) => (
                <li key={tool}>
                  <Badge status="neutral" className="font-mono">
                    {tool}
                  </Badge>
                </li>
              ))}
            </ul>
          ) : (
            <p className="mt-0.5 font-mono">—</p>
          )}
        </div>

        {detail.warnings.length > 0 && (
          <section>
            <h2 className="mb-1 flex items-center gap-1.5 text-xs font-semibold uppercase tracking-wider text-blocked">
              <TriangleAlert className="size-4" /> Warnings
            </h2>
            <ul className="flex list-disc flex-col gap-1 pl-5 text-xs text-blocked">
              {detail.warnings.map((warning, index) => (
                <li key={index}>{warning}</li>
              ))}
            </ul>
          </section>
        )}

        <section>
          <h2 className="mb-2 text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            Body (plain text)
          </h2>
          {/* Agent-authored content: rendered as preformatted text, never as HTML. */}
          <pre className="overflow-x-auto whitespace-pre-wrap rounded-md border bg-secondary/40 p-3 font-mono text-[11px] leading-relaxed">
            {detail.body}
          </pre>
        </section>
      </div>
    </div>
  );
}
