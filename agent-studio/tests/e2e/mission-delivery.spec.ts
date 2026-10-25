/**
 * End-to-end acceptance scenario (v0.11 §9), executed against a real
 * AgentOS server with a live model:
 *
 *   open Studio → select a team → target a repository → submit a
 *   mission → watch the plan execute on the graph → approve the
 *   delivery → verify the delivered report.
 *
 * The server runs the real engine (durable store, scheduler, gates,
 * integration) with the ambiently configured model provider.
 */
import { expect, test } from "@playwright/test";

const repo = process.env.E2E_REPO ?? "/tmp/fixture-repo-missing";

const TEAM_JSONC = `{
  // Studio E2E team: one developer, one reviewer, delivery approval.
  // defaultModel must be "<provider-instance>/<model-id>" as configured
  // in the server's agentos.jsonc (this deployment: instance "opencode").
  "name": "studio-e2e",
  "defaultModel": "opencode/glm-5.3-flash",
  "agents": [
    {
      "name": "dev",
      "role": "developer",
      "isolation": "git_worktree",
      "permissions": ["write_file", "edit_file", "read_file", "list_files", "git_commit"],
      "maxTurns": 24
    },
    {
      "name": "rev",
      "role": "reviewer",
      "isolation": "shared",
      "permissions": ["read_file", "list_files"]
    }
  ],
  "workflow": {
    "maxConcurrent": 2,
    "reworkRounds": 1,
    "maxReworkTasks": 2,
    "deliveryGates": ["artifact"],
    "approvals": ["deliver"]
  },
  "gates": [
    { "name": "artifact", "type": "shell", "command": "test -f artifacts/done.md", "timeoutSecs": 60 }
  ]
}`;

function plan(goal: string): string {
  return JSON.stringify(
    {
      goal,
      tasks: [
        {
          id: "t1",
          title: "Write the delivery artifact",
          description: `Create the file artifacts/done.md (create the artifacts directory) containing exactly one line: delivered by agent studio e2e. Then commit it with git_commit.`,
          acceptanceCriteria: ["artifacts/done.md exists and contains the expected line"],
          deps: [],
          role: "developer",
        },
      ],
    },
    null,
    2,
  );
}

test("mission → execution → approval → delivery, through the UI", async ({ page }) => {
  test.setTimeout(900_000); // live model execution

  await page.goto("/");

  // --- Team selection: paste the TeamConfig JSONC in the start wizard.
  await page.goto("/workflows/new");
  await page.getByLabel("Team config JSONC").fill(TEAM_JSONC);
  await expect(page.getByText("Valid team config.")).toBeVisible();
  await page.getByRole("button", { name: "Use this team" }).click();

  // --- Mission: plan + workspace.
  await page.getByLabel("Workflow plan JSON").fill(plan("Studio E2E: write the delivery artifact"));
  await page.getByLabel("Workspace path").fill(repo);
  await page.getByRole("button", { name: "Review" }).click();

  // --- Review shows the real team and task DAG before the launch.
  await expect(page.getByText("studio-e2e", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Start workflow" }).click();

  // --- Redirects to the live workflow detail; the graph renders.
  await expect(page.getByTestId("workflow-graph")).toBeVisible({ timeout: 30_000 });
  await expect(page.getByText("studio E2E: write the delivery artifact", { exact: false })).toBeVisible();

  // --- The engine executes for real: the workflow parks on the
  //     delivery approval (badge count on the Approvals tab).
  await expect(page.getByRole("tab", { name: /Approvals \d/ })).toBeVisible({
    timeout: 600_000,
  });
  await page.getByRole("tab", { name: /Approvals/ }).click();

  const approve = page.getByRole("button", { name: "Approve", exact: true });
  await expect(approve).toBeVisible();
  await approve.click();
  await page.getByRole("dialog").getByRole("button", { name: "Approve" }).click();

  // --- Delivery completes; the phase badge reaches completed and the
  //     report tab carries the gates, changed files, integration tip.
  await expect(page.getByTestId("phase-badge").filter({ hasText: "completed" })).toBeVisible({
    timeout: 300_000,
  });
  await page.getByRole("tab", { name: /Report/ }).click();
  await expect(page.getByText("Integration tip", { exact: false })).toBeVisible();
});
