"use client";

/**
 * Start a workflow: pick a team from the local library (or paste JSONC),
 * describe the mission (goal + tasks), target a git workspace, review,
 * submit. The server re-validates the team and plan authoritatively —
 * client validation is a UX gate, not the boundary.
 */
"use client";

import { useMemo, useState } from "react";
import { useRouter } from "next/navigation";
import { Plus, Rocket, Upload } from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { Input, Textarea } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import { useStartWorkflow } from "@/lib/api/hooks";
import { useTeamLibrary, SOLO_TEAM_TEMPLATE } from "@/lib/store/teams";
import { toast } from "@/components/layout/toast";
import { teamConfigSchema, taskDefSchema, type TeamConfig, type WorkflowPlan } from "@/lib/api/types";
import { cn } from "@/lib/utils";

type Step = "team" | "mission" | "review";

const QUICK_MISSION_TEMPLATE = JSON.stringify(
  {
    goal: "",
    tasks: [
      {
        id: "t1",
        title: "Implement",
        description: "",
        acceptanceCriteria: [""],
        deps: [],
        role: "developer",
      },
    ],
  },
  null,
  2,
);

export default function NewWorkflowPage() {
  const router = useRouter();
  const library = useTeamLibrary();
  const start = useStartWorkflow();

  const [step, setStep] = useState<Step>("team");
  const [teamId, setTeamId] = useState<string | null>(null);
  const [teamSource, setTeamSource] = useState("");
  const [team, setTeam] = useState<TeamConfig | null>(null);

  const [workspace, setWorkspace] = useState("");
  const [planSource, setPlanSource] = useState(QUICK_MISSION_TEMPLATE);

  const teamValid = useMemo(() => {
    try {
      // JSONC: strip line comments before parse (server uses json5).
      const json = JSON.parse(stripJsonc(teamSource));
      const parsed = teamConfigSchema.parse(json);
      return { ok: true as const, team: parsed };
    } catch (error) {
      return { ok: false as const, error: error instanceof Error ? error.message : String(error) };
    }
  }, [teamSource]);

  const planValid = useMemo(() => {
    try {
      const json = JSON.parse(stripJsonc(planSource));
      if (typeof json.goal !== "string" || !json.goal.trim()) {
        return { ok: false as const, error: "goal must be a non-empty string" };
      }
      const tasks = (json.tasks as unknown[]).map((t) => taskDefSchema.parse(t));
      return { ok: true as const, plan: { goal: json.goal, tasks } satisfies WorkflowPlan };
    } catch (error) {
      return { ok: false as const, error: error instanceof Error ? error.message : String(error) };
    }
  }, [planSource]);

  const pickTeam = (id: string) => {
    const record = library.teams.find((t) => t.id === id);
    if (!record) return;
    setTeamId(id);
    setTeamSource(JSON.stringify(record.config, null, 2));
    setTeam(record.config);
    setStep("mission");
  };

  const importTeam = () => {
    if (!teamValid.ok) return;
    setTeam(teamValid.team);
    setStep("mission");
  };

  const submit = () => {
    if (!team || !planValid.ok) return;
    start.mutate(
      { team: team as unknown, plan: planValid.plan as unknown, workspace: workspace || undefined },
      {
        onSuccess: ({ id }) => {
          toast("success", "Workflow started", id.slice(0, 13));
          router.push(`/workflows/${id}`);
        },
        onError: (error) => toast("error", "Start failed", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Start a workflow"
        description="Select a team → describe the mission → choose the workspace. Execution runs on the AgentOS server."
      />
      <div className="mx-auto w-full max-w-3xl p-6">
        <ol className="mb-5 flex items-center gap-2 text-xs" aria-label="Progress">
          {(["team", "mission", "review"] as Step[]).map((s, i) => (
            <li key={s} className="flex items-center gap-2">
              <span
                className={cn(
                  "flex size-5 items-center justify-center rounded-full border font-mono text-[10px]",
                  step === s
                    ? "border-primary bg-primary text-primary-foreground"
                    : stepIndex(step) > i
                      ? "border-completed bg-completed/10 text-completed"
                      : "border-border text-muted-foreground",
                )}
              >
                {i + 1}
              </span>
              <span className={cn(step === s ? "font-medium text-foreground" : "text-muted-foreground")}>
                {s === "team" ? "Team" : s === "mission" ? "Mission" : "Review & start"}
              </span>
              {i < 2 && <span className="mx-1 h-px w-8 bg-border" aria-hidden />}
            </li>
          ))}
        </ol>

        {step === "team" && (
          <section className="flex flex-col gap-4">
            <div>
              <h2 className="mb-2 text-sm font-medium">Team library</h2>
              {library.teams.length === 0 ? (
                <p className="rounded-lg border border-dashed p-4 text-xs text-muted-foreground">
                  No saved teams yet. Paste a TeamConfig JSONC below, or create one under Teams.
                </p>
              ) : (
                <ul className="flex flex-col gap-1.5">
                  {library.teams.map((record) => (
                    <li key={record.id}>
                      <button
                        onClick={() => pickTeam(record.id)}
                        className={cn(
                          "flex w-full items-center justify-between rounded-lg border px-3 py-2.5 text-left text-[13px] transition-colors hover:bg-accent",
                          teamId === record.id && "border-primary",
                        )}
                      >
                        <span>
                          <span className="font-medium">{record.name}</span>
                          <span className="ml-2 text-xs text-muted-foreground">
                            {record.config.agents.length} agents
                          </span>
                        </span>
                        <Badge status="outline">{record.config.agents.map((a) => a.role).join(", ")}</Badge>
                      </button>
                    </li>
                  ))}
                </ul>
              )}
            </div>

            <div>
              <h2 className="mb-2 text-sm font-medium">Or paste a TeamConfig JSONC</h2>
              <Textarea
                value={teamSource}
                onChange={(e) => {
                  setTeamSource(e.target.value);
                  setTeamId(null);
                }}
                rows={12}
                spellCheck={false}
                className="font-mono text-xs"
                placeholder={SOLO_TEAM_TEMPLATE}
                aria-label="Team config JSONC"
              />
              {!teamSource ? null : teamValid.ok ? (
                <p className="mt-1 text-xs text-completed">Valid team config.</p>
              ) : (
                <p className="mt-1 text-xs text-failed">{teamValid.error}</p>
              )}
              <div className="mt-2 flex gap-2">
                <Button size="sm" onClick={importTeam} disabled={!teamValid.ok}>
                  <Upload /> Use this team
                </Button>
                <Button size="sm" variant="ghost" onClick={() => setTeamSource(SOLO_TEAM_TEMPLATE)}>
                  <Plus /> Load template
                </Button>
              </div>
            </div>
          </section>
        )}

        {step === "mission" && team && (
          <section className="flex flex-col gap-4">
            <div>
              <h2 className="mb-1 text-sm font-medium">Mission plan</h2>
              <p className="mb-2 text-xs text-muted-foreground">
                Goal + task DAG. Roles must exist in team “{team.name}” (
                {team.agents.map((a) => a.role).join(", ")}). Every task needs at least one acceptance criterion.
              </p>
              <Textarea
                value={planSource}
                onChange={(e) => setPlanSource(e.target.value)}
                rows={16}
                spellCheck={false}
                className="font-mono text-xs"
                aria-label="Workflow plan JSON"
              />
              {planValid.ok ? (
                <p className="mt-1 text-xs text-completed">Plan structure is valid.</p>
              ) : (
                <p className="mt-1 text-xs text-failed">{planValid.error}</p>
              )}
            </div>
            <div>
              <h2 className="mb-1 text-sm font-medium">Workspace (git repository)</h2>
              <Input
                value={workspace}
                onChange={(e) => setWorkspace(e.target.value)}
                placeholder="/absolute/path/to/repo — must be a git repository inside the server workspace"
                className="font-mono text-xs"
                aria-label="Workspace path"
              />
            </div>
            <div className="flex justify-between">
              <Button variant="ghost" onClick={() => setStep("team")}>Back</Button>
              <Button onClick={() => setStep("review")} disabled={!planValid.ok}>Review</Button>
            </div>
          </section>
        )}

        {step === "review" && team && planValid.ok && (
          <section className="flex flex-col gap-4">
            <div className="rounded-lg border bg-card p-4 text-[13px]">
              <p className="text-xs uppercase tracking-wider text-muted-foreground">Team</p>
              <p className="mt-0.5 font-medium">{team.name}</p>
              <ul className="mt-2 flex flex-col gap-1 text-xs">
                {team.agents.map((a) => (
                  <li key={a.name} className="flex items-center gap-2">
                    <Badge status="outline">{a.role}</Badge>
                    <span className="font-mono">{a.name}</span>
                    <span className="text-muted-foreground">
                      {a.model ?? team.defaultModel ? (a.model ?? team.defaultModel) : "SDK default (set defaultModel!)"}
                    </span>
                    {a.isolation === "git_worktree" && <Badge status="running">worktree</Badge>}
                  </li>
                ))}
              </ul>
              {team.workflow?.approvals?.length ? (
                <p className="mt-2 flex items-center gap-1.5 text-xs text-approval">
                  <Badge status="approval">{team.workflow.approvals.join(", ")}</Badge>
                  requires human approval during execution
                </p>
              ) : null}
            </div>
            <div className="rounded-lg border bg-card p-4 text-[13px]">
              <p className="text-xs uppercase tracking-wider text-muted-foreground">Mission</p>
              <p className="mt-0.5 font-medium">{planValid.plan.goal}</p>
              <ol className="mt-2 flex flex-col gap-1 text-xs">
                {planValid.plan.tasks.map((t) => (
                  <li key={t.id} className="flex items-center gap-2">
                    <span className="font-mono text-muted-foreground">{t.id}</span>
                    <Badge status="outline">{t.role}</Badge>
                    <span>{t.title}</span>
                    {t.deps.length > 0 && (
                      <span className="font-mono text-[10px] text-muted-foreground">after {t.deps.join(",")}</span>
                    )}
                  </li>
                ))}
              </ol>
              {workspace && (
                <>
                  <p className="mt-3 text-xs uppercase tracking-wider text-muted-foreground">Workspace</p>
                  <p className="font-mono text-xs">{workspace}</p>
                </>
              )}
            </div>
            <div className="flex justify-between">
              <Button variant="ghost" onClick={() => setStep("mission")}>Back</Button>
              <Button onClick={submit} disabled={start.isPending}>
                <Rocket /> Start workflow
              </Button>
            </div>
          </section>
        )}
      </div>
    </div>
  );
}

function stepIndex(step: Step): number {
  return step === "team" ? 0 : step === "mission" ? 1 : 2;
}

/** Strips `//` line comments (quote-aware) so operators may paste JSONC. */
function stripJsonc(source: string): string {
  return source
    .split("\n")
    .map((line) => {
      let inString = false;
      for (let i = 0; i < line.length - 1; i++) {
        const char = line[i];
        if (char === '"' && line[i - 1] !== "\\") inString = !inString;
        if (!inString && char === "/" && line[i + 1] === "/") return line.slice(0, i);
      }
      return line;
    })
    .join("\n");
}
