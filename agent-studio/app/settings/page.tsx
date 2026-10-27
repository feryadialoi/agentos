"use client";

/**
 * Studio settings: server connection (base URL + bearer token), live
 * server status with the platform metadata the server reports, and the
 * theme. Everything persists in this browser only.
 */

import { useState } from "react";
import Link from "next/link";
import { useTheme } from "next-themes";
import { Moon, Save, Sun } from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Badge } from "@/components/ui/badge";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Separator, Skeleton } from "@/components/ui/misc";
import { toast } from "@/components/layout/toast";
import { useStudioStore } from "@/lib/store/studio";
import { useServerHealth } from "@/lib/api/health";
import { useIdentity, useModels, useTools } from "@/lib/api/hooks";
import { resolveUrl } from "@/lib/api/client";
import { useMounted } from "@/lib/hooks/use-mounted";

export default function SettingsPage() {
  const connection = useStudioStore();
  const health = useServerHealth();
  const identity = useIdentity();
  const models = useModels();
  const tools = useTools();
  const theme = useTheme();
  const mounted = useMounted();

  const [baseUrl, setBaseUrl] = useState(() => connection.baseUrl);
  const [token, setToken] = useState(() => connection.token);

  const saveConnection = () => {
    connection.setConnection(baseUrl.trim() || "/api-server", token);
    toast("success", "Connection saved", "Applies to new server requests immediately.");
  };

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Settings"
        description="Server connection, live server status, and appearance — stored in this browser."
      />
      <div className="mx-auto flex w-full max-w-3xl flex-col gap-4 p-6">
        <Card>
          <CardHeader>
            <CardTitle>Connection</CardTitle>
            <CardDescription>
              Where the studio&apos;s HTTP client sends AgentOS server requests. Persisted to localStorage.
            </CardDescription>
          </CardHeader>
          <CardContent className="flex flex-col gap-3">
            <div className="grid gap-1">
              <label htmlFor="base-url" className="text-xs font-medium">
                Server base URL
              </label>
              <Input
                id="base-url"
                value={baseUrl}
                onChange={(e) => setBaseUrl(e.target.value)}
                placeholder="/api-server or http://127.0.0.1:4096"
                className="font-mono text-xs"
                autoComplete="off"
              />
              <p className="text-[11px] text-muted-foreground">
                “/api-server” routes through the built-in Next.js proxy — same-origin, no CORS. Use a direct
                address such as “http://127.0.0.1:4096” to reach the server without the proxy.
              </p>
            </div>
            <div className="grid gap-1">
              <label htmlFor="bearer-token" className="text-xs font-medium">
                Bearer token
              </label>
              <Input
                id="bearer-token"
                type="password"
                value={token}
                onChange={(e) => setToken(e.target.value)}
                placeholder="empty unless the server runs with --api-key"
                className="font-mono text-xs"
                autoComplete="off"
              />
              <p className="text-[11px] text-muted-foreground">
                Token required only when the server runs with --api-key; stored in this browser only.
              </p>
            </div>
            <div className="flex items-center gap-2">
              <Button size="sm" onClick={saveConnection}>
                <Save /> Save connection
              </Button>
              <span className="text-[11px] text-muted-foreground">Applies to new requests immediately.</span>
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Companion identity</CardTitle>
            <CardDescription>
              The active AgentOS operator companion (read-only). The identity
              shapes presentation only — never permissions or approvals — and
              falls back to the neutral assistant when its package fails
              validation.
            </CardDescription>
          </CardHeader>
          <CardContent className="flex flex-col gap-3">
            <div className="flex items-center gap-3">
              {identity.data ? (
                // eslint-disable-next-line @next/next/no-img-element
                <img
                  src={resolveUrl(identity.data.appearance.avatarUrl)}
                  alt={identity.data.appearance.altText}
                  className="size-10 rounded-md object-cover"
                />
              ) : (
                <Skeleton className="size-10 rounded-md" />
              )}
              <div className="min-w-0 text-xs">
                {identity.isLoading ? (
                  <Skeleton className="h-5 w-40" />
                ) : identity.data ? (
                  <>
                    <p className="text-sm font-medium">
                      {identity.data.displayName}{" "}
                      <span className="font-mono text-[10px] text-muted-foreground">
                        ({identity.data.id})
                      </span>
                    </p>
                    <p className="text-muted-foreground">{identity.data.role}</p>
                  </>
                ) : (
                  <p className="text-muted-foreground">
                    server offline — the active identity appears here when connected
                  </p>
                )}
              </div>
            </div>
            {identity.data && (
              <div className="grid gap-1.5 text-xs">
                <KeyValue label="schema" value={`v${identity.data.schemaVersion}`} />
                <KeyValue label="version" value={identity.data.version} mono />
                <KeyValue
                  label="status"
                  value={
                    <span className="flex items-center gap-2">
                      <Badge status={identity.data.status === "active" ? "completed" : "failed"}>
                        {identity.data.status}
                      </Badge>
                    </span>
                  }
                />
                {identity.data.diagnostics?.length ? (
                  <div className="grid gap-1 rounded-md border bg-secondary/30 p-2">
                    {identity.data.diagnostics.map((diagnostic, i) => (
                      <p key={i} className="text-[11px]">
                        <span className="font-mono">{diagnostic.code}</span>
                        {diagnostic.field ? ` (${diagnostic.field})` : ""}: {diagnostic.message}
                      </p>
                    ))}
                  </div>
                ) : null}
              </div>
            )}
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Server status</CardTitle>
            <CardDescription>Liveness probe plus the platform metadata the server reports.</CardDescription>
          </CardHeader>
          <CardContent className="flex flex-col gap-4">
            <div className="flex items-center gap-2 text-xs">
              <span className="w-14 shrink-0 text-muted-foreground">health</span>
              {health.isLoading ? (
                <Skeleton className="h-4 w-48" />
              ) : health.data?.ok ? (
                <>
                  <Badge status="completed">ok</Badge>
                  <span className="font-mono text-muted-foreground">version {health.data.version}</span>
                </>
              ) : (
                <>
                  <Badge status="failed">server offline</Badge>
                  <span className="text-failed">
                    {health.data && !health.data.ok
                      ? health.data.status === 0
                        ? "unreachable — check the base URL and that the server is running"
                        : `http ${health.data.status}`
                      : "probe failed"}
                  </span>
                </>
              )}
            </div>
            <Separator />
            <div className="grid gap-1.5">
              <p className="text-[10px] font-semibold uppercase tracking-widest text-muted-foreground/70">
                Models &amp; providers
              </p>
              <p className="text-xs text-muted-foreground">
                Provider connection, verification, and the verified model registry moved to{" "}
                <Link href="/models" className="text-primary underline underline-offset-2">
                  Models &amp; providers
                </Link>
                .
              </p>
            </div>
            <Separator />
            <MetaBlock
              label="Configured default model"
              head={["provider", "model"]}
              isLoading={models.isLoading}
              error={models.error}
              data={models.data}
              keyOf={(m) => `${m.provider}/${m.model}`}
              cell={(m) => [m.provider, m.model]}
            />
            <MetaBlock
              label="Tools"
              head={["name", "description"]}
              isLoading={tools.isLoading}
              error={tools.error}
              data={tools.data}
              keyOf={(t) => t.name}
              cell={(t) => [t.name, <span key={t.name} className="text-muted-foreground">{t.description}</span>]}
            />
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Appearance</CardTitle>
            <CardDescription>Dark-first studio theme, kept in this browser.</CardDescription>
          </CardHeader>
          <CardContent className="flex items-center gap-2">
            {/* mounted-gated: theme.resolvedTheme is undefined during SSR,
                and the variant (className) would differ between server and
                client render — the reported hydration mismatch. Both
                renders agree on "outline" until hydration completes. */}
            <Button
              size="sm"
              variant={mounted && theme.resolvedTheme === "dark" ? "default" : "outline"}
              onClick={() => theme.setTheme("dark")}
            >
              <Moon /> Dark
            </Button>
            <Button
              size="sm"
              variant={mounted && theme.resolvedTheme === "light" ? "default" : "outline"}
              onClick={() => theme.setTheme("light")}
            >
              <Sun /> Light
            </Button>
          </CardContent>
        </Card>
      </div>
    </div>
  );
}

/** One `label — value` row (mono for opaque server identifiers). */
function KeyValue({
  label,
  value,
  mono,
}: {
  label: string;
  value: React.ReactNode;
  mono?: boolean;
}) {
  return (
    <div className="flex items-center gap-2">
      <span className="w-14 shrink-0 text-muted-foreground">{label}</span>
      <span className={mono ? "font-mono text-muted-foreground" : undefined}>{value}</span>
    </div>
  );
}

/** Compact monospace metadata table with explicit loading / error / empty states. */function MetaBlock<T>({
  label,
  head,
  isLoading,
  error,
  data,
  keyOf,
  cell,
}: {
  label: string;
  head: string[];
  isLoading: boolean;
  error: unknown;
  data: T[] | undefined;
  keyOf: (row: T) => string;
  cell: (row: T) => React.ReactNode[];
}) {
  return (
    <div className="grid gap-1.5">
      <p className="text-[10px] font-semibold uppercase tracking-widest text-muted-foreground/70">{label}</p>
      {isLoading ? (
        <Skeleton className="h-14 w-full" />
      ) : error ? (
        <div className="flex items-center gap-2 text-xs">
          <Badge status="failed">could not load</Badge>
          <span className="text-failed">{error instanceof Error ? error.message : String(error)}</span>
        </div>
      ) : !data || data.length === 0 ? (
        <p className="text-xs text-muted-foreground">None reported.</p>
      ) : (
        <div className="overflow-hidden rounded-md border">
          <table className="w-full text-left font-mono text-xs">
            <thead>
              <tr className="border-b bg-secondary/40 text-[10px] uppercase tracking-wider text-muted-foreground">
                {head.map((h) => (
                  <th key={h} className="px-2 py-1 font-medium">
                    {h}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {data.map((row) => (
                <tr key={keyOf(row)} className="border-b last:border-0">
                  {cell(row).map((node, i) => (
                    <td key={i} className="px-2 py-1 align-top">
                      {node}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}
