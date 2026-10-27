"use client";

/**
 * Team-builder draft persistence (v0.12 §6): a browser refresh must not
 * discard unfinished work. Drafts contain no secrets (team configs
 * reference providers by name), so localStorage is safe by the handoff's
 * own rule. Invalidation is explicit: schema/shape changes bump VERSION.
 */

import { persist } from "zustand/middleware";
import { create } from "zustand";
import type { TeamDraft } from "@/lib/team-builder/draft";
import { configToDraft, emptyDraft } from "@/lib/team-builder/draft";

const VERSION = 1;

export interface TeamDraftRecord {
  /** Draft keyed by library team id when editing, or "new" for a fresh one. */
  key: string;
  draft: TeamDraft;
  savedAtMs: number;
}

interface TeamDraftStore {
  drafts: Record<string, TeamDraftRecord>;
  save: (key: string, draft: TeamDraft) => void;
  clear: (key: string) => void;
}

export const useTeamDrafts = create<TeamDraftStore>()(
  persist(
    (set) => ({
      drafts: {},
      save: (key, draft) =>
        set((prev) => ({
          drafts: { ...prev.drafts, [key]: { key, draft, savedAtMs: Date.now() } },
        })),
      clear: (key) =>
        set((prev) => {
          const drafts = { ...prev.drafts };
          delete drafts[key];
          return { drafts };
        }),
    }),
    {
      name: "agent-studio-team-drafts",
      version: VERSION,
    },
  ),
);

/** Well-known draft keys. */
export const NEW_TEAM_DRAFT_KEY = "new";

/** Starting drafts described by behavior, not JSON (handoff §1). */
export interface TeamTemplate {
  id: string;
  label: string;
  behavior: string;
  build: () => TeamDraft;
}

function soloDraft(): TeamDraft {
  const draft = configToDraft({
    name: "Solo developer",
    defaultModel: "opencode/glm-5.3-flash",
    agents: [
      {
        name: "dev",
        role: "developer",
        isolation: "shared",
        permissions: ["read_file", "list_files", "grep", "write_file", "edit_file", "git_status", "git_diff", "git_commit"],
      },
    ],
    workflow: { maxConcurrent: 1, reworkRounds: 1, maxReworkTasks: 4, approvals: ["deliver"] },
  });
  draft.description = "One developer agent that plans and implements in the shared workspace.";
  draft.intendedUse = "Focused single-task work: small features, fixes, artifacts.";
  return draft;
}

function duoDraft(): TeamDraft {
  const draft = configToDraft({
    name: "Developer + reviewer",
    defaultModel: "opencode/glm-5.3-flash",
    agents: [
      {
        name: "dev",
        role: "developer",
        isolation: "git_worktree",
        permissions: ["read_file", "list_files", "grep", "write_file", "edit_file", "git_status", "git_diff", "git_commit", "shell"],
      },
      {
        name: "rev",
        role: "reviewer",
        isolation: "shared",
        permissions: ["read_file", "list_files", "grep", "git_status", "git_diff"],
      },
    ],
    workflow: { maxConcurrent: 2, reworkRounds: 1, maxReworkTasks: 4, approvals: ["deliver"] },
  });
  draft.description =
    "A developer implements in an isolated worktree; a reviewer reads the result and verdicts before integration.";
  draft.intendedUse = "Changes that need a second pair of eyes before landing.";
  return draft;
}

function parallelDraft(): TeamDraft {
  const draft = configToDraft({
    name: "Parallel implementation team",
    defaultModel: "opencode/glm-5.3-flash",
    agents: [
      { name: "dev-a", role: "developer", isolation: "git_worktree", permissions: ["read_file", "list_files", "grep", "write_file", "edit_file", "git_status", "git_diff", "git_commit", "shell"] },
      { name: "dev-b", role: "developer", isolation: "git_worktree", permissions: ["read_file", "list_files", "grep", "write_file", "edit_file", "git_status", "git_diff", "git_commit", "shell"] },
      { name: "rev", role: "reviewer", isolation: "shared", permissions: ["read_file", "list_files", "grep", "git_status", "git_diff"] },
    ],
    workflow: { maxConcurrent: 2, reworkRounds: 1, maxReworkTasks: 8, approvals: ["deliver"] },
  });
  draft.description =
    "Two developer agents work separate tasks at the same time in their own worktrees; a reviewer verifies, an integrator merges.";
  draft.intendedUse = "Multi-task missions with independent work streams.";
  return draft;
}

function researchDraft(): TeamDraft {
  const draft = configToDraft({
    name: "Research + implementation",
    defaultModel: "opencode/glm-5.3-flash",
    agents: [
      { name: "researcher", role: "architect", isolation: "shared", permissions: ["read_file", "list_files", "grep", "git_status", "git_diff"] },
      { name: "dev", role: "developer", isolation: "git_worktree", permissions: ["read_file", "list_files", "grep", "write_file", "edit_file", "git_status", "git_diff", "git_commit", "shell"] },
    ],
    workflow: { maxConcurrent: 2, reworkRounds: 1, maxReworkTasks: 6, approvals: ["deliver"] },
  });
  draft.description =
    "A researcher first maps the codebase and writes the approach; a developer then implements it in an isolated worktree.";
  draft.intendedUse = "Feature work that needs investigation before code.";
  return draft;
}

export const TEAM_TEMPLATES: TeamTemplate[] = [
  {
    id: "solo",
    label: "Solo developer",
    behavior: "One agent, shared workspace, one task at a time. Fastest loop; no second opinion.",
    build: soloDraft,
  },
  {
    id: "duo",
    label: "Developer and reviewer",
    behavior: "A developer implements in an isolated worktree; a reviewer must verdict the result before it integrates.",
    build: duoDraft,
  },
  {
    id: "parallel",
    label: "Parallel implementation team",
    behavior: "Two developers run separate tasks concurrently in their own worktrees, with a reviewer and a human approval at delivery.",
    build: parallelDraft,
  },
  {
    id: "research",
    label: "Research and implementation",
    behavior: "A researcher maps the problem first; a developer implements the agreed approach afterward.",
    build: researchDraft,
  },
  {
    id: "custom",
    label: "Custom team",
    behavior: "Start from a blank card and configure members yourself.",
    build: emptyDraft,
  },
];
