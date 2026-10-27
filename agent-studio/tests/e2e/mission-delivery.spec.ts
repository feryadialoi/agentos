/**
 * End-to-end acceptance scenario (v0.12, mission-first), executed
 * against a real AgentOS server with a live model — the DEFAULT
 * authoring journey:
 *
 *   describe the mission in one prompt → AgentOS drafts BOTH the team
 *   and the plan (one planner call) → single review screen → validate
 *   the workspace → Approve & start (server-validated) → watch the
 *   graph → approve the delivery → verify the delivered report.
 *
 * The planner drafts are validated by the deterministic server
 * validators before start unlocks; the operator never writes JSON.
 */
import { execSync } from "node:child_process";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test } from "@playwright/test";

// A fresh repo per run: the acceptance journey must not contend with
// leftovers from earlier runs (a dirty workspace correctly blocks start).
let repo: string;
test.beforeAll(() => {
  if (process.env.E2E_REPO) {
    repo = process.env.E2E_REPO;
    return;
  }
  repo = mkdtempSync(join(tmpdir(), "agentos-e2e-"));
  const git = (cmd: string) => execSync(`git ${cmd}`, { cwd: repo, stdio: "pipe" });
  git("init -b main");
  git(`-c user.email=e2e@agentos.local -c user.name="AgentOS E2E" commit --allow-empty -m "init"`);
});

test("mission-first: AI proposal → one approval → execution → delivery, through the UI", async ({ page }) => {
  test.setTimeout(900_000); // live model execution

  // --- Mission: one prompt describes everything. The artifact content
  //     carries a per-run marker so every run delivers a REAL new
  //     commit (the repo keeps prior deliveries on main).
  const marker = `run ${new Date().toISOString().replace(/[-:.TZ]/g, "").slice(0, 14)}`;
  await page.goto("/workflows/new");
  await page
    .getByLabel("Mission goal")
    .fill(`Studio E2E: write the delivery artifact. Create the file artifacts/done.md (create the artifacts directory) whose entire content is exactly one line: delivered by agent studio e2e ${marker}. Then commit it with git_commit.`);

  // --- Workspace: server-validated before start.
  await page.getByLabel("Repository path").fill(repo);
  await page.getByRole("button", { name: "Validate", exact: true }).click();
  await expect(page.getByText(/Valid: branch/)).toBeVisible({ timeout: 15_000 });

  // --- ONE planner call drafts the team AND the plan.
  await page.getByRole("button", { name: /Propose with AgentOS/ }).click();
  await expect(page.getByText("Review the proposal")).toBeVisible({ timeout: 90_000 });

  // The review screen must show the proposed team + plan; the server
  // verdict lands automatically. Start unlocks only when it accepts.
  await expect(page.getByText("Proposed team")).toBeVisible();
  await expect(page.getByText("Proposed plan")).toBeVisible();
  await expect(
    page.getByText(/The server accepts this proposal|The server found problems|needs adjustments/),
  ).toBeVisible({ timeout: 60_000 });

  const startButton = page.getByRole("button", { name: /Approve & start/ });
  await expect(startButton).toBeEnabled({ timeout: 60_000 });
  await startButton.click();

  // --- Redirects to the live workflow detail; the graph renders.
  await expect(page.getByTestId("workflow-graph")).toBeVisible({ timeout: 30_000 });
  // The planner rephrases the mission goal — assert on the durable
  // per-run marker it must carry through, not the exact prose.
  await expect(page.getByText(/run \d{10,}/i).first()).toBeVisible({ timeout: 30_000 });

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
