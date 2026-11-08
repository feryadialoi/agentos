/**
 * Gateway overview page (read-only settings view):
 * - a configured gateway renders install, health, access, notifications
 *   and audit sections from the server, secrets only as configured flags;
 * - an unconfigured gateway says so instead of rendering empty sections;
 * - a failed settings load renders an error with retry, never "not configured";
 * - Send posts the test message and links to Deliveries.
 */
import { describe, expect, it, vi, afterEach } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, cleanup, fireEvent, waitFor, within } from "@testing-library/react";
import GatewayPage from "@/app/gateway/page";

const settings = {
  configured: true,
  provider: "discord",
  install: {
    applicationId: "app-1",
    transport: "ws",
    botToken: { configured: true },
    publicKey: { configured: false },
    studioBaseUrl: null,
  },
  access: {
    guildAllowlist: ["guild-1"],
    channelAllowlist: [],
    chatChannels: ["chan-chat"],
    busyInputMode: "queue",
    userBindings: [
      { installationId: null, externalUserId: "u-1", principal: "alice" },
      { installationId: "app-1", externalUserId: "u-2", principal: "bob" },
    ],
  },
  notifications: {
    notifyChannel: "chan-notify",
    quietHours: {
      start: "22:00",
      end: "07:00",
      utcOffset: "+07:00",
      description: "22:00 to 07:00 UTC+07:00",
      openNow: true,
      endsAtMs: 1_700_000_000_000,
    },
    subscriptions: [
      { event: "approval_requested", label: "Approval requested", severity: "attention", quietHours: "immediate" },
      { event: "workflow_completed", label: "Workflow completed", severity: "information", quietHours: "held" },
    ],
  },
};

const health = {
  configured: true,
  transport: "ws",
  websocket: {
    started: true,
    connected: true,
    lastHeartbeatAckMs: 1_700_000_000_000,
    lastHeartbeatAckAgeMs: 4_000,
    lastReadyMs: 1_699_999_000_000,
    lastResumedMs: null,
    reconnects: 2,
  },
  commandSync: [{ guild: "guild-1", state: "current", atMs: 1_699_999_000_000 }],
  outbox: { counts: { pending: 1, sending: 0, held: 3, delivered: 9, digested: 0, dead: 0 } },
  notifier: { notifyChannelConfigured: true, running: true },
  checkedAtMs: 1_700_000_004_000,
};

const auditPage = {
  items: [
    {
      id: 41,
      tsMs: 1_700_000_000_000,
      category: "gateway",
      actor: "local",
      action: "test_message",
      detail: { channel: "chan-notify", delivery: 5 },
    },
  ],
  nextBefore: 41,
};

type Handler = (url: string, init?: RequestInit) => Response | undefined;

function mockFetch(handler: Handler) {
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    return handler(url, init) ?? new Response("{}", { status: 404 });
  });
  globalThis.fetch = fetchMock as unknown as typeof fetch;
  return fetchMock;
}

const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status });

function configuredHandler(extra?: Handler): Handler {
  return (url, init) => {
    const handled = extra?.(url, init);
    if (handled) return handled;
    if (url.includes("/api/v1/gateway/settings")) return json(settings);
    if (url.includes("/api/v1/gateway/health")) return json(health);
    if (url.includes("/api/v1/audit")) {
      return url.includes("before=41")
        ? json({ items: [{ ...auditPage.items[0], id: 40, action: "status", detail: null }], nextBefore: null })
        : json(auditPage);
    }
    return undefined;
  };
}

function renderPage() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <GatewayPage />
    </QueryClientProvider>,
  );
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("gateway overview page", () => {
  it("renders a configured gateway and pages the audit trail", async () => {
    const fetchMock = mockFetch(configuredHandler());
    renderPage();

    expect(await screen.findByText("app-1", { selector: "span" })).toBeInTheDocument();
    expect(screen.getByText(/edited in/)).toBeInTheDocument();
    // Secrets: configured flags only.
    const install = screen.getByText("Bot token").parentElement as HTMLElement;
    expect(within(install).getByText("configured")).toBeInTheDocument();
    const key = screen.getByText("Interaction public key").parentElement as HTMLElement;
    expect(within(key).getByText("not configured")).toBeInTheDocument();
    // Health (websocket), access, notifications.
    expect(await screen.findByText("websocket connected")).toBeInTheDocument();
    expect(screen.getByText("4s ago")).toBeInTheDocument();
    expect(screen.getByText("bob")).toBeInTheDocument();
    expect(screen.getByText("any")).toBeInTheDocument();
    expect(screen.getByText("open now")).toBeInTheDocument();
    expect(screen.getByText("held for the digest")).toBeInTheDocument();
    expect(screen.getByText("sent immediately")).toBeInTheDocument();
    // Audit with load more.
    expect(await screen.findByText("test_message")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Load more" }));
    expect(await screen.findByText("status")).toBeInTheDocument();
    expect(fetchMock.mock.calls.some(([url]) => String(url).includes("before=41"))).toBe(true);
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "Load more" })).not.toBeInTheDocument(),
    );
  });

  it("says when the gateway is not configured", async () => {
    mockFetch((url) =>
      url.includes("/api/v1/gateway/settings") ? json({ configured: false }) : undefined,
    );
    renderPage();
    expect(await screen.findByText("Gateway not configured")).toBeInTheDocument();
    expect(screen.queryByText("Install")).not.toBeInTheDocument();
  });

  it("renders a settings load failure as an error with retry", async () => {
    mockFetch(() =>
      json({ error: { code: "internal", message: "database locked" } }, 500),
    );
    renderPage();
    expect(await screen.findByText("The gateway settings could not be loaded")).toBeInTheDocument();
    expect(screen.getByText(/database locked/)).toBeInTheDocument();
    expect(screen.queryByText("Gateway not configured")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Retry/ })).toBeInTheDocument();
  });

  it("sends a test message and links to deliveries", async () => {
    const fetchMock = mockFetch(
      configuredHandler((url, init) =>
        init?.method === "POST" && url.includes("/api/v1/gateway/test-message")
          ? json({ id: 77, channelId: "chan-notify", state: "pending" }, 202)
          : undefined,
      ),
    );
    renderPage();
    const box = await screen.findByLabelText("Test message text");
    fireEvent.change(box, { target: { value: "hello" } });
    fireEvent.click(screen.getByRole("button", { name: /Send/ }));

    expect(await screen.findByText(/Delivery #77 queued/)).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "View in Deliveries" })).toHaveAttribute(
      "href",
      "/gateway/deliveries",
    );
    const post = fetchMock.mock.calls.find(
      ([url, init]) => String(url).includes("/test-message") && init?.method === "POST",
    );
    expect(JSON.parse(String(post?.[1]?.body))).toEqual({ text: "hello" });
  });
});
