"use client";

/**
 * New workflow (v0.12 §2, mission-first): the DEFAULT flow is one
 * prompt — "What should this team accomplish?" — and one AI proposal
 * covering BOTH the team (members, roles, permissions, models, policy)
 * and the task plan (dependencies, criteria). The human reviews a
 * single screen and approves; the guided builders are the adjustment
 * surface, never the authoring bottleneck. Architecture intent:
 * "planner agent drafts JSONC plans" (plans/v0.10 §6); Jev-ranked
 * single-approval design (0.90). Generation is not execution — nothing
 * starts until "Approve & start", which itself requires the server's
 * validation to pass.
 */

import { useState } from "react";
import { MissionFirstFlow } from "@/features/workflows/mission-flow";
import { AdvancedFlow } from "@/features/workflows/advanced-flow";

export default function NewWorkflowPage() {
  const [mode, setMode] = useState<"mission" | "advanced">("mission");

  return (
    <div className="flex h-full flex-col">
      {mode === "mission" ? (
        <MissionFirstFlow onAdvanced={() => setMode("advanced")} />
      ) : (
        <AdvancedFlow onBack={() => setMode("mission")} />
      )}
    </div>
  );
}
