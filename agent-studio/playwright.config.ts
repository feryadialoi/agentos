import { defineConfig } from "@playwright/test";

/**
 * E2E against a real stack: the Studio dev server plus a live AgentOS
 * server (Rust/Axum) executing a real autonomous workflow. globalSetup
 * owns both processes and the fixture git repository.
 */
export default defineConfig({
  testDir: "./tests/e2e",
  timeout: 120_000,
  globalTimeout: 900_000,
  expect: { timeout: 15_000 },
  fullyParallel: false,
  workers: 1,
  retries: 0,
  reporter: [["list"]],
  use: {
    baseURL: process.env.STUDIO_URL ?? "http://127.0.0.1:3100",
    trace: "retain-on-failure",
  },  globalSetup: "./tests/e2e/global-setup.ts",
  globalTeardown: "./tests/e2e/global-teardown.ts",
});
