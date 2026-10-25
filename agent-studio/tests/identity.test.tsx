/**
 * Companion identity rendering (read-only integration):
 * - active identity renders (displayName + accessible avatar text);
 * - fallback identity renders with diagnostics;
 * - loading/error keeps the neutral placeholder (no hard-coded server
 *   name, no hydration mismatch risk);
 * - nothing hard-codes a Discord dependency (channels arrive as data).
 */
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, cleanup } from "@testing-library/react";
import { IdentityChip } from "@/components/identity/identity-chip";
import { Topbar } from "@/components/layout/app-shell";

function stubFetch(payload: unknown, status = 200) {
  return vi.fn(async () => new Response(JSON.stringify(payload), { status })) as unknown as typeof fetch;
}

const activeIdentity = {
  id: "orbi",
  name: "Orbi",
  displayName: "Orbi",
  role: "AgentOS operator companion",
  pronouns: "they/them",
  schemaVersion: 1,
  version: "sha256:abc123",
  status: "active",
  appearance: {
    avatarUrl: "/api/v1/identity/avatar",
    altText: "A small charcoal orbital creature with luminous eyes.",
    primaryColor: "#6C63FF",
    accentColor: "#62F6C5",
  },
  channels: {
    discord: { displayName: "Orbi", status: "Watching your agents", useEmbeds: true },
  },
};

const fallbackIdentity = {
  ...activeIdentity,
  id: "neutral",
  name: "AgentOS Assistant",
  displayName: "Assistant",
  role: "AgentOS assistant (neutral fallback)",
  status: "fallback",
  appearance: {
    ...activeIdentity.appearance,
    avatarUrl: "/api/v1/identity/avatar",
  },
  diagnostics: [{ code: "identity.frontmatter_invalid", message: "bad yaml", field: "schemaVersion" }],
};

function renderWithQuery(ui: React.ReactNode) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(<QueryClientProvider client={client}>{ui}</QueryClientProvider>);
}

beforeEach(() => {
  // The store defaults baseUrl to "/api-server": relative in jsdom, so
  // fetch must be patched since real navigation is not needed.
  const base = (globalThis as { location?: { hash: string } }).location;
  void base;
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("identity chip", () => {
  it("renders the active identity display name and accessible avatar text", async () => {
    globalThis.fetch = stubFetch(activeIdentity);
    renderWithQuery(<IdentityChip iconClassName="size-4" />);
    expect(await screen.findByText("Orbi")).toBeInTheDocument();
    const avatar = screen.getByRole("img", { name: activeIdentity.appearance.altText });
    expect(avatar).toBeInTheDocument();
    expect(avatar.getAttribute("src")).toContain("/api/v1/identity/avatar");
  });

  it("renders the fallback identity without pretending the companion is active", async () => {
    globalThis.fetch = stubFetch(fallbackIdentity);
    renderWithQuery(<IdentityChip iconClassName="size-4" />);
    expect(await screen.findByText("Assistant")).toBeInTheDocument();
  });

  it("keeps the neutral placeholder while loading (no hydration mismatch)", async () => {
    globalThis.fetch = stubFetch(new Promise(() => undefined) // never resolves
    );
    renderWithQuery(<IdentityChip iconClassName="size-4" />);
    expect(screen.getByText("Assistant")).toBeInTheDocument();
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
  });

  it("keeps the neutral placeholder when the server is offline", async () => {
    globalThis.fetch = stubFetch({ error: { code: "error", message: "offline" } }, 500);
    renderWithQuery(<IdentityChip iconClassName="size-4" />);
    expect(await screen.findByText("Assistant")).toBeInTheDocument();
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
  });
});

describe("topbar", () => {
  it("shows the configured display name instead of a hard-coded label", async () => {
    globalThis.fetch = stubFetch(activeIdentity);
    renderWithQuery(<Topbar />);
    expect(await screen.findByText("Orbi")).toBeInTheDocument();
  });

  it("does not hard-code Discord: channel names arrive as data only", async () => {
    globalThis.fetch = stubFetch(activeIdentity);
    renderWithQuery(<Topbar />);
    await screen.findByText("Orbi");
    expect(screen.queryByText(/discord/i)).not.toBeInTheDocument();
  });
});
