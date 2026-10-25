"use client";

/**
 * New Team (v0.12): the guided builder — identity, member cards,
 * grouped permissions, execution policy, quality gates and approval
 * points, and a review step with Summary / Permissions / Generated JSON
 * views. The primary action is "Save team". JSON import/export/paste
 * stay available for advanced use; unknown fields in imported configs
 * round-trip untouched. Drafts persist across refreshes (no secrets in
 * team configs).
 */

import { useMemo, useState } from "react";
import { useRouter } from "next/navigation";
import {
  ArrowLeft,
  ArrowRight,
  Check,
  Copy,
  FileJson,
  Plus,
  Save,
  Trash2,
  Users,
} from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input, Textarea } from "@/components/ui/input";
import { Card, CardContent } from "@/components/ui/card";
import { toast } from "@/components/layout/toast";
import { useTeamLibrary, newId } from "@/lib/store/teams";
import { NEW_TEAM_DRAFT_KEY, TEAM_TEMPLATES, useTeamDrafts } from "@/lib/store/team-drafts";
import {
  APPROVAL_KINDS,
  PERMISSION_GROUPS,
  configToDraft,
  draftIssues,
  draftReady,
  draftToConfig,
  emptyMember,
  newUid,
  type AgentCardDraft,
  type GateDraft,
  type TeamDraft,
} from "@/lib/team-builder/draft";
import { cn } from "@/lib/utils";

const STEPS = ["Identity", "Members", "Permissions", "Execution", "Gates", "Review"] as const;

export default function NewTeamPage() {
  const router = useRouter();
  const library = useTeamLibrary();
  const draftStore = useTeamDrafts();

  const [step, setStep] = useState(0);
  const [draft, setDraft] = useState<TeamDraft>(() => {
    const existing = useTeamDrafts.getState().drafts[NEW_TEAM_DRAFT_KEY];
    return existing?.draft ?? TEAM_TEMPLATES[0].build();
  });
  const [imported, setImported] = useState(false);
  const [importText, setImportText] = useState("");
  const [showJsonImport, setShowJsonImport] = useState(false);

  const issues = useMemo(() => draftIssues(draft), [draft]);
  const ready = issues.length === 0;
  const config = useMemo(() => draftToConfig(draft), [draft]);

  const patch = (partial: Partial<TeamDraft>) => {
    setDraft((prev) => {
      const next = { ...prev, ...partial };
      draftStore.save(NEW_TEAM_DRAFT_KEY, next);
      return next;
    });
  };

  const save = () => {
    if (!ready) return;
    const json = JSON.stringify(config, null, 2);
    library.upsert({
      id: newId(),
      name: draft.name.trim(),
      description: draft.description.trim(),
      config: config as never,
      source: json,
      createdAtMs: Date.now(),
      updatedAtMs: Date.now(),
    });
    draftStore.clear(NEW_TEAM_DRAFT_KEY);
    toast("success", "Team saved", `${draft.name.trim()} is in the library and ready to start missions.`);
    router.push("/teams");
  };

  const applyImport = (text: string) => {
    try {
      const stripped = text.replace(/^\s*\/\/.*$/gm, "").trim();
      const parsed = JSON.parse(stripped) as Record<string, unknown>;
      const next = configToDraft(parsed);
      setDraft(next);
      setImported(true);
      setShowJsonImport(false);
      draftStore.save(NEW_TEAM_DRAFT_KEY, next);
      toast("success", "Config loaded", "Review the members, permissions, and policy, then save.");
    } catch (error) {
      toast("error", "Not a valid team config", error instanceof Error ? error.message : String(error));
    }
  };

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="New team"
        description="Configure how your autonomous team works — members, permissions, policy, and gates. No JSON required."
        actions={
          <Button size="sm" variant="outline" onClick={() => setShowJsonImport((v) => !v)}>
            <FileJson /> Paste or edit JSON
          </Button>
        }
      />

      {showJsonImport && (
        <div className="mx-6 mb-4 grid gap-2 rounded-lg border bg-card p-4">
          <p className="text-xs text-muted-foreground">
            Paste an existing TeamConfig JSON/JSONC — the form loads everything it understands and
            preserves every field it does not (visible in the generated JSON). Editing here switches
            the builder to raw mode; save from the Review step.
          </p>
          <Textarea
            value={importText}
            onChange={(e) => setImportText(e.target.value)}
            placeholder={'{ "name": "my-team", "agents": [ … ] }'}
            className="min-h-40 font-mono text-xs"
            aria-label="Team config JSON"
          />
          <div className="flex gap-2">
            <Button size="sm" onClick={() => applyImport(importText)} disabled={importText.trim() === ""}>
              Load into builder
            </Button>
            <Button size="sm" variant="outline" onClick={() => setShowJsonImport(false)}>
              Close
            </Button>
          </div>
        </div>
      )}

      <nav aria-label="Builder steps" className="flex flex-wrap items-center gap-1 border-b px-6 py-2">
        {STEPS.map((label, index) => (
          <span key={label} className="flex items-center gap-1">
            {index > 0 && <ArrowRight className="size-3 text-muted-foreground/50" aria-hidden />}
            <button
              type="button"
              aria-current={step === index ? "step" : undefined}
              onClick={() => setStep(index)}
              className={cn(
                "flex items-center gap-1.5 rounded-md px-2 py-1 text-xs transition-colors",
                step === index
                  ? "bg-secondary font-medium text-foreground"
                  : index < step
                    ? "text-muted-foreground hover:bg-accent"
                    : "text-muted-foreground/70 hover:bg-accent",
              )}
            >
              {index < step && <Check className="size-3 text-completed" />}
              {label}
            </button>
          </span>
        ))}
        {imported && <Badge status="pending">edited from JSON</Badge>}
      </nav>

      <div className="flex-1 overflow-y-auto p-6">
        <div className="mx-auto w-full max-w-3xl">
          {step === 0 && (
            <IdentityStep draft={draft} patch={patch} />
          )}
          {step === 1 && (
            <MembersStep
              draft={draft}
              patch={patch}
              modelOptions={[]}
            />
          )}
          {step === 2 && <PermissionsStep draft={draft} patch={patch} />}
          {step === 3 && <ExecutionStep draft={draft} patch={patch} />}
          {step === 4 && <GatesStep draft={draft} patch={patch} />}
          {step === 5 && (
            <ReviewStep draft={draft} config={config} issues={issues} />
          )}
        </div>
      </div>

      <div className="flex items-center justify-between border-t bg-card px-6 py-3">
        <Button variant="outline" size="sm" disabled={step === 0} onClick={() => setStep((s) => Math.max(0, s - 1))}>
          <ArrowLeft /> Back
        </Button>
        <div className="flex items-center gap-3">
          {!ready && (
            <span className="text-[11px] text-muted-foreground">
              {issues.length === 1 ? issues[0].message : `${issues.length} fields need attention`}
            </span>
          )}
          {step < STEPS.length - 1 ? (
            <Button size="sm" onClick={() => setStep((s) => Math.min(STEPS.length - 1, s + 1))}>
              Next
            </Button>
          ) : (
            <Button size="sm" disabled={!draftReady(draft)} onClick={save}>
              <Save /> Save team
            </Button>
          )}
        </div>
      </div>
    </div>
  );
}

// ------------------------------------------------------------------ steps

function Field({
  label,
  hint,
  error,
  children,
}: {
  label: string;
  hint?: string;
  error?: string;
  children: React.ReactNode;
}) {
  return (
    <label className="grid gap-1 text-xs">
      <span className="font-medium">{label}</span>
      {children}
      {error ? (
        <span className="text-failed">{error}</span>
      ) : hint ? (
        <span className="text-muted-foreground">{hint}</span>
      ) : null}
    </label>
  );
}

function IdentityStep({ draft, patch }: { draft: TeamDraft; patch: (partial: Partial<TeamDraft>) => void }) {
  return (
    <div className="grid gap-4">
      <div className="grid gap-2">
        <p className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">Starting template</p>
        <div className="grid gap-2 md:grid-cols-2">
          {TEAM_TEMPLATES.map((template) => (
            <button
              key={template.id}
              type="button"
              onClick={() => patch(template.build())}
              className={cn(
                "rounded-lg border p-3 text-left transition-colors hover:bg-accent/50",
                draft.name === template.build().name && "border-primary",
              )}
            >
              <span className="text-[13px] font-medium">{template.label}</span>
              <span className="mt-0.5 block text-xs text-muted-foreground">{template.behavior}</span>
            </button>
          ))}
        </div>
        <p className="text-[11px] text-muted-foreground">
          Templates describe behavior; every field stays editable in the next steps.
        </p>
      </div>
      <Field label="Team name">
        <Input value={draft.name} onChange={(e) => patch({ name: e.target.value })} placeholder="api-rework team" />
      </Field>
      <Field label="Description (optional)" hint="What this team is for — shown in the library.">
        <Input value={draft.description} onChange={(e) => patch({ description: e.target.value })} />
      </Field>
      <Field label="Intended use (optional)" hint="The missions this team should take on.">
        <Input value={draft.intendedUse} onChange={(e) => patch({ intendedUse: e.target.value })} />
      </Field>
      <ModelField
        label="Default model for members without an override"
        value={draft.defaultModel}
        onChange={(value) => patch({ defaultModel: value })}
      />
    </div>
  );
}

function ModelField({
  label,
  value,
  onChange,
}: {
  label: string;
  value: string;
  onChange: (value: string) => void;
}) {
  return (
    <Field
      label={label}
      hint="provider/model — pick from verified models on the Models & providers page. Unverified models are blocked at workflow start."
    >
      <Input value={value} onChange={(e) => onChange(e.target.value)} placeholder="opencode/glm-5.3-flash" className="font-mono text-xs" />
    </Field>
  );
}

function MembersStep({
  draft,
  patch,
}: {
  draft: TeamDraft;
  patch: (partial: Partial<TeamDraft>) => void;
  modelOptions: string[];
}) {
  const update = (uid: string, partial: Partial<AgentCardDraft>) =>
    patch({ members: draft.members.map((m) => (m.uid === uid ? { ...m, ...partial } : m)) });

  const move = (uid: string, delta: number) => {
    const index = draft.members.findIndex((m) => m.uid === uid);
    const target = index + delta;
    if (target < 0 || target >= draft.members.length) return;
    const members = [...draft.members];
    const [item] = members.splice(index, 1);
    members.splice(target, 0, item);
    patch({ members });
  };

  return (
    <div className="grid gap-4">
      <p className="text-xs text-muted-foreground">
        Each member is one agent identity the mission planner can bind tasks to by role. Order is
        preference for role resolution.
      </p>
      {draft.members.map((member, index) => (
        <Card key={member.uid}>
          <CardContent className="grid gap-3 p-4">
            <div className="flex items-center justify-between gap-2">
              <span className="flex items-center gap-2 text-[13px] font-medium">
                <Users className="size-3.5 text-muted-foreground" />
                Member {index + 1}
              </span>
              <div className="flex items-center gap-1">
                <Button size="sm" variant="ghost" onClick={() => move(member.uid, -1)} disabled={index === 0} aria-label="Move up">
                  ↑
                </Button>
                <Button size="sm" variant="ghost" onClick={() => move(member.uid, 1)} disabled={index === draft.members.length - 1} aria-label="Move down">
                  ↓
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  aria-label="Duplicate member"
                  onClick={() => {
                    const copy: AgentCardDraft = {
                      ...member,
                      uid: newUid(),
                      name: `${member.name}-copy`,
                      extra: { ...member.extra },
                    };
                    const members = [...draft.members];
                    members.splice(index + 1, 0, copy);
                    patch({ members });
                  }}
                >
                  <Copy /> Duplicate
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  aria-label="Remove member"
                  disabled={draft.members.length === 1}
                  onClick={() => patch({ members: draft.members.filter((m) => m.uid !== member.uid) })}
                >
                  <Trash2 />
                </Button>
              </div>
            </div>
            <div className="grid gap-3 md:grid-cols-2">
              <Field label="Display name">
                <Input value={member.name} onChange={(e) => update(member.uid, { name: e.target.value })} placeholder="dev-a" />
              </Field>
              <Field label="Role" hint="Tasks bind to this tag (developer, reviewer, architect…).">
                <Input value={member.role} onChange={(e) => update(member.uid, { role: e.target.value })} placeholder="developer" />
              </Field>
            </div>
            <div className="grid gap-3 md:grid-cols-2">
              <ModelField label="Model override (optional)" value={member.modelOverride} onChange={(value) => update(member.uid, { modelOverride: value })} />
              <Field label="Workspace isolation" hint="Own worktree = files stay isolated until integration; shared = works directly in the workspace.">
                <div className="flex gap-1.5">
                  <Button size="sm" type="button" variant={member.isolation === "git_worktree" ? "default" : "outline"} onClick={() => update(member.uid, { isolation: "git_worktree" })}>
                    Own worktree
                  </Button>
                  <Button size="sm" type="button" variant={member.isolation === "shared" ? "default" : "outline"} onClick={() => update(member.uid, { isolation: "shared" })}>
                    Shared workspace
                  </Button>
                </div>
              </Field>
            </div>
            <div className="grid gap-3 md:grid-cols-2">
              <Field label="Max turns (optional)" hint="Per-task turn budget. Empty = engine default.">
                <Input
                  type="number"
                  min={1}
                  value={member.maxTurns ?? ""}
                  onChange={(e) => update(member.uid, { maxTurns: e.target.value === "" ? null : Number(e.target.value) })}
                />
              </Field>
              <Field label="Responsibility / system prompt (optional)" hint="Overrides the role's default prompt.">
                <Textarea value={member.system} onChange={(e) => update(member.uid, { system: e.target.value })} className="min-h-16 text-xs" />
              </Field>
            </div>
            <details className="rounded-md border p-3">
              <summary className="cursor-pointer text-xs font-medium">
                Capabilities ({member.permissions.length} permissions, {member.skills.length} skills, {member.knowledgeScopes.length} knowledge scopes, {member.mcpServers.length} MCP servers)
              </summary>
              <div className="mt-3 grid gap-2">
                {PERMISSION_GROUPS.map((group) => (
                  <div key={group.label} className="grid gap-1">
                    <p className="text-xs font-medium">{group.label}</p>
                    <div className="flex flex-wrap gap-1.5">
                      {group.tools.map((tool) => {
                        const active = member.permissions.includes(tool.id);
                        return (
                          <button
                            key={tool.id}
                            type="button"
                            aria-pressed={active}
                            title={group.consequence}
                            onClick={() =>
                              update(member.uid, {
                                permissions: active
                                  ? member.permissions.filter((p) => p !== tool.id)
                                  : [...member.permissions, tool.id],
                              })
                            }
                            className={cn(
                              "rounded-md border px-2 py-1 text-[11px]",
                              active ? "border-primary bg-primary/10 text-foreground" : "text-muted-foreground",
                            )}
                          >
                            {tool.label}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                ))}
                <Field label="Skills (comma-separated SKILL.md names)">
                  <Input
                    value={member.skills.join(", ")}
                    onChange={(e) => update(member.uid, { skills: e.target.value.split(",").map((s) => s.trim()).filter(Boolean) })}
                    className="text-xs"
                  />
                </Field>
                <Field label="Knowledge scopes (comma-separated)">
                  <Input
                    value={member.knowledgeScopes.join(", ")}
                    onChange={(e) => update(member.uid, { knowledgeScopes: e.target.value.split(",").map((s) => s.trim()).filter(Boolean) })}
                    className="text-xs"
                  />
                </Field>
                <Field label="MCP servers (comma-separated)">
                  <Input
                    value={member.mcpServers.join(", ")}
                    onChange={(e) => update(member.uid, { mcpServers: e.target.value.split(",").map((s) => s.trim()).filter(Boolean) })}
                    className="text-xs"
                  />
                </Field>
              </div>
            </details>
          </CardContent>
        </Card>
      ))}
      <Button
        variant="outline"
        size="sm"
        className="justify-self-start"
        onClick={() => patch({ members: [...draft.members, emptyMember()] })}
      >
        <Plus /> Add member
      </Button>
    </div>
  );
}

function PermissionsStep({ draft, patch }: { draft: TeamDraft; patch: (partial: Partial<TeamDraft>) => void }) {
  return (
    <div className="grid gap-4">
      <p className="text-xs text-muted-foreground">
        Toggle a tool for every member that should have it. Unlisted tools fall through the
        server&apos;s default policy (ask → deny for unattended agents). The consequence of each
        grant is described under the group.
      </p>
      {PERMISSION_GROUPS.map((group) => (
        <Card key={group.label}>
          <CardContent className="grid gap-2 p-4">
            <p className="text-[13px] font-medium">{group.label}</p>
            <p className="text-xs text-muted-foreground">{group.consequence}</p>
            <div className="flex flex-wrap gap-1.5">
              {group.tools.map((tool) => {
                const holders = draft.members.filter((m) => m.permissions.includes(tool.id)).length;
                return (
                  <span key={tool.id} className="rounded-md border px-2 py-1 text-[11px]">
                    {tool.label}:{" "}
                    <span className="font-mono text-muted-foreground">
                      {holders}/{draft.members.length}
                    </span>
                  </span>
                );
              })}
            </div>
            <div className="grid gap-2 pt-1 md:grid-cols-2">
              {draft.members.map((member) => {
                const memberTools = group.tools.filter((t) => member.permissions.includes(t.id));
                return (
                  <div key={member.uid} className="rounded-md border p-2">
                    <p className="text-xs font-medium">{member.name || "unnamed member"}</p>
                    <div className="mt-1.5 flex flex-wrap gap-1.5">
                      {group.tools.map((tool) => {
                        const active = memberTools.some((t) => t.id === tool.id);
                        return (
                          <button
                            key={tool.id}
                            type="button"
                            aria-pressed={active}
                            onClick={() =>
                              patch({
                                members: draft.members.map((m) =>
                                  m.uid === member.uid
                                    ? {
                                        ...m,
                                        permissions: active
                                          ? m.permissions.filter((p) => p !== tool.id)
                                          : [...m.permissions, tool.id],
                                      }
                                    : m,
                                ),
                              })
                            }
                            className={cn(
                              "flex items-center gap-1 rounded-md border px-2 py-1 text-[11px]",
                              active ? "border-primary bg-primary/10 text-foreground" : "text-muted-foreground",
                            )}
                          >
                            {active && <Check className="size-3" />}
                            {tool.label}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                );
              })}
            </div>
          </CardContent>
        </Card>
      ))}
      <Card>
        <CardContent className="grid gap-2 p-4">
          <p className="text-[13px] font-medium">Human approval points</p>
          <p className="text-xs text-muted-foreground">
            Actions that pause the workflow for an operator decision. Only actions the server
            supports are offered.
          </p>
          {APPROVAL_KINDS.map((kind) => {
            const active = draft.approvals.includes(kind.id);
            return (
              <label key={kind.id} className="flex cursor-pointer items-start gap-2 rounded-md border p-2 text-xs has-checked:border-primary">
                <input
                  type="checkbox"
                  checked={active}
                  onChange={() =>
                    patch({
                      approvals: active
                        ? draft.approvals.filter((a) => a !== kind.id)
                        : [...draft.approvals, kind.id],
                    })
                  }
                  className="mt-0.5"
                />
                <span>
                  <span className="font-medium">{kind.label}</span>
                  <span className="block text-muted-foreground">{kind.consequence}</span>
                </span>
              </label>
            );
          })}
        </CardContent>
      </Card>
    </div>
  );
}

function ExecutionStep({ draft, patch }: { draft: TeamDraft; patch: (partial: Partial<TeamDraft>) => void }) {
  return (
    <div className="grid gap-4">
      <Field label="Maximum concurrent tasks" hint="How many tasks run at the same time.">
        <Input type="number" min={1} value={draft.maxConcurrent} onChange={(e) => patch({ maxConcurrent: Number(e.target.value) })} className="w-40" />
      </Field>
      <Field label="Rework rounds per task" hint="After a task fails, how many bounded fix rounds it gets.">
        <Input type="number" min={0} value={draft.reworkRounds} onChange={(e) => patch({ reworkRounds: Number(e.target.value) })} className="w-40" />
      </Field>
      <Field label="Maximum rework tasks (workflow-wide)" hint="Caps total rework so a doomed mission stops instead of churning.">
        <Input type="number" min={0} value={draft.maxReworkTasks} onChange={(e) => patch({ maxReworkTasks: Number(e.target.value) })} className="w-40" />
      </Field>
      <Field label="Stall timeout (seconds, optional)" hint="No activity for this long → stall handling. Empty = disabled.">
        <Input type="number" min={1} value={draft.stallTimeoutSecs ?? ""} onChange={(e) => patch({ stallTimeoutSecs: e.target.value === "" ? null : Number(e.target.value) })} className="w-40" />
      </Field>
      <Field label="Task deadline (seconds, optional)" hint="Hard wall-clock limit per task run. Empty = disabled.">
        <Input type="number" min={1} value={draft.taskTimeoutSecs ?? ""} onChange={(e) => patch({ taskTimeoutSecs: e.target.value === "" ? null : Number(e.target.value) })} className="w-40" />
      </Field>
      <div className="rounded-md border p-3 text-xs text-muted-foreground">
        <p className="font-medium text-foreground">Model fallback behavior</p>
        Model fallbacks never activate silently: if a model is not ready, workflow start is blocked
        with a corrective message instead of quietly switching to another provider. Configure the
        server default and fallback on the{" "}
        <a href="/models" className="text-primary underline underline-offset-2">
          Models &amp; providers
        </a>{" "}
        page.
      </div>
    </div>
  );
}

function GatesStep({ draft, patch }: { draft: TeamDraft; patch: (partial: Partial<TeamDraft>) => void }) {
  const update = (uid: string, partial: Partial<GateDraft>) =>
    patch({ gates: draft.gates.map((g) => (g.uid === uid ? { ...g, ...partial } : g)) });

  return (
    <div className="grid gap-4">
      <p className="text-xs text-muted-foreground">
        Quality gates run as evidence before delivery. A shell gate runs a command in the workspace
        (exit code = verdict); a reviewer gate asks a role agent for a structured verdict. Failure
        blocks delivery unless you leave it out of the delivery set.
      </p>
      {draft.gates.map((gate, index) => (
        <Card key={gate.uid}>
          <CardContent className="grid gap-3 p-4">
            <div className="flex items-center justify-between">
              <p className="text-[13px] font-medium">Gate {index + 1}</p>
              <Button size="sm" variant="ghost" aria-label="Remove gate" onClick={() => patch({ gates: draft.gates.filter((g) => g.uid !== gate.uid), deliveryGates: draft.deliveryGates.filter((n) => n !== gate.name) })}>
                <Trash2 />
              </Button>
            </div>
            <div className="grid gap-3 md:grid-cols-2">
              <Field label="Gate name">
                <Input value={gate.name} onChange={(e) => update(gate.uid, { name: e.target.value })} placeholder="tests" />
              </Field>
              <Field label="Type">
                <div className="flex gap-1.5">
                  <Button size="sm" type="button" variant={gate.kind === "shell" ? "default" : "outline"} onClick={() => update(gate.uid, { kind: "shell" })}>
                    Shell command
                  </Button>
                  <Button size="sm" type="button" variant={gate.kind === "agent_review" ? "default" : "outline"} onClick={() => update(gate.uid, { kind: "agent_review" })}>
                    Reviewer verdict
                  </Button>
                </div>
              </Field>
            </div>
            {gate.kind === "shell" ? (
              <div className="grid gap-3">
                <Field label="Command" hint="Runs in the workspace root; exit 0 = pass.">
                  <Input value={gate.command} onChange={(e) => update(gate.uid, { command: e.target.value })} placeholder="cargo test" className="font-mono text-xs" />
                </Field>
                <div className="grid gap-3 md:grid-cols-2">
                  <Field label="Working directory (optional)" hint="Relative to the workspace root.">
                    <Input value={gate.cwd} onChange={(e) => update(gate.uid, { cwd: e.target.value })} className="font-mono text-xs" />
                  </Field>
                  <Field label="Timeout (seconds, optional)">
                    <Input type="number" min={1} value={gate.timeoutSecs ?? ""} onChange={(e) => update(gate.uid, { timeoutSecs: e.target.value === "" ? null : Number(e.target.value) })} className="w-40" />
                  </Field>
                </div>
              </div>
            ) : (
              <Field label="Reviewer role" hint="The role that reviews (empty = any reviewer).">
                <Input value={gate.agent} onChange={(e) => update(gate.uid, { agent: e.target.value })} placeholder="reviewer" />
              </Field>
            )}
            <label className="flex items-center gap-2 text-xs">
              <input
                type="checkbox"
                checked={draft.deliveryGates.includes(gate.name.trim())}
                onChange={() =>
                  patch({
                    deliveryGates: draft.deliveryGates.includes(gate.name.trim())
                      ? draft.deliveryGates.filter((n) => n !== gate.name.trim())
                      : [...draft.deliveryGates, gate.name.trim()],
                  })
                }
              />
              Failure blocks delivery (runs at the delivery stage)
            </label>
          </CardContent>
        </Card>
      ))}
      <Button
        variant="outline"
        size="sm"
        className="justify-self-start"
        onClick={() =>
          patch({
            gates: [
              ...draft.gates,
              { uid: newUid(), name: "", kind: "shell", command: "", cwd: "", timeoutSecs: 60, agent: "" },
            ],
          })
        }
      >
        <Plus /> Add gate
      </Button>
    </div>
  );
}

function ReviewStep({
  draft,
  config,
  issues,
}: {
  draft: TeamDraft;
  config: Record<string, unknown>;
  issues: { path: string; message: string }[];
}) {
  const [view, setView] = useState<"summary" | "permissions" | "json">("summary");
  const errors = issues.filter((i) => !i.path.startsWith("plan."));

  return (
    <div className="grid gap-4">
      <div className="flex gap-1.5">
        {(["summary", "permissions", "json"] as const).map((v) => (
          <Button key={v} size="sm" variant={view === v ? "default" : "outline"} onClick={() => setView(v)}>
            {v === "json" ? "Generated JSON" : v[0].toUpperCase() + v.slice(1)}
          </Button>
        ))}
      </div>

      {errors.length > 0 && (
        <div className="rounded-lg border border-failed/40 bg-failed/5 p-3 text-xs">
          <p className="font-medium">Before saving, fix:</p>
          <ul className="mt-1 list-disc pl-4 text-muted-foreground">
            {errors.map((issue) => (
              <li key={issue.path}>{issue.message}</li>
            ))}
          </ul>
        </div>
      )}

      {view === "summary" && (
        <div className="grid gap-3 text-xs">
          <SummaryRow label="Team" value={`${draft.name} — ${draft.description || "no description"}`} />
          <SummaryRow label="Default model" value={draft.defaultModel || "(server default)"} mono />
          <SummaryRow
            label="Members"
            value={draft.members
              .map((m) => `${m.name || "?"} (${m.role}, ${m.isolation === "git_worktree" ? "own worktree" : "shared"}, ${m.modelOverride || "team default model"})`)
              .join("; ")}
          />
          <SummaryRow label="Concurrency" value={`${draft.maxConcurrent} parallel task${draft.maxConcurrent === 1 ? "" : "s"}`} />
          <SummaryRow label="Retry policy" value={`${draft.reworkRounds} rework round(s) per task, max ${draft.maxReworkTasks} rework tasks`} />
          <SummaryRow
            label="Human approvals"
            value={draft.approvals.length === 0 ? "none — delivery is automatic" : draft.approvals.map((a) => APPROVAL_KINDS.find((k) => k.id === a)?.label ?? a).join(", ")}
          />
          <SummaryRow label="Quality gates" value={draft.gates.length === 0 ? "none" : draft.gates.map((g) => `${g.name}${draft.deliveryGates.includes(g.name.trim()) ? " (blocks delivery)" : ""}`).join(", ")} />
          <SummaryRow label="Isolation" value={draft.members.map((m) => `${m.name}: ${m.isolation === "git_worktree" ? "worktree" : "shared"}`).join(", ")} />
        </div>
      )}

      {view === "permissions" && (
        <div className="grid gap-2 text-xs">
          {draft.members.map((member) => (
            <div key={member.uid} className="rounded-md border p-3">
              <p className="text-[13px] font-medium">{member.name || "unnamed member"} · {member.role}</p>
              <p className="mt-1 text-muted-foreground">
                {member.permissions.length === 0 ? "no tool grants (will be unable to act)" : member.permissions.join(", ")}
              </p>
              <p className="mt-1 text-muted-foreground">
                skills: {member.skills.length ? member.skills.join(", ") : "none"} · knowledge:{" "}
                {member.knowledgeScopes.length ? member.knowledgeScopes.join(", ") : "none"} · MCP:{" "}
                {member.mcpServers.length ? member.mcpServers.join(", ") : "none"}
              </p>
            </div>
          ))}
          <SummaryRow label="Delivery pauses for approval" value={draft.approvals.length === 0 ? "no — fully automatic" : draft.approvals.join(", ")} />
        </div>
      )}

      {view === "json" && (
        <div className="grid gap-2">
          <p className="text-xs text-muted-foreground">
            Exactly what will be stored and sent to the server when a workflow starts. Fields the
            form does not model (imported configs) are preserved here.
          </p>
          <pre className="max-h-96 overflow-auto rounded-lg border bg-secondary/40 p-3 font-mono text-[11px] leading-relaxed">
            {JSON.stringify(config, null, 2)}
          </pre>
        </div>
      )}
    </div>
  );
}

function SummaryRow({ label, value, mono }: { label: string; value: string; mono?: boolean }) {
  return (
    <div className="grid gap-0.5 rounded-md border p-2.5">
      <span className="text-[10px] font-semibold uppercase tracking-wider text-muted-foreground">{label}</span>
      <span className={cn("text-[13px]", mono && "font-mono text-xs")}>{value}</span>
    </div>
  );
}
