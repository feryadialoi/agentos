"use client";

/**
 * Gateway overview (v0.13): a READ-ONLY view of the effective Discord
 * gateway settings (secrets only as configured or not), live health,
 * access rules, notification routing, a test message sent through the
 * outbox, and the gateway audit trail. Settings are edited in
 * agentos.jsonc, never here. Every section that fails to load renders an
 * error with retry, never an empty state.
 */

import { useState } from "react";
import Link from "next/link";
import { RefreshCw, Send } from "lucide-react";
import {
  useGatewayAudit,
  useGatewayHealth,
  useGatewaySettings,
  useSendGatewayTestMessage,
} from "@/lib/api/hooks";
import { GatewayNav } from "@/components/gateway/gateway-nav";
import { PageHeader } from "@/components/layout/page-header";
import { toast } from "@/components/layout/toast";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Textarea } from "@/components/ui/input";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import {
  gatewayDeliveryStates,
  type AuditRow,
  type GatewayHealth,
  type GatewaySettings,
} from "@/lib/api/types";

const TEST_MESSAGE_MAX = 500;

type Configured<T> = Extract<T, { configured: true }>;

function formatTime(ms: number | null | undefined): string {
  if (!ms) return "never";
  return new Date(ms).toLocaleString();
}

function formatAge(ms: number | null | undefined): string {
  if (ms == null) return "never";
  if (ms < 1000) return "just now";
  const seconds = Math.round(ms / 1000);
  return seconds < 120 ? `${seconds}s ago` : `${Math.round(seconds / 60)}m ago`;
}

function errorText(error: unknown): string {
  return error instanceof Error ? error.message : "The server request failed.";
}

export default function GatewayPage() {
  const settings = useGatewaySettings();
  const notConfigured = settings.data?.configured === false;

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Gateway"
        description="Discord message gateway: effective settings, live health and the gateway audit trail."
        actions={
          settings.isPending ? (
            <Skeleton className="h-[18px] w-16" />
          ) : settings.isError ? (
            <Badge status="failed">could not load</Badge>
          ) : notConfigured ? (
            <Badge status="neutral">not configured</Badge>
          ) : (
            <Badge status="completed">configured</Badge>
          )
        }
      >
        <p className="mt-1 text-xs text-muted-foreground">
          Read-only. Settings are edited in <span className="font-mono">agentos.jsonc</span>{" "}
          (<span className="font-mono">server.gateway.discord</span>) and take effect on restart.
        </p>
      </PageHeader>
      <GatewayNav current="overview" />

      <div className="flex flex-col gap-4 overflow-y-auto p-6">
        {settings.isPending ? (
          <div className="grid gap-3" data-testid="gateway-loading">
            <Skeleton className="h-24 w-full" />
            <Skeleton className="h-24 w-full" />
          </div>
        ) : settings.isError ? (
          <LoadError
            title="The gateway settings could not be loaded"
            error={settings.error}
            onRetry={() => void settings.refetch()}
          />
        ) : settings.data.configured === false ? (
          <EmptyState
            icon={Send}
            title="Gateway not configured"
            description="Add a server.gateway.discord section to agentos.jsonc and restart the server to connect Discord."
          />
        ) : (
          <ConfiguredView settings={settings.data} />
        )}
      </div>
    </div>
  );
}

function ConfiguredView({ settings }: { settings: Configured<GatewaySettings> }) {
  return (
    <>
      <div className="grid gap-4 lg:grid-cols-2">
        <InstallSection settings={settings} />
        <HealthSection />
      </div>
      <AccessSection settings={settings} />
      <NotificationsSection settings={settings} />
      <TestMessageSection notifyChannel={settings.notifications.notifyChannel} />
      <AuditSection />
    </>
  );
}

function LoadError({
  title,
  error,
  onRetry,
}: {
  title: string;
  error: unknown;
  onRetry: () => void;
}) {
  return (
    <div className="flex flex-col items-start gap-3 rounded-lg border border-failed/40 bg-failed/5 p-4">
      <div className="grid gap-1">
        <p className="text-sm font-medium">{title}</p>
        <p className="text-xs text-muted-foreground">{errorText(error)}</p>
      </div>
      <Button size="sm" variant="outline" onClick={onRetry}>
        <RefreshCw /> Retry
      </Button>
    </div>
  );
}

function Row({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="flex items-baseline justify-between gap-4 border-b py-1.5 text-xs last:border-0">
      <span className="text-muted-foreground">{label}</span>
      <span className="text-right">{children}</span>
    </div>
  );
}

function Mono({ value }: { value: string | null | undefined }) {
  return value ? (
    <span className="font-mono">{value}</span>
  ) : (
    <span className="text-muted-foreground">not set</span>
  );
}

function List({ values, empty }: { values: string[]; empty: string }) {
  if (values.length === 0) return <span className="text-muted-foreground">{empty}</span>;
  return <span className="font-mono">{values.join(", ")}</span>;
}

function ConfiguredBadge({ value }: { value: boolean }) {
  return <Badge status={value ? "completed" : "neutral"}>{value ? "configured" : "not configured"}</Badge>;
}

function InstallSection({ settings }: { settings: Configured<GatewaySettings> }) {
  const { install } = settings;
  return (
    <Card>
      <CardHeader>
        <CardTitle>Install</CardTitle>
        <CardDescription>Discord application and transport. Secret values are never shown.</CardDescription>
      </CardHeader>
      <CardContent>
        <Row label="Application id">
          <Mono value={install.applicationId} />
        </Row>
        <Row label="Transport">
          <span className="font-mono">{install.transport}</span>
        </Row>
        <Row label="Bot token">
          <ConfiguredBadge value={install.botToken.configured} />
        </Row>
        <Row label="Interaction public key">
          <ConfiguredBadge value={install.publicKey.configured} />
        </Row>
        <Row label="Studio base URL">
          <Mono value={install.studioBaseUrl} />
        </Row>
      </CardContent>
    </Card>
  );
}

function HealthSection() {
  const health = useGatewayHealth();
  return (
    <Card>
      <CardHeader>
        <CardTitle>Health</CardTitle>
        <CardDescription>Live; refreshes every 10 seconds.</CardDescription>
      </CardHeader>
      <CardContent>
        {health.isPending ? (
          <div className="grid gap-2" data-testid="health-loading">
            <Skeleton className="h-5 w-full" />
            <Skeleton className="h-5 w-full" />
          </div>
        ) : health.isError ? (
          <LoadError
            title="Health could not be loaded"
            error={health.error}
            onRetry={() => void health.refetch()}
          />
        ) : health.data.configured === false ? (
          <p className="text-xs text-muted-foreground">The gateway is not configured.</p>
        ) : (
          <HealthRows health={health.data} />
        )}
      </CardContent>
    </Card>
  );
}

function HealthRows({ health }: { health: Configured<GatewayHealth> }) {
  const socket = health.websocket;
  const counts = health.outbox.counts;
  return (
    <>
      <Row label="Transport">
        {socket ? (
          !socket.started ? (
            <Badge status="failed">not started (no bot token)</Badge>
          ) : socket.connected ? (
            <Badge status="completed">websocket connected</Badge>
          ) : (
            <Badge status="failed">websocket disconnected</Badge>
          )
        ) : (
          <span className="text-muted-foreground">interactions endpoint (no socket)</span>
        )}
      </Row>
      {socket ? (
        <>
          <Row label="Last heartbeat ack">{formatAge(socket.lastHeartbeatAckAgeMs)}</Row>
          <Row label="Last READY">{formatTime(socket.lastReadyMs)}</Row>
          <Row label="Last RESUME">{formatTime(socket.lastResumedMs)}</Row>
          <Row label="Reconnects">
            <span className="font-mono">{socket.reconnects}</span>
          </Row>
        </>
      ) : null}
      <Row label="Command sync">
        {health.commandSync.length === 0 ? (
          <span className="text-muted-foreground">not run</span>
        ) : (
          <span className="flex flex-col items-end gap-0.5">
            {health.commandSync.map((sync) => (
              <span key={sync.guild}>
                <span className="font-mono">{sync.guild}</span>{" "}
                <Badge status={sync.state === "failed" ? "failed" : "completed"}>{sync.state}</Badge>
              </span>
            ))}
          </span>
        )}
      </Row>
      <Row label="Notifier">
        {!health.notifier.notifyChannelConfigured ? (
          <span className="text-muted-foreground">off (no notify channel)</span>
        ) : health.notifier.running ? (
          <Badge status="completed">running</Badge>
        ) : (
          <Badge status="failed">not running</Badge>
        )}
      </Row>
      <Row label="Outbox">
        <span className="font-mono">
          {gatewayDeliveryStates.map((state) => `${state} ${counts[state] ?? 0}`).join(" / ")}
        </span>
      </Row>
    </>
  );
}

function AccessSection({ settings }: { settings: Configured<GatewaySettings> }) {
  const { access } = settings;
  return (
    <Card>
      <CardHeader>
        <CardTitle>Access</CardTitle>
        <CardDescription>Where the bot listens and which Discord users act as which AgentOS principal.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-3">
        <div>
          <Row label="Guild allowlist">
            <List values={access.guildAllowlist} empty="none" />
          </Row>
          <Row label="Channel allowlist">
            <List values={access.channelAllowlist} empty="none" />
          </Row>
          <Row label="Chat channels">
            <List values={access.chatChannels} empty="none" />
          </Row>
          <Row label="Busy input mode">
            <span className="font-mono">{access.busyInputMode}</span>
          </Row>
        </div>
        {access.userBindings.length === 0 ? (
          <p className="text-xs text-muted-foreground">
            No user bindings: Discord users cannot run commands that need a principal.
          </p>
        ) : (
          <div className="overflow-x-auto rounded-md border">
            <table className="w-full text-left text-xs">
              <thead>
                <tr className="border-b bg-secondary/40 text-[10px] uppercase tracking-wider text-muted-foreground">
                  <th className="px-2 py-1 font-medium">installation</th>
                  <th className="px-2 py-1 font-medium">external user</th>
                  <th className="px-2 py-1 font-medium">principal</th>
                </tr>
              </thead>
              <tbody>
                {access.userBindings.map((binding) => (
                  <tr
                    key={`${binding.installationId ?? "-"}:${binding.externalUserId}`}
                    className="border-b last:border-0"
                  >
                    <td className="px-2 py-1.5 font-mono">{binding.installationId ?? "any"}</td>
                    <td className="px-2 py-1.5 font-mono">{binding.externalUserId}</td>
                    <td className="px-2 py-1.5 font-mono">{binding.principal}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </CardContent>
    </Card>
  );
}

function NotificationsSection({ settings }: { settings: Configured<GatewaySettings> }) {
  const { notifications } = settings;
  const quiet = notifications.quietHours;
  return (
    <Card>
      <CardHeader>
        <CardTitle>Notifications</CardTitle>
        <CardDescription>Workflow events posted to the notify channel, and what quiet hours do with each.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-3">
        <div>
          <Row label="Notify channel">
            <Mono value={notifications.notifyChannel} />
          </Row>
          <Row label="Quiet hours">
            {quiet ? (
              <span className="flex items-center justify-end gap-2">
                <span className="font-mono">{quiet.description}</span>
                <Badge status={quiet.openNow ? "blocked" : "neutral"}>
                  {quiet.openNow ? "open now" : "closed"}
                </Badge>
              </span>
            ) : (
              <span className="text-muted-foreground">off</span>
            )}
          </Row>
        </div>
        <div className="overflow-x-auto rounded-md border">
          <table className="w-full text-left text-xs">
            <thead>
              <tr className="border-b bg-secondary/40 text-[10px] uppercase tracking-wider text-muted-foreground">
                <th className="px-2 py-1 font-medium">event</th>
                <th className="px-2 py-1 font-medium">severity</th>
                <th className="px-2 py-1 font-medium">during quiet hours</th>
              </tr>
            </thead>
            <tbody>
              {notifications.subscriptions.map((subscription) => (
                <tr key={subscription.event} className="border-b last:border-0">
                  <td className="px-2 py-1.5">{subscription.label}</td>
                  <td className="px-2 py-1.5 font-mono">{subscription.severity}</td>
                  <td className="px-2 py-1.5">
                    {subscription.quietHours === "held" ? "held for the digest" : "sent immediately"}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        {notifications.notifyChannel ? null : (
          <p className="text-xs text-muted-foreground">
            No notify channel is configured, so none of these events are posted.
          </p>
        )}
      </CardContent>
    </Card>
  );
}

function TestMessageSection({ notifyChannel }: { notifyChannel: string | null }) {
  const [text, setText] = useState("");
  const [lastId, setLastId] = useState<number | null>(null);
  const send = useSendGatewayTestMessage();
  const tooLong = text.length > TEST_MESSAGE_MAX;

  const onSend = () =>
    send.mutate(text, {
      onSuccess: (queued) => {
        setLastId(queued.id);
        toast(
          "success",
          "Test message queued",
          `Delivery #${queued.id} to ${queued.channelId}; track it under Gateway > Deliveries.`,
        );
      },
      onError: (error) => toast("error", "Test message failed", errorText(error)),
    });

  return (
    <Card>
      <CardHeader>
        <CardTitle>Test message</CardTitle>
        <CardDescription>
          Sends a plain information message to the notify channel through the outbox, and records it in
          the audit trail.
        </CardDescription>
      </CardHeader>
      <CardContent className="grid gap-2">
        {notifyChannel ? null : (
          <p className="text-xs text-failed">No notify channel is configured; the server will refuse the send.</p>
        )}
        <Textarea
          aria-label="Test message text"
          placeholder="Optional text (a default line is sent when empty)"
          value={text}
          onChange={(event) => setText(event.target.value)}
        />
        <div className="flex items-center justify-between gap-2">
          <span className={tooLong ? "text-xs text-failed" : "text-xs text-muted-foreground"}>
            {text.length} / {TEST_MESSAGE_MAX}
          </span>
          <Button size="sm" disabled={send.isPending || tooLong} onClick={onSend}>
            <Send /> Send
          </Button>
        </div>
        {lastId != null ? (
          <p className="text-xs text-muted-foreground">
            Delivery #{lastId} queued.{" "}
            <Link href="/gateway/deliveries" className="text-primary underline-offset-2 hover:underline">
              View in Deliveries
            </Link>
          </p>
        ) : null}
      </CardContent>
    </Card>
  );
}

function AuditSection() {
  const audit = useGatewayAudit();
  const rows = audit.data?.pages.flatMap((page) => page.items) ?? [];
  return (
    <Card>
      <CardHeader>
        <CardTitle>Audit</CardTitle>
        <CardDescription>Recent gateway audit records, newest first.</CardDescription>
      </CardHeader>
      <CardContent className="grid gap-2">
        {audit.isPending ? (
          <div className="grid gap-2" data-testid="audit-loading">
            <Skeleton className="h-6 w-full" />
            <Skeleton className="h-6 w-full" />
          </div>
        ) : audit.isError && rows.length === 0 ? (
          <LoadError
            title="The gateway audit trail could not be loaded"
            error={audit.error}
            onRetry={() => void audit.refetch()}
          />
        ) : rows.length === 0 ? (
          <p className="text-xs text-muted-foreground">No gateway audit records yet.</p>
        ) : (
          <>
            <AuditTable rows={rows} />
            {audit.isFetchNextPageError ? (
              <p className="text-xs text-failed">Loading more failed: {errorText(audit.error)}</p>
            ) : null}
            {audit.hasNextPage ? (
              <Button
                size="sm"
                variant="outline"
                className="self-start"
                disabled={audit.isFetchingNextPage}
                onClick={() => void audit.fetchNextPage()}
              >
                Load more
              </Button>
            ) : null}
          </>
        )}
      </CardContent>
    </Card>
  );
}

function detailText(row: AuditRow): string {
  if (!row.detail) return "";
  return Object.entries(row.detail)
    .filter(([, value]) => value !== null && value !== undefined && value !== "")
    .map(([key, value]) => `${key}=${typeof value === "string" ? value : JSON.stringify(value)}`)
    .join(" ");
}

function AuditTable({ rows }: { rows: AuditRow[] }) {
  return (
    <div className="overflow-x-auto rounded-md border">
      <table className="w-full text-left text-xs">
        <thead>
          <tr className="border-b bg-secondary/40 text-[10px] uppercase tracking-wider text-muted-foreground">
            <th className="px-2 py-1 font-medium">time</th>
            <th className="px-2 py-1 font-medium">actor</th>
            <th className="px-2 py-1 font-medium">action</th>
            <th className="px-2 py-1 font-medium">detail</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.id} className="border-b align-top last:border-0">
              <td className="whitespace-nowrap px-2 py-1.5 text-muted-foreground">{formatTime(row.tsMs)}</td>
              <td className="px-2 py-1.5 font-mono">{row.actor}</td>
              <td className="px-2 py-1.5 font-mono">{row.action}</td>
              <td className="max-w-md break-words px-2 py-1.5 font-mono text-[11px] text-muted-foreground">
                {detailText(row)}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}
