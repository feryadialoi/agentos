/**
 * The team-config library (decision D1): TeamConfig JSONC documents are
 * config artifacts, not server runtime state, so the library persists
 * browser-locally with JSONC import/export for durability and sharing.
 * Starting a workflow posts the full document to the AgentOS server,
 * which re-validates it authoritatively.
 */
"use client";

import { create } from "zustand";
import { persist } from "zustand/middleware";
import type { TeamConfig } from "@/lib/api/types";

export interface TeamRecord {
  /** Client-side id (uuid); the server has no team registry. */
  id: string;
  name: string;
  description: string;
  /** Canonical JSON (not JSONC) — the editable JSONC lives in `source`. */
  config: TeamConfig;
  /** Raw JSONC source the user edits; parsed into `config` on save. */
  source: string;
  createdAtMs: number;
  updatedAtMs: number;
}

interface TeamsState {
  teams: TeamRecord[];
  upsert: (record: TeamRecord) => void;
  remove: (id: string) => void;
}

export const useTeamLibrary = create<TeamsState>()(
  persist(
    (set) => ({
      teams: [],
      upsert: (record) =>
        set((state) => {
          const rest = state.teams.filter((t) => t.id !== record.id);
          return { teams: [...rest, record].sort((a, b) => b.updatedAtMs - a.updatedAtMs) };
        }),
      remove: (id) => set((state) => ({ teams: state.teams.filter((t) => t.id !== id) })),
    }),
    { name: "agent-studio-teams" },
  ),
);

export function newId(): string {
  return crypto.randomUUID();
}

export const SOLO_TEAM_TEMPLATE = `{
  // One developer + one reviewer; delivery to the parent branch needs
  // an explicit human approval. defaultModel must be
  // "<provider-instance>/<model-id>" exactly as configured in the
  // server's agentos.jsonc (this template assumes the common
  // "opencode" instance name).
  "name": "solo-developer",
  "defaultModel": "opencode/glm-5.3-flash",
  "agents": [
    {
      "name": "dev",
      "role": "developer",
      "isolation": "git_worktree",
      "permissions": ["write_file", "edit_file", "read_file", "list_files", "git_commit"],
      "maxTurns": 40
    },
    {
      "name": "rev",
      "role": "reviewer",
      "isolation": "shared",
      "permissions": ["read_file", "list_files", "git_diff"]
    }
  ],
  "workflow": {
    "maxConcurrent": 2,
    "reworkRounds": 1,
    "maxReworkTasks": 4,
    "deliveryGates": ["tests"],
    "approvals": ["deliver"]
  },
  "gates": [
    { "name": "tests", "type": "shell", "command": "cargo test", "timeoutSecs": 600 }
  ]
}`;

export const PARALLEL_TEAM_TEMPLATE = `{
  // Two parallel developers with worktree isolation + reviewer + gates.
  // defaultModel must be "<provider-instance>/<model-id>" exactly as
  // configured in the server's agentos.jsonc.
  "name": "parallel-build",
  "defaultModel": "opencode/glm-5.3-flash",
  "agents": [
    { "name": "arch", "role": "architect", "isolation": "shared" },
    { "name": "dev-a", "role": "developer-a", "isolation": "git_worktree",
      "permissions": ["write_file", "edit_file", "read_file", "list_files", "git_commit"] },
    { "name": "dev-b", "role": "developer-b", "isolation": "git_worktree",
      "permissions": ["write_file", "edit_file", "read_file", "list_files", "git_commit"] },
    { "name": "rev", "role": "reviewer", "isolation": "shared",
      "permissions": ["read_file", "list_files", "git_diff"] }
  ],
  "workflow": {
    "maxConcurrent": 3,
    "reworkRounds": 1,
    "maxReworkTasks": 6,
    "deliveryGates": ["tests"],
    "approvals": ["deliver"]
  },
  "gates": [
    { "name": "tests", "type": "shell", "command": "cargo test", "timeoutSecs": 600 }
  ]
}`;
