/**
 * Gateway delivery dashboard (ADR 0038):
 * - rows render with state counts on the filter tabs;
 * - only dead rows offer Retry/Delete, and Retry posts to the retry
 *   endpoint;
 * - a failed load renders an error state with retry, never "No deliveries".
 */
import { describe, expect, it, vi, afterEach } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, cleanup, fireEvent, waitFor } from "@testing-library/react";
import GatewayDeliveriesPage from "@/app/gateway/deliveries/page";

const page = {
  items: [
    {
      id: 7,
      createdMs: 1_700_000_000_000,
      kind: "attention",
      severity: "failure",
      channelId: "chan-notify",
      threadId: null,
      state: "dead",
      attempts: 6,
      nextAttemptMs: 1_700_000_000_000,
      lastError: "delivery rejected (400): discord rest status 400 Bad Request",
      deliveredMs: null,
      providerMessageId: null,
      summary: "Workflow failed wf-1",
    },
    {
      id: 6,
      createdMs: 1_699_999_000_000,
      kind: "permission",
      severity: "attention",
      channelId: "chan-1",
      threadId: "thr-1",
      state: "delivered",
      attempts: 1,
      nextAttemptMs: 1_699_999_000_000,
      lastError: null,
      deliveredMs: 1_699_999_000_500,
      providerMessageId: "m-1",
      summary: "Permission needed: shell",
    },
  ],
  counts: { pending: 0, sending: 0, delivered: 1, dead: 1 },
};

function renderPage() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <GatewayDeliveriesPage />
    </QueryClientProvider>,
  );
}

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("gateway deliveries page", () => {
  it("lists rows with counts and retries a dead row", async () => {
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (init?.method === "POST" && url.includes("/api/v1/gateway/deliveries/7/retry")) {
        return new Response(JSON.stringify({ ...page.items[0], state: "pending", attempts: 0 }), {
          status: 200,
        });
      }
      return new Response(JSON.stringify(page), { status: 200 });
    });
    globalThis.fetch = fetchMock as unknown as typeof fetch;

    renderPage();
    expect(await screen.findByText("Workflow failed wf-1")).toBeInTheDocument();
    expect(screen.getByText("chan-1 / thr-1")).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /dead\s*1/ })).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /All\s*2/ })).toBeInTheDocument();

    // Only the dead row carries actions.
    const retryButtons = screen.getAllByRole("button", { name: /Retry/ });
    expect(retryButtons).toHaveLength(1);
    expect(screen.getAllByRole("button", { name: /Delete/ })).toHaveLength(1);

    fireEvent.click(retryButtons[0]);
    await waitFor(() =>
      expect(
        fetchMock.mock.calls.some(
          ([url, init]) =>
            String(url).includes("/api/v1/gateway/deliveries/7/retry") && init?.method === "POST",
        ),
      ).toBe(true),
    );
  });

  it("shows quiet-hours held and digested rows with their own tabs", async () => {
    const quietPage = {
      items: [
        {
          ...page.items[0],
          id: 12,
          kind: "attention",
          severity: "information",
          state: "held",
          attempts: 0,
          lastError: null,
          summary: "Workflow completed wf-2",
        },
        {
          ...page.items[0],
          id: 11,
          kind: "attention",
          severity: "information",
          state: "digested",
          attempts: 0,
          lastError: null,
          digestId: 13,
          summary: "Workflow completed wf-1",
        },
      ],
      counts: { pending: 0, sending: 0, held: 1, delivered: 0, digested: 1, dead: 0 },
    };
    globalThis.fetch = vi.fn(
      async () => new Response(JSON.stringify(quietPage), { status: 200 }),
    ) as unknown as typeof fetch;

    renderPage();
    expect(await screen.findByText("Workflow completed wf-2")).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /held\s*1/ })).toBeInTheDocument();
    expect(screen.getByRole("tab", { name: /digested\s*1/ })).toBeInTheDocument();
    expect(screen.getByText("in digest #13")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Retry/ })).not.toBeInTheDocument();
  });

  it("renders a load failure as an error with retry, not an empty queue", async () => {
    globalThis.fetch = vi.fn(
      async () =>
        new Response(JSON.stringify({ error: { code: "internal", message: "database locked" } }), {
          status: 500,
        }),
    ) as unknown as typeof fetch;

    renderPage();
    expect(await screen.findByText("The delivery queue could not be loaded")).toBeInTheDocument();
    expect(screen.getByText(/database locked/)).toBeInTheDocument();
    expect(screen.queryByText("No deliveries")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Retry/ })).toBeInTheDocument();
  });
});
