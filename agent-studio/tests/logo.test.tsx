/**
 * The logo follows the dragon (specs/agentos-code.md R-032): its color, the
 * official gray without one, and the same for the icon of the tab.
 */
import { readFileSync } from "node:fs";
import { afterEach, describe, expect, it, vi } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, render, waitFor } from "@testing-library/react";
import { Logo, LOGO_COLORS, TabIcon } from "@/components/brand/logo";

function show(payload: unknown, status = 200) {
  globalThis.fetch = vi.fn(async () => new Response(JSON.stringify(payload), { status })) as unknown as typeof fetch;
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <Logo />
      <TabIcon />
    </QueryClientProvider>,
  );
}
const fills = () => [...document.querySelectorAll("svg path")].map((path) => path.getAttribute("fill"));
const tab = () => decodeURIComponent(document.querySelector('link[rel="icon"]')?.getAttribute("href") ?? "");

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("logo", () => {
  it("has the color of the dragon, also in the tab", async () => {
    show({ color: "obsidian" });
    await waitFor(() => expect(fills()).toEqual(LOGO_COLORS.obsidian));
    for (const color of LOGO_COLORS.obsidian) expect(tab()).toContain(color);
    expect(document.querySelectorAll('link[rel="icon"]')).toHaveLength(1);
  });

  it.each([
    ["no color is chosen", { color: null }, 200],
    ["the color is not known here", { color: "plaid" }, 200],
    ["the server is older or away", { error: { code: "not_found", message: "no" } }, 404],
  ])("is gray when %s", async (_why, payload, status) => {
    show(payload, status);
    await waitFor(() => expect(globalThis.fetch).toHaveBeenCalled());
    expect(fills()).toEqual(LOGO_COLORS.onyx);
    expect(tab()).toContain(LOGO_COLORS.onyx[0]);
  });

  it("knows every color of the configuration", () => {
    const schema = readFileSync("../docs/schema/agentos.schema.json", "utf8");
    const named = (value: unknown): string[] => {
      if (!value || typeof value !== "object") return [];
      const { enum: some, const: one } = value as { enum?: string[]; const?: string };
      return [...(some ?? []), ...(one ? [one] : []), ...Object.values(value).flatMap(named)];
    };
    const { $defs, definitions } = JSON.parse(schema);
    expect(named(($defs ?? definitions).MascotColor).sort()).toEqual(Object.keys(LOGO_COLORS).sort());
  });
});
