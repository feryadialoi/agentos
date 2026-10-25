import { describe, expect, it } from "vitest";
import {
  configToDraft,
  draftIssues,
  draftReady,
  draftToConfig,
  emptyDraft,
} from "@/lib/team-builder/draft";
import {
  emptyTask,
  emptyWorkflowDraft,
  hasDependencyCycle,
  planFromDraft,
  topologicalUidOrder,
  workflowDraftIssues,
  draftFromProposedPlan,
} from "@/lib/workflow-builder/draft";

describe("team builder drafts", () => {
  it("round-trips a config without losing unknown fields", () => {
    const source = {
      name: "ops",
      defaultModel: "opencode/glm-5.3-flash",
      agents: [{ name: "dev", role: "developer", permissions: ["read_file"], futureField: { nested: [1] } }],
      workflow: { maxConcurrent: 2, approvals: ["deliver"], customPolicy: "strict" },
      gates: [{ name: "tests", type: "shell", command: "cargo test" }],
      billing: "team-x",
    };
    const draft = configToDraft(source);
    const rebuilt = draftToConfig(draft);
    // Unknown fields survive verbatim.
    expect(rebuilt.billing).toBe("team-x");
    expect((rebuilt.agents as Record<string, unknown>[])[0].futureField).toEqual({ nested: [1] });
    expect((rebuilt.workflow as Record<string, unknown>).customPolicy).toBe("strict");
    // Modeled fields keep their values.
    expect(rebuilt.name).toBe("ops");
    expect(rebuilt.defaultModel).toBe("opencode/glm-5.3-flash");
    const agent = (rebuilt.agents as Record<string, unknown>[])[0];
    expect(agent.permissions).toEqual(["read_file"]);
    const gates = rebuilt.gates as { name: string; command: string }[];
    expect(gates).toHaveLength(1);
    expect(gates[0].command).toBe("cargo test");
    // Defaults the form adds (empty arrays) are semantically equivalent
    // for the server: serde treats missing and empty as the same.
  });

  it("generated configs carry only modeled fields for fresh drafts", () => {
    const draft = emptyDraft();
    draft.name = "t";
    draft.members[0].name = "a";
    draft.defaultModel = "opencode/glm-5.3-flash";
    const config = draftToConfig(draft);
    expect(config.name).toBe("t");
    expect(config.defaultModel).toBe("opencode/glm-5.3-flash");
    expect(config).not.toHaveProperty("billing");
    const agent = (config.agents as Record<string, unknown>[])[0];
    expect(agent).not.toHaveProperty("model");
    expect(agent.permissions).toEqual([]);
  });

  it("flags duplicate members, missing names, and bad model specs with field paths", () => {
    const draft = emptyDraft();
    draft.name = "";
    draft.defaultModel = "glm-5.3-flash";
    draft.members.push({ ...emptyDraft().members[0], name: "a", modelOverride: "bare-model" });
    const issues = draftIssues(draft);
    const paths = issues.map((i) => i.path);
    expect(paths).toContain("name");
    expect(paths).toContain("defaultModel");
    expect(issues.find((i) => i.path === "members[1].model")).toBeTruthy();
    expect(draftReady(draft)).toBe(false);
  });
});

describe("workflow builder drafts", () => {
  it("assigns positional ids and maps dependency uids onto them", () => {
    const draft = emptyWorkflowDraft();
    draft.goal = "ship it";
    draft.tasks.push(emptyTask("reviewer"));
    const [first, second] = draft.tasks;
    second.deps = [first.uid];
    second.criteria = ["done"];
    first.criteria = ["started"];
    const { plan } = planFromDraft(draft);
    const tasks = plan.tasks as { id: string; deps: string[] }[];
    expect(tasks[0].id).toBe("t1");
    expect(tasks[1].id).toBe("t2");
    expect(tasks[1].deps).toEqual(["t1"]);
  });

  it("detects dependency cycles", () => {
    const a = { uid: "a", deps: ["b"] };
    const b = { uid: "b", deps: ["a"] };
    expect(topologicalUidOrder([a, b])).toBeNull();
    expect(
      hasDependencyCycle([
        { uid: "a", deps: ["b"], title: "", description: "", role: "", criteria: [], extra: {} },
        { uid: "b", deps: ["a"], title: "", description: "", role: "", criteria: [], extra: {} },
      ]),
    ).toBe(true);
  });

  it("maps human-readable issues to fields", () => {
    const draft = emptyWorkflowDraft();
    draft.goal = "  ";
    draft.tasks[0].role = "ghost";
    const issues = workflowDraftIssues(draft, ["developer"]);
    const messages = issues.map((i) => i.message).join(" ");
    expect(issues.some((i) => i.path === "goal")).toBe(true);
    expect(messages).toContain("accomplish");
    expect(messages).toContain("No team member works as");
    expect(issues.some((i) => i.path === "team")).toBe(true);
  });

  it("imports a server-proposed plan into editable cards and remaps deps", () => {
    const draft = emptyWorkflowDraft();
    const imported = draftFromProposedPlan(draft, {
      goal: "migrate",
      tasks: [
        { id: "t1", title: "research", description: "d", role: "architect", acceptanceCriteria: ["a"], deps: [] },
        { id: "t2", title: "implement", description: "d", role: "developer", acceptanceCriteria: ["b"], deps: ["t1"] },
      ],
    });
    expect(imported.tasks).toHaveLength(2);
    expect(imported.tasks[1].deps).toEqual([imported.tasks[0].uid]);
    expect(imported.tasks[0].criteria).toEqual(["a"]);
    const { plan } = planFromDraft(imported);
    const tasks = plan.tasks as { id: string; deps: string[] }[];
    expect(tasks[1].deps).toEqual(["t1"]);
  });
});
