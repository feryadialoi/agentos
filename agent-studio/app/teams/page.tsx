"use client";

/**
 * Team library (decision D1): TeamConfig JSONC documents are config
 * artifacts, not server runtime state, so the library persists in this
 * browser. The server keeps no team registry — it re-validates every
 * document authoritatively when a workflow starts.
 */

import { useMemo, useRef, useState } from "react";
import { useRouter } from "next/navigation";
import {
  Bot,
  Copy,
  Download,
  FileJson,
  FileText,
  Info,
  Pencil,
  Plus,
  Trash2,
  Upload,
} from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { Input, Textarea } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import { EmptyState } from "@/components/ui/misc";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { toast } from "@/components/layout/toast";
import {
  newId,
  PARALLEL_TEAM_TEMPLATE,
  SOLO_TEAM_TEMPLATE,
  useTeamLibrary,
  type TeamRecord,
} from "@/lib/store/teams";
import { teamConfigSchema, type TeamConfig } from "@/lib/api/types";
import { relativeTime } from "@/lib/utils";

export default function TeamsPage() {
  const library = useTeamLibrary();
  const router = useRouter();
  const fileInputRef = useRef<HTMLInputElement>(null);

  const [editorOpen, setEditorOpen] = useState(false);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [createdAtMs, setCreatedAtMs] = useState(() => Date.now());
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [source, setSource] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<TeamRecord | null>(null);

  const validation = useMemo(() => {
    if (!source.trim()) return { ok: false as const, team: null, error: null };
    try {
      // JSONC: strip line comments before parse (server uses json5).
      const json = JSON.parse(stripJsonc(source));
      return { ok: true as const, team: teamConfigSchema.parse(json), error: null };
    } catch (error) {
      return {
        ok: false as const,
        team: null,
        error: error instanceof Error ? error.message : String(error),
      };
    }
  }, [source]);

  const openNew = () => {
    setEditingId(null);
    setCreatedAtMs(Date.now());
    setName("");
    setDescription("");
    setSource("");
    setEditorOpen(true);
  };

  const openEdit = (record: TeamRecord) => {
    setEditingId(record.id);
    setCreatedAtMs(record.createdAtMs);
    setName(record.name);
    setDescription(record.description);
    setSource(record.source);
    setEditorOpen(true);
  };

  const importFile = async (file: File) => {
    const text = await file.text();
    openNew();
    setSource(text);
    toast("info", "File loaded into the editor", `${file.name} — review, then save.`);
  };

  const save = () => {
    if (!validation.ok) return;
    // The editor's name field wins over the JSONC "name" when set, so the
    // record label and the config always agree.
    const config: TeamConfig = name.trim()
      ? { ...validation.team, name: name.trim() }
      : validation.team;
    library.upsert({
      id: editingId ?? newId(),
      name: config.name,
      description: description.trim(),
      config,
      source,
      createdAtMs,
      updatedAtMs: Date.now(),
    });
    toast("success", "Team saved", config.name);
    setEditorOpen(false);
  };

  const duplicate = (record: TeamRecord) => {
    library.upsert({
      ...record,
      id: newId(),
      name: `${record.name} (copy)`,
      createdAtMs: Date.now(),
      updatedAtMs: Date.now(),
    });
    toast("success", "Team duplicated", record.name);
  };

  const exportTeam = (record: TeamRecord) => {
    const blob = new Blob([record.source], { type: "application/jsonc" });
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = `${record.name}.jsonc`;
    anchor.click();
    URL.revokeObjectURL(url);
  };

  const confirmDelete = () => {
    if (!deleteTarget) return;
    library.remove(deleteTarget.id);
    toast("success", "Team deleted", deleteTarget.name);
    setDeleteTarget(null);
  };

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Teams"
        description="Reusable autonomous-team configurations. Stored in this browser; export to share."
        actions={
          <>
            <Button variant="outline" size="sm" onClick={() => fileInputRef.current?.click()}>
              <Upload /> Import
            </Button>
            <Button variant="outline" size="sm" onClick={() => router.push("/teams/new")}>
              <Plus /> New team (guided)
            </Button>
            <Button size="sm" onClick={openNew}>
              <FileJson /> New team (JSON)
            </Button>
          </>
        }
      />
      <input
        ref={fileInputRef}
        type="file"
        accept=".jsonc,.json"
        className="hidden"
        aria-label="Import team config file"
        onChange={(e) => {
          const file = e.target.files?.[0];
          if (file) void importFile(file);
          e.target.value = "";
        }}
      />

      <div className="mx-auto flex w-full max-w-3xl flex-col gap-4 p-6">
        <div className="flex items-start gap-2 rounded-lg border bg-secondary/40 px-3 py-2 text-xs text-muted-foreground">
          <Info className="mt-0.5 size-4 shrink-0" />
          <p>
            The library is browser-local (localStorage) — the server keeps no team registry; a team is a
            config document that the server re-validates when a workflow starts. Export a team as .jsonc to
            share it, or import one into the editor.
          </p>
        </div>

        {library.teams.length === 0 ? (
          <EmptyState
            icon={Bot}
            title="No teams saved"
            description="Create a team from a template or import a TeamConfig JSONC file. Saved teams are reusable when starting workflows."
            action={
              <Button size="sm" onClick={openNew}>
                <Plus /> New team
              </Button>
            }
          />
        ) : (
          <ul className="flex flex-col gap-2">
            {library.teams.map((record) => {
              const roles = Array.from(new Set(record.config.agents.map((a) => a.role)));
              const isolations = Array.from(
                new Set(record.config.agents.map((a) => a.isolation ?? "shared")),
              );
              return (
                <li key={record.id} className="flex items-center gap-3 rounded-lg border bg-card px-3 py-2.5">
                  <div className="min-w-0 flex-1">
                    <div className="flex items-baseline gap-2">
                      <p className="truncate text-[13px] font-medium">{record.name}</p>
                      <span className="shrink-0 text-[11px] text-muted-foreground">
                        {record.config.agents.length} agent{record.config.agents.length === 1 ? "" : "s"}
                      </span>
                      {record.description ? (
                        <span className="hidden truncate text-[11px] text-muted-foreground md:block">
                          {record.description}
                        </span>
                      ) : null}
                    </div>
                    <div className="mt-1.5 flex flex-wrap items-center gap-1">
                      {roles.map((role) => (
                        <Badge key={role} status="outline">
                          {role}
                        </Badge>
                      ))}
                      {isolations.map((iso) => (
                        <Badge key={iso} status={iso === "git_worktree" ? "running" : "neutral"}>
                          {iso}
                        </Badge>
                      ))}
                    </div>
                  </div>
                  <span className="shrink-0 font-mono text-[11px] text-muted-foreground">
                    {relativeTime(record.updatedAtMs)}
                  </span>
                  <div className="flex shrink-0 items-center gap-0.5">
                    <Button variant="ghost" size="sm" onClick={() => openEdit(record)}>
                      <Pencil /> Edit
                    </Button>
                    <Button variant="ghost" size="sm" onClick={() => duplicate(record)}>
                      <Copy /> Duplicate
                    </Button>
                    <Button variant="ghost" size="sm" onClick={() => exportTeam(record)}>
                      <Download /> Export
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      className="text-failed hover:text-failed"
                      onClick={() => setDeleteTarget(record)}
                    >
                      <Trash2 /> Delete
                    </Button>
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </div>

      {/* Editor: new + edit share one dialog; validation is live. */}
      <Dialog open={editorOpen} onOpenChange={setEditorOpen}>
        <DialogContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>{editingId ? "Edit team" : "New team"}</DialogTitle>
            <DialogDescription>
              TeamConfig JSONC; // comments allowed. Client validation is a UX gate — the server
              re-validates when a workflow starts.
            </DialogDescription>
          </DialogHeader>
          <div className="grid grid-cols-2 gap-3">
            <div className="grid gap-1">
              <label htmlFor="team-name" className="text-xs font-medium">
                Name
              </label>
              <Input
                id="team-name"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="solo-developer"
                className="font-mono text-xs"
              />
            </div>
            <div className="grid gap-1">
              <label htmlFor="team-description" className="text-xs font-medium">
                Description
              </label>
              <Input
                id="team-description"
                value={description}
                onChange={(e) => setDescription(e.target.value)}
                placeholder="What this team is for"
              />
            </div>
          </div>
          <p className="text-[11px] text-muted-foreground">Name overrides the JSONC “name” field when set.</p>
          <div className="flex gap-2">
            <Button variant="ghost" size="sm" onClick={() => setSource(SOLO_TEAM_TEMPLATE)}>
              <FileText /> Solo developer template
            </Button>
            <Button variant="ghost" size="sm" onClick={() => setSource(PARALLEL_TEAM_TEMPLATE)}>
              <FileText /> Parallel team template
            </Button>
          </div>
          <Textarea
            value={source}
            onChange={(e) => setSource(e.target.value)}
            rows={14}
            spellCheck={false}
            className="font-mono text-xs"
            placeholder={SOLO_TEAM_TEMPLATE}
            aria-label="Team config JSONC"
          />
          {source.trim() && validation.error ? (
            <p className="text-xs text-failed">{validation.error}</p>
          ) : null}
          {validation.ok ? <p className="text-xs text-completed">Valid team config.</p> : null}
          <DialogFooter>
            <Button variant="ghost" size="sm" onClick={() => setEditorOpen(false)}>
              Cancel
            </Button>
            <Button size="sm" onClick={save} disabled={!validation.ok}>
              Save team
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* Delete confirmation */}
      <Dialog open={deleteTarget !== null} onOpenChange={(open) => !open && setDeleteTarget(null)}>
        <DialogContent>
          <DialogHeader>
            <DialogTitle>Delete team</DialogTitle>
            <DialogDescription>
              Remove “{deleteTarget?.name}” from this browser&apos;s library. Exported copies are unaffected.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button variant="ghost" size="sm" onClick={() => setDeleteTarget(null)}>
              Cancel
            </Button>
            <Button variant="destructive" size="sm" onClick={confirmDelete}>
              <Trash2 /> Delete
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  );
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
