/**
 * Boots the full stack for E2E:
 * 1. a scratch git repository (the workflow workspace),
 * 2. the real AgentOS server (`agentos serve`, live provider from the
 *    environment config; mock fallback happens upstream if no key),
 * 3. the Studio dev server proxied to it.
 *
 * Both processes are killed in global-teardown.
 */
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import { mkdtempSync, writeFileSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";

export const STATE: {
  scratch: string;
  repo: string;
  agentOs?: ChildProcess;
  studio?: ChildProcess;
} = { scratch: "", repo: "" };

function git(cwd: string, args: string[]) {
  const result = spawnSync(cmdGit(), args, {
    cwd,
    encoding: "utf8",
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: "studio-e2e",
      GIT_AUTHOR_EMAIL: "studio-e2e@local",
      GIT_COMMITTER_NAME: "studio-e2e",
      GIT_COMMITTER_EMAIL: "studio-e2e@local",
    },
  });
  if (result.status !== 0) {
    throw new Error(`git ${args.join(" ")} failed: ${result.stderr}`);
  }
}

function cmdGit(): string {
  return "git";
}

export default async function globalSetup() {
  // Attach mode: STUDIO_URL points at an already-running stack (used
  // when a Studio dev server owns the .next directory). The repo is
  // optional — the spec creates a hermetic scratch repo when E2E_REPO
  // is unset or empty.
  if (process.env.STUDIO_URL) {
    console.log(`[e2e] attach mode: studio=${process.env.STUDIO_URL} repo=${process.env.E2E_REPO || "(hermetic per-run)"}`);
    await waitForServer(process.env.STUDIO_URL);
    return;
  }

  // 1. Scratch workspace + fixture git repo.
  STATE.scratch = mkdtempSync(path.join(tmpdir(), "agent-studio-e2e-"));
  STATE.repo = path.join(STATE.scratch, "fixture-repo");
  mkdirSync(STATE.repo);
  git(STATE.repo, ["init", "-qb", "main"]);
  writeFileSync(path.join(STATE.repo, "README.md"), "# fixture\n");
  git(STATE.repo, ["add", "."]);
  git(STATE.repo, ["commit", "-qm", "init"]);
  process.env.E2E_REPO = STATE.repo;

  // 2. AgentOS server (Rust). Live model from the ambient config; the
  //    server falls back to the mock provider with a warning when no
  //    credentials exist, which still exercises the real engine.
  const serverPort = process.env.AGENTOS_PORT ?? "4096";
  STATE.agentOs = spawn(
    path.join(__dirname, "../../..", "target", "debug", "agentos"),
    ["serve", "--port", serverPort],
    { cwd: STATE.scratch, stdio: ["ignore", "pipe", "pipe"] },
  );
  STATE.agentOs.stderr?.on("data", (chunk: Buffer) =>
    console.error(`[agentos] ${chunk.toString().trim()}`),
  );

  // 3. Studio dev server with the proxy pointed at the AgentOS server.
  STATE.studio = spawn(
    "pnpm",
    ["exec", "next", "dev", "-p", "3100"],
    {
      cwd: path.join(__dirname, "../.."),
      stdio: ["ignore", "pipe", "pipe"],
      env: {
        ...process.env,
        AGENTOS_SERVER_URL: `http://127.0.0.1:${serverPort}`,
      },
    },
  );
  STATE.studio.stdout?.on("data", (chunk: Buffer) =>
    console.log(`[studio] ${chunk.toString().trim()}`),
  );
  STATE.studio.stderr?.on("data", (chunk: Buffer) =>
    console.error(`[studio] ${chunk.toString().trim()}`),
  );

  // Wait for both readiness points.
  await Promise.all([waitForServer(`http://127.0.0.1:${serverPort}/health/ready`), waitForServer("http://127.0.0.1:3100")]);
}

async function waitForServer(url: string, attempts = 120): Promise<void> {
  for (let i = 0; i < attempts; i++) {
    try {
      const response = await fetch(url);
      if (response.ok) return;
    } catch {
      // not up yet
    }
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  throw new Error(`server at ${url} never became ready`);
}
