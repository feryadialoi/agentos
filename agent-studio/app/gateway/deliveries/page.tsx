"use client";

/**
 * Gateway delivery dashboard (v0.13, ADR 0038): the durable outbound
 * queue behind Discord notifications. Rows come straight from the
 * server's `gateway_outbox` table; dead rows can be retried (back to
 * pending, attempts reset) or deleted. Quiet hours show as `held` rows
 * that become `digested` once their digest is queued. An endpoint error renders an
 * error state with retry, never an empty queue; loading renders
 * skeletons, never an empty table.
 */

import { useState } from "react";
import { RefreshCw, RotateCcw, Send, Trash2 } from "lucide-react";
import {
  useDeleteGatewayDelivery,
  useGatewayDeliveries,
  useRetryGatewayDelivery,
} from "@/lib/api/hooks";
import { GatewayNav } from "@/components/gateway/gateway-nav";
import { PageHeader } from "@/components/layout/page-header";
import { Badge, type StatusTone } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { toast } from "@/components/layout/toast";
import {
  gatewayDeliveryStates,
  type GatewayDelivery,
  type GatewayDeliveryState,
} from "@/lib/api/types";

type Filter = GatewayDeliveryState | "all";

const STATE_TONE: Record<GatewayDeliveryState, StatusTone> = {
  pending: "pending",
  sending: "running",
  held: "blocked",
  delivered: "completed",
  digested: "neutral",
  dead: "failed",
};

const EMPTY_COPY: Record<Filter, string> = {
  all: "Attention cards, permission cards and MCP sign-in notices appear here once the gateway queues them.",
  pending: "Nothing is waiting to be sent.",
  sending: "Nothing is being sent right now.",
  held: "Nothing is held. During quiet hours, workflow completions and gate failures wait here for the digest.",
  delivered: "No delivered messages in the retention window.",
  digested: "No digested messages in the retention window.",
  dead: "No dead letters. Messages that exhaust their retries or are refused by Discord land here.",
};

function formatTime(ms: number | null | undefined): string {
  if (!ms) return "never";
  return new Date(ms).toLocaleString();
}

export default function GatewayDeliveriesPage() {
  const [filter, setFilter] = useState<Filter>("all");
  const deliveries = useGatewayDeliveries(filter);
  const counts = deliveries.data?.counts ?? {};
  const total = gatewayDeliveryStates.reduce((sum, state) => sum + (counts[state] ?? 0), 0);
  const items = deliveries.data?.items ?? [];

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Gateway deliveries"
        description="Durable outbound queue for Discord notifications: retries with backoff, dead letters kept for review."
        actions={
          deliveries.isPending ? (
            <Skeleton className="h-[18px] w-16" />
          ) : deliveries.isError ? (
            <Badge status="failed">could not load</Badge>
          ) : (
            <Badge status={(counts.dead ?? 0) > 0 ? "failed" : "neutral"}>
              {counts.dead ?? 0} dead
            </Badge>
          )
        }
      >
        <p className="mt-1 text-xs text-muted-foreground">
          Delivery is at least once: a crash between Discord accepting a message and the queue
          recording it can post that message twice.
        </p>
      </PageHeader>
      <GatewayNav current="deliveries" />

      <div className="flex flex-col gap-4 overflow-y-auto p-6">
        <Tabs value={filter} onValueChange={(value) => setFilter(value as Filter)}>
          <TabsList aria-label="Delivery state">
            <TabsTrigger value="all">
              All <Count loading={deliveries.isPending} value={total} />
            </TabsTrigger>
            {gatewayDeliveryStates.map((state) => (
              <TabsTrigger key={state} value={state}>
                {state} <Count loading={deliveries.isPending} value={counts[state] ?? 0} />
              </TabsTrigger>
            ))}
          </TabsList>
        </Tabs>

        {deliveries.isPending ? (
          <div className="grid gap-2" data-testid="deliveries-loading">
            <Skeleton className="h-8 w-full" />
            <Skeleton className="h-8 w-full" />
            <Skeleton className="h-8 w-full" />
          </div>
        ) : deliveries.isError ? (
          <div className="flex flex-col items-start gap-3 rounded-lg border border-failed/40 bg-failed/5 p-4">
            <div className="grid gap-1">
              <p className="text-sm font-medium">The delivery queue could not be loaded</p>
              <p className="text-xs text-muted-foreground">
                {deliveries.error instanceof Error
                  ? deliveries.error.message
                  : "The server request failed."}{" "}
                The queue is NOT empty because of this; it is a loading failure.
              </p>
            </div>
            <Button size="sm" variant="outline" onClick={() => void deliveries.refetch()}>
              <RefreshCw /> Retry
            </Button>
          </div>
        ) : items.length === 0 ? (
          <EmptyState icon={Send} title="No deliveries" description={EMPTY_COPY[filter]} />
        ) : (
          <DeliveryTable items={items} />
        )}
      </div>
    </div>
  );
}

function Count({ loading, value }: { loading: boolean; value: number }) {
  if (loading) return <Skeleton className="h-3 w-4" />;
  return <span className="font-mono text-[10px] text-muted-foreground">{value}</span>;
}

function DeliveryTable({ items }: { items: GatewayDelivery[] }) {
  return (
    <div className="overflow-x-auto rounded-md border">
      <table className="w-full text-left text-xs">
        <thead>
          <tr className="border-b bg-secondary/40 text-[10px] uppercase tracking-wider text-muted-foreground">
            <th className="px-2 py-1 font-medium">time</th>
            <th className="px-2 py-1 font-medium">kind</th>
            <th className="px-2 py-1 font-medium">state</th>
            <th className="px-2 py-1 font-medium">channel</th>
            <th className="px-2 py-1 font-medium">attempts</th>
            <th className="px-2 py-1 font-medium">next attempt</th>
            <th className="px-2 py-1 font-medium">last error</th>
            <th className="px-2 py-1 text-right font-medium">actions</th>
          </tr>
        </thead>
        <tbody>
          {items.map((row) => (
            <DeliveryRow key={row.id} row={row} />
          ))}
        </tbody>
      </table>
    </div>
  );
}

function DeliveryRow({ row }: { row: GatewayDelivery }) {
  const retry = useRetryGatewayDelivery();
  const remove = useDeleteGatewayDelivery();
  const busy = retry.isPending || remove.isPending;

  const onRetry = () =>
    retry.mutate(row.id, {
      onSuccess: () => toast("success", "Delivery queued again", `#${row.id} will be sent next`),
      onError: (error) =>
        toast("error", "Retry failed", error instanceof Error ? error.message : String(error)),
    });
  const onDelete = () =>
    remove.mutate(row.id, {
      onSuccess: () => toast("success", "Dead letter deleted", `#${row.id} removed`),
      onError: (error) =>
        toast("error", "Delete failed", error instanceof Error ? error.message : String(error)),
    });

  return (
    <tr className="border-b align-top last:border-0">
      <td className="whitespace-nowrap px-2 py-1.5 text-muted-foreground">{formatTime(row.createdMs)}</td>
      <td className="px-2 py-1.5">
        <span className="font-mono">{row.kind}</span>
        {row.summary ? (
          <p className="max-w-xs truncate text-[11px] text-muted-foreground" title={row.summary}>
            {row.summary}
          </p>
        ) : null}
      </td>
      <td className="px-2 py-1.5">
        <Badge status={STATE_TONE[row.state]}>{row.state}</Badge>
        {row.digestId != null ? (
          <p className="text-[11px] text-muted-foreground">in digest #{row.digestId}</p>
        ) : null}
      </td>
      <td className="px-2 py-1.5 font-mono">
        {row.threadId ? `${row.channelId} / ${row.threadId}` : row.channelId}
      </td>
      <td className="px-2 py-1.5 font-mono">{row.attempts}</td>
      <td className="whitespace-nowrap px-2 py-1.5 text-muted-foreground">
        {row.state === "pending" ? formatTime(row.nextAttemptMs) : "none"}
      </td>
      <td className="max-w-sm break-words px-2 py-1.5 font-mono text-[11px] text-failed">
        {row.lastError ?? ""}
      </td>
      <td className="px-2 py-1.5 text-right">
        {row.state === "dead" ? (
          <div className="flex justify-end gap-1.5">
            <Button size="sm" variant="outline" disabled={busy} onClick={onRetry}>
              <RotateCcw /> Retry
            </Button>
            <Button size="sm" variant="destructive" disabled={busy} onClick={onDelete}>
              <Trash2 /> Delete
            </Button>
          </div>
        ) : null}
      </td>
    </tr>
  );
}
