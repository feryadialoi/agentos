"use client";

/**
 * Models & providers (v0.12): configure, verify, and manage model
 * providers and the verified model registry — without editing
 * agentos.jsonc. The backend stays the source of truth for credentials
 * (env references preferred; stored secrets never leave the server and
 * are never returned by reads — masked hints only).
 *
 * States are explicit: configured is not presented as ready. A provider
 * shows its verification status and its model-registry readiness
 * separately. Wizard drafts are in-memory only so secrets never touch
 * browser storage.
 */

import { useMemo, useState } from "react";
import {
  Check,
  CircleAlert,
  CircleCheck,
  CircleDashed,
  Plus,
  RefreshCw,
  ShieldCheck,
  Trash2,
} from "lucide-react";
import { PageHeader } from "@/components/layout/page-header";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input, Textarea } from "@/components/ui/input";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { EmptyState, Skeleton } from "@/components/ui/misc";
import { toast } from "@/components/layout/toast";
import {
  useModelRegistry,
  useProviders,
  useRemoveModel,
  useRemoveProvider,
  useUpsertModel,
  useUpsertProvider,
  useVerifyModel,
  useVerifyProvider,
} from "@/lib/api/hooks";
import { relativeTime } from "@/lib/utils";
import type { ModelEntry, ProviderInfo } from "@/lib/api/types";

const PROVIDER_KINDS = [
  {
    id: "openai",
    label: "OpenAI",
    description: "First-party OpenAI API. Credential: OPENAI_API_KEY by default.",
    needsBaseUrl: false,
  },
  {
    id: "anthropic",
    label: "Anthropic",
    description: "Anthropic Messages API. Credential: ANTHROPIC_API_KEY by default.",
    needsBaseUrl: false,
  },
  {
    id: "openai-compatible",
    label: "OpenAI-compatible gateway",
    description:
      "OpenRouter, Ollama, vLLM, LM Studio, LiteLLM, or any chat-completions endpoint. Requires a base URL.",
    needsBaseUrl: true,
  },
  {
    id: "claude-code",
    label: "Claude subscription",
    description:
      "Your own Claude plan, through the claude program signed in on the server. Answers only you; other people get a fallback model. No key needed.",
    needsBaseUrl: false,
    ownLogin: true,
  },
];

const PURPOSES = ["coding", "planning", "review", "low-cost"] as const;

/** Human labels for the verification statuses the server reports. */
const STATUS_LABELS: Record<string, { label: string; tone: "completed" | "failed" | "pending" | "approval" }> = {
  connected: { label: "connected", tone: "completed" },
  auth_failed: { label: "authentication failed", tone: "failed" },
  unreachable: { label: "endpoint unreachable", tone: "failed" },
  no_models: { label: "connected — no usable models", tone: "approval" },
  degraded: { label: "degraded", tone: "approval" },
};

export default function ModelsPage() {
  const providers = useProviders();
  const registry = useModelRegistry();
  const [wizardOpen, setWizardOpen] = useState(false);
  const [addModelFor, setAddModelFor] = useState<string | null>(null);

  const entriesByProvider = useMemo(() => {
    const map = new Map<string, ModelEntry[]>();
    for (const entry of registry.data?.models ?? []) {
      const list = map.get(entry.provider) ?? [];
      list.push(entry);
      map.set(entry.provider, list);
    }
    return map;
  }, [registry.data]);

  return (
    <div className="flex h-full flex-col">
      <PageHeader
        title="Models & providers"
        description="Configure provider connections, verify them, and manage the verified model registry the server routes against."
        actions={
          <Button size="sm" onClick={() => setWizardOpen(true)}>
            <Plus /> Add provider
          </Button>
        }
      >
        <p className="mt-1 text-xs text-muted-foreground">
          Credentials stay on the server — prefer environment-variable references; stored secrets are
          masked and never returned to the browser. Every change is audited server-side.
        </p>
      </PageHeader>

      <div className="flex flex-col gap-5 overflow-y-auto p-6">
        {providers.isPending ? (
          <div className="grid gap-3">
            <Skeleton className="h-28 w-full" />
            <Skeleton className="h-28 w-full" />
          </div>
        ) : providers.isError ? (
          <div className="flex flex-col items-start gap-3 rounded-lg border border-failed/40 bg-failed/5 p-4">
            <div className="grid gap-1">
              <p className="text-sm font-medium">Providers could not be loaded</p>
              <p className="text-xs text-muted-foreground">
                {providers.error instanceof Error ? providers.error.message : "The server request failed."}
              </p>
            </div>
            <Button size="sm" variant="outline" onClick={() => void providers.refetch()}>
              <RefreshCw /> Retry
            </Button>
          </div>
        ) : (providers.data ?? []).length === 0 ? (
          <EmptyState
            icon={ShieldCheck}
            title="No providers configured"
            description="Add a provider here, or configure one in agentos.jsonc (those appear automatically, owned by the file)."
            action={
              <Button size="sm" onClick={() => setWizardOpen(true)}>
                <Plus /> Add provider
              </Button>
            }
          />
        ) : (
          (providers.data ?? []).map((provider) => (
            <ProviderCard
              key={provider.name}
              provider={provider}
              entries={entriesByProvider.get(provider.name) ?? []}
              registryPending={registry.isPending}
              onAddModel={() => setAddModelFor(provider.name)}
            />
          ))
        )}
      </div>

      <ProviderWizard open={wizardOpen} onOpenChange={setWizardOpen} />
      <AddModelDialog provider={addModelFor} onClose={() => setAddModelFor(null)} />
    </div>
  );
}

// ------------------------------------------------------------------ provider card

function ProviderCard({
  provider,
  entries,
  registryPending,
  onAddModel,
}: {
  provider: ProviderInfo;
  entries: ModelEntry[];
  registryPending: boolean;
  onAddModel: () => void;
}) {
  const verify = useVerifyProvider();
  const remove = useRemoveProvider();
  const [verifyResult, setVerifyResult] = useState<{ status: string; detail?: string | null; models?: string[] | null } | null>(null);

  const status = verifyResult?.status ?? provider.verification?.status ?? null;
  const checkedAt = provider.verification?.checkedAtMs;
  const detail = verifyResult?.detail ?? provider.verification?.detail;
  const statusInfo = status ? STATUS_LABELS[status] : null;
  const enabledModels = entries.filter((e) => e.enabled).length;
  const verifiedModels = entries.filter((e) => e.verifyStatus === "verified").length;

  const runVerify = () =>
    verify.mutate(
      { name: provider.name },
      {
        onSuccess: (result) => {
          setVerifyResult(result);
          if (result.status === "connected") {
            toast(
              "success",
              `${provider.name} connected`,
              result.models
                ? `${result.models.length} models discovered`
                : result.model
                  ? `probe of ${result.model} succeeded`
                  : "verification passed",
            );
          } else {
            toast("error", `${provider.name}: ${STATUS_LABELS[result.status]?.label ?? result.status}`, result.detail ?? undefined);
          }
        },
        onError: (error) => toast("error", "Verification failed", error instanceof Error ? error.message : String(error)),
      },
    );

  return (
    <Card aria-label={`Provider ${provider.name}`}>
      <CardHeader className="pb-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2">
            <CardTitle className="font-mono text-[13px]">{provider.name}</CardTitle>
            <Badge status="pending">{provider.kind}</Badge>
            {provider.source === "config" ? (
              <Badge status="pending">from agentos.jsonc</Badge>
            ) : (
              !provider.enabled && <Badge status="failed">disabled</Badge>
            )}
            {statusInfo ? (
              <Badge status={statusInfo.tone}>{statusInfo.label}</Badge>
            ) : (
              <Badge status="pending">not verified</Badge>
            )}
            {!registryPending && (
              <Badge status={enabledModels > 0 ? "completed" : "pending"}>
                {registryReadinessLabel(enabledModels, verifiedModels)}
              </Badge>
            )}
          </div>
          <div className="flex shrink-0 items-center gap-2">
            <Button size="sm" variant="outline" onClick={runVerify} disabled={verify.isPending}>
              {verify.isPending ? <CircleDashed className="animate-spin" /> : <RefreshCw />}
              {verify.isPending ? "checking…" : "Verify"}
            </Button>
            <Button size="sm" variant="outline" onClick={onAddModel}>
              <Plus /> Model
            </Button>
            {provider.source === "registry" && (
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Remove ${provider.name}`}
                onClick={() => {
                  if (!window.confirm(`Remove provider ${provider.name}? Teams referencing it will fail model resolution.`)) return;
                  remove.mutate(provider.name, {
                    onSuccess: () => toast("success", "Provider removed", `${provider.name} is gone from the registry.`),
                    onError: (error) => toast("error", "Remove failed", error instanceof Error ? error.message : String(error)),
                  });
                }}
              >
                <Trash2 />
              </Button>
            )}
          </div>
        </div>
        <CardDescription className="flex flex-wrap items-center gap-x-3 gap-y-0.5 font-mono text-[11px]">
          {provider.baseUrl && <span>{provider.baseUrl}</span>}
          <span>
            credential:{" "}
            {provider.credential.source === "env"
              ? `env ${provider.credential.env}`
              : provider.credential.source === "stored"
                ? `stored (${provider.credential.hint ?? "masked"})`
                : "none set"}
          </span>
          {checkedAt && <span>checked {relativeTime(checkedAt)}</span>}
        </CardDescription>
      </CardHeader>
      <CardContent className="flex flex-col gap-2">
        {detail && (
          <p className="flex items-start gap-1.5 text-xs text-muted-foreground">
            <CircleAlert className="mt-0.5 size-3 shrink-0 text-approval" />
            {detail}
          </p>
        )}
        {verifyResult?.models && verifyResult.models.length > 0 && (
          <p className="text-xs text-muted-foreground">
            Discovery saw {verifyResult.models.length} models — enable the ones teams may use below
            (discovered models start disabled on purpose).
          </p>
        )}
        <ModelTable provider={provider.name} entries={entries} />
      </CardContent>
    </Card>
  );
}

function registryReadinessLabel(enabled: number, verified: number): string {
  if (enabled === 0) return "no usable models — team start will warn";
  if (verified === 0) return `${enabled} enabled, none probe-verified`;
  return `${enabled} enabled · ${verified} verified`;
}

// ------------------------------------------------------------------ model table

function ModelTable({ provider, entries }: { provider: string; entries: ModelEntry[] }) {
  const upsert = useUpsertModel();
  const remove = useRemoveModel();
  const verify = useVerifyModel();

  if (entries.length === 0) {
    return (
      <p className="rounded-md border border-dashed px-3 py-2 text-xs text-muted-foreground">
        No models in the registry for this provider yet. Verify to discover them, or add a model id
        manually — teams may only rely on enabled entries.
      </p>
    );
  }

  return (
    <div className="overflow-hidden rounded-md border">
      <table className="w-full text-left text-xs">
        <thead>
          <tr className="border-b bg-secondary/40 text-[10px] uppercase tracking-wider text-muted-foreground">
            <th className="px-2 py-1 font-medium">model</th>
            <th className="px-2 py-1 font-medium">alias</th>
            <th className="px-2 py-1 font-medium">status</th>
            <th className="px-2 py-1 font-medium">purposes</th>
            <th className="px-2 py-1 text-right font-medium">actions</th>
          </tr>
        </thead>
        <tbody>
          {entries.map((entry) => (
            <tr key={entry.model} className="border-b last:border-0">
              <td className="px-2 py-1.5 font-mono">
                {entry.model}
                {!entry.enabled && <span className="ml-2 text-[10px] text-failed">disabled</span>}
              </td>
              <td className="px-2 py-1.5 text-muted-foreground">{entry.alias ?? "—"}</td>
              <td className="px-2 py-1.5">
                {entry.verifyStatus === "verified" ? (
                  <span className="flex items-center gap-1 text-completed">
                    <CircleCheck className="size-3" /> verified
                  </span>
                ) : entry.verifyStatus === "discovered" ? (
                  <span className="flex items-center gap-1 text-muted-foreground">
                    <CircleDashed className="size-3" /> discovered
                  </span>
                ) : entry.verifyStatus === "failed" ? (
                  <span className="flex items-center gap-1 text-failed">
                    <CircleAlert className="size-3" /> failed
                  </span>
                ) : (
                  <span className="text-muted-foreground">not verified</span>
                )}
              </td>
              <td className="px-2 py-1.5">
                <span className="flex flex-wrap gap-1">
                  {PURPOSES.filter((p) => entry.purposes.includes(p)).map((p) => (
                    <span key={p} className="rounded bg-secondary px-1.5 py-0.5 text-[10px]">
                      {p}
                    </span>
                  ))}
                  {entry.purposes.length === 0 && <span className="text-muted-foreground">—</span>}
                </span>
              </td>
              <td className="px-2 py-1.5">
                <div className="flex justify-end gap-1.5">
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-label={`${entry.enabled ? "Disable" : "Enable"} ${entry.model}`}
                    disabled={upsert.isPending}
                    onClick={() =>
                      upsert.mutate(
                        {
                          provider,
                          model: entry.model,
                          enabled: !entry.enabled,
                          alias: entry.alias ?? null,
                          purposes: entry.purposes,
                          contextWindow: entry.contextWindow ?? null,
                        },
                        {
                          onSuccess: () =>
                            toast("success", entry.enabled ? "Model disabled" : "Model enabled", `${provider}/${entry.model}`),
                        },
                      )
                    }
                  >
                    {entry.enabled ? "Disable" : "Enable"}
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-label={`Verify ${entry.model} with a real request`}
                    disabled={verify.isPending}
                    onClick={() =>
                      verify.mutate(
                        { provider, model: entry.model },
                        {
                          onSuccess: (result) =>
                            toast(
                              result.verifyStatus === "verified" ? "success" : "error",
                              result.verifyStatus === "verified"
                                ? `${entry.model} verified`
                                : `${entry.model}: ${result.verifyStatus}`,
                              result.detail ?? undefined,
                            ),
                        },
                      )
                    }
                  >
                    {verify.isPending ? <CircleDashed className="animate-spin" /> : <ShieldCheck />}
                  </Button>
                  <Button
                    size="sm"
                    variant="ghost"
                    aria-label={`Remove ${entry.model}`}
                    onClick={() => remove.mutate({ provider, model: entry.model })}
                  >
                    <Trash2 />
                  </Button>
                </div>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

// ------------------------------------------------------------------ add-provider wizard

function ProviderWizard({ open, onOpenChange }: { open: boolean; onOpenChange: (open: boolean) => void }) {
  const upsert = useUpsertProvider();
  const [name, setName] = useState("");
  const [kind, setKind] = useState("openai-compatible");
  const [baseUrl, setBaseUrl] = useState("");
  const [credentialMode, setCredentialMode] = useState<"env" | "stored">("env");
  const [apiKeyEnv, setApiKeyEnv] = useState("");
  const [apiKey, setApiKey] = useState("");
  const [modelDiscovery, setModelDiscovery] = useState(true);
  const [headers, setHeaders] = useState("");

  const kindInfo = PROVIDER_KINDS.find((k) => k.id === kind) ?? PROVIDER_KINDS[2];
  const nameValid = /^[a-z0-9][a-z0-9-_]*$/i.test(name.trim());
  const baseUrlValid = !kindInfo.needsBaseUrl || /^https?:\/\//.test(baseUrl.trim());
  // This type has no endpoint of its own: the fields below stay hidden and unsent.
  const ownLogin = kindInfo.ownLogin === true;
  const headersValid = ownLogin || headers.trim() === "" || parseHeaders(headers) !== null;
  const canSubmit = nameValid && baseUrlValid && headersValid && !upsert.isPending;

  const reset = () => {
    setName("");
    setBaseUrl("");
    setApiKeyEnv("");
    setApiKey("");
    setHeaders("");
  };

  const submit = () => {
    upsert.mutate(
      {
        name: name.trim(),
        kind,
        baseUrl: (kindInfo.needsBaseUrl && baseUrl.trim()) || null,
        credential: ownLogin
          ? null
          : credentialMode === "env"
            ? apiKeyEnv.trim()
              ? { apiKeyEnv: apiKeyEnv.trim() }
              : null
            : apiKey.trim()
              ? { apiKey: apiKey.trim() }
              : null,
        capabilities: { modelDiscovery: ownLogin || modelDiscovery },
        headers: !ownLogin && headers.trim() ? (parseHeaders(headers) ?? undefined) : undefined,
      },
      {
        onSuccess: () => {
          toast("success", "Provider saved", `${name.trim()} is live for new workflows.`);
          reset();
          onOpenChange(false);
        },
        onError: (error) =>
          toast("error", "Provider not saved", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Add a model provider</DialogTitle>
          <DialogDescription>
            The server constructs and verifies the connection. The provider becomes available to new
            workflows immediately and survives restarts.
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          <fieldset className="grid gap-1">
            <legend className="text-xs font-medium">Type</legend>
            <div className="flex flex-col gap-1.5">
              {PROVIDER_KINDS.map((k) => (
                <label key={k.id} className="flex cursor-pointer items-start gap-2 rounded-md border p-2 text-xs has-checked:border-primary">
                  <input
                    type="radio"
                    name="provider-kind"
                    checked={kind === k.id}
                    onChange={() => setKind(k.id)}
                    className="mt-0.5"
                  />
                  <span>
                    <span className="font-medium">{k.label}</span>
                    <span className="block text-muted-foreground">{k.description}</span>
                  </span>
                </label>
              ))}
            </div>
          </fieldset>
          <label className="grid gap-1 text-xs">
            <span className="font-medium">Instance name</span>
            <Input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="openrouter, ollama-local, opencode…"
              className="font-mono text-xs"
              autoComplete="off"
            />
            {name.trim() !== "" && !nameValid && (
              <span className="text-failed">Letters, numbers, dashes — this name prefixes every model spec.</span>
            )}
          </label>
          {kindInfo.needsBaseUrl && (
            <label className="grid gap-1 text-xs">
              <span className="font-medium">Base URL</span>
              <Input
                value={baseUrl}
                onChange={(e) => setBaseUrl(e.target.value)}
                placeholder="https://openrouter.ai/api/v1"
                className="font-mono text-xs"
                autoComplete="off"
              />
              {!baseUrlValid && <span className="text-failed">Include the version path, e.g. https://…/api/v1</span>}
            </label>
          )}
          {!ownLogin && (<>
          <fieldset className="grid gap-1.5">
            <legend className="text-xs font-medium">Credential</legend>
            <div className="flex gap-1.5">
              <Button
                size="sm"
                type="button"
                variant={credentialMode === "env" ? "default" : "outline"}
                onClick={() => setCredentialMode("env")}
              >
                Env reference (recommended)
              </Button>
              <Button
                size="sm"
                type="button"
                variant={credentialMode === "stored" ? "default" : "outline"}
                onClick={() => setCredentialMode("stored")}
              >
                Key on the server
              </Button>
            </div>
            {credentialMode === "env" ? (
              <label className="grid gap-1 pt-1 text-xs text-muted-foreground">
                Environment variable name — set the value on the server process; the name is stored, never the secret.
                <Input
                  value={apiKeyEnv}
                  onChange={(e) => setApiKeyEnv(e.target.value)}
                  placeholder="OPENROUTER_API_KEY"
                  className="font-mono text-xs"
                  autoComplete="off"
                />
              </label>
            ) : (
              <label className="grid gap-1 pt-1 text-xs text-muted-foreground">
                Stored on the server only (masked in reads, never returned, never exported). Prefer the env reference for shared machines.
                <Input
                  value={apiKey}
                  onChange={(e) => setApiKey(e.target.value)}
                  type="password"
                  placeholder="sk-…"
                  className="font-mono text-xs"
                  autoComplete="off"
                />
              </label>
            )}
          </fieldset>
          <label className="flex items-center gap-2 text-xs">
            <input type="checkbox" checked={modelDiscovery} onChange={(e) => setModelDiscovery(e.target.checked)} />
            Endpoint can list models (discovery) — verification checks reachability + credential by listing them
          </label>
          <label className="grid gap-1 text-xs">
            <span className="font-medium">Extra headers (JSON, optional)</span>
            <Textarea
              value={headers}
              onChange={(e) => setHeaders(e.target.value)}
              placeholder={'{ "x-opencode-session": "studio" }'}
              className="min-h-16 font-mono text-xs"
              autoComplete="off"
            />
            {!headersValid && <span className="text-failed">Must be a JSON object of header name → value.</span>}
          </label>
          </>)}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            Cancel
          </Button>
          <Button disabled={!canSubmit} onClick={submit}>
            {upsert.isPending ? "Saving…" : "Save provider"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function parseHeaders(text: string): Record<string, string> | null {
  try {
    const parsed: unknown = JSON.parse(text);
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return null;
    const out: Record<string, string> = {};
    for (const [key, value] of Object.entries(parsed)) {
      if (typeof value !== "string") return null;
      out[key] = value;
    }
    return out;
  } catch {
    return null;
  }
}

// ------------------------------------------------------------------ add-model dialog

function AddModelDialog({ provider, onClose }: { provider: string | null; onClose: () => void }) {
  const upsert = useUpsertModel();
  const verify = useVerifyModel();
  const registry = useModelRegistry();
  const [model, setModel] = useState("");
  const [alias, setAlias] = useState("");
  const [purposes, setPurposes] = useState<string[]>([]);

  const known = provider
    ? (registry.data?.models ?? []).some((m) => m.provider === provider && m.model === model.trim())
    : false;

  const save = (thenVerify: boolean) => {
    if (!provider || model.trim() === "") return;
    upsert.mutate(
      { provider, model: model.trim(), enabled: true, alias: alias.trim() || null, purposes },
      {
        onSuccess: () => {
          if (thenVerify) {
            verify.mutate(
              { provider, model: model.trim() },
              {
                onSuccess: (result) =>
                  toast(
                    result.verifyStatus === "verified" ? "success" : "error",
                    result.verifyStatus === "verified"
                      ? `${model.trim()} verified`
                      : `${model.trim()}: ${result.verifyStatus}`,
                    result.detail ?? undefined,
                  ),
              },
            );
          }
          toast("success", "Model added", `${provider}/${model.trim()} is enabled.`);
          setModel("");
          setAlias("");
          setPurposes([]);
          onClose();
        },
        onError: (error) => toast("error", "Model not saved", error instanceof Error ? error.message : String(error)),
      },
    );
  };

  return (
    <Dialog open={provider !== null} onOpenChange={(open) => !open && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Add a model to {provider}</DialogTitle>
          <DialogDescription>
            Enable a model id teams may reference. Verify runs one tiny real request against it.
          </DialogDescription>
        </DialogHeader>
        <div className="grid gap-3">
          <label className="grid gap-1 text-xs">
            <span className="font-medium">Model id</span>
            <Input
              value={model}
              onChange={(e) => setModel(e.target.value)}
              placeholder="glm-5.3-flash, gpt-4o-mini, …"
              className="font-mono text-xs"
              autoComplete="off"
            />
            {known && (
              <span className="text-approval">Already in the registry — saving updates it.</span>
            )}
          </label>
          <label className="grid gap-1 text-xs">
            <span className="font-medium">Alias (optional)</span>
            <Input value={alias} onChange={(e) => setAlias(e.target.value)} placeholder="fast, reviewer…" className="text-xs" />
          </label>
          <fieldset className="grid gap-1 text-xs">
            <legend className="font-medium">Marked for</legend>
            <div className="flex flex-wrap gap-1.5 pt-1">
              {PURPOSES.map((p) => (
                <button
                  key={p}
                  type="button"
                  aria-pressed={purposes.includes(p)}
                  onClick={() =>
                    setPurposes((prev) => (prev.includes(p) ? prev.filter((x) => x !== p) : [...prev, p]))
                  }
                  className={`rounded-md border px-2 py-1 text-[11px] ${purposes.includes(p) ? "border-primary bg-primary/10 text-foreground" : "text-muted-foreground"}`}
                >
                  {p}
                </button>
              ))}
            </div>
          </fieldset>
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>
            Cancel
          </Button>
          <Button variant="outline" disabled={model.trim() === "" || upsert.isPending} onClick={() => save(false)}>
            <Check /> Save
          </Button>
          <Button disabled={model.trim() === "" || upsert.isPending} onClick={() => save(true)}>
            {upsert.isPending ? "Saving…" : (<><RefreshCw /> Save + verify</>)}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
