/**
 * Typed HTTP client for the AgentOS server.
 *
 * - Base URL + bearer token resolve per request from the settings store
 *   (localStorage-persisted; credentials never leave the browser except
 *   to the configured AgentOS server).
 * - Errors normalize to ApiError with the server's `{error: {code, ...}}`
 *   shape when available.
 */
import { useStudioStore } from "@/lib/store/studio";

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly detail?: unknown;

  constructor(status: number, code: string, message: string, detail?: unknown) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
    this.detail = detail;
  }

  /** Permission-denied shorthand for UI state selection. */
  get isDenied(): boolean {
    return this.status === 401 || this.status === 403;
  }
}

interface RequestOptions {
  method?: "GET" | "POST" | "PUT" | "DELETE";
  body?: unknown;
  /** Raw response (no JSON parse) for SSE / non-JSON endpoints. */
  raw?: boolean;
  signal?: AbortSignal;
  idempotencyKey?: string;
}

interface ServerErrorBody {
  error?: { code?: string; message?: string } | string;
}

export function resolveUrl(path: string): string {
  const base = useStudioStore.getState().baseUrl.replace(/\/+$/, "");
  return `${base}${path}`;
}

export function authHeaders(): Record<string, string> {
  const token = useStudioStore.getState().token;
  const headers: Record<string, string> = {
    "x-request-id": crypto.randomUUID(),
  };
  if (token) headers.Authorization = `Bearer ${token}`;
  return headers;
}

export async function api<T>(path: string, options: RequestOptions = {}): Promise<T> {
  const { method = "GET", body, raw, signal, idempotencyKey } = options;
  const headers = authHeaders();
  if (body !== undefined) headers["Content-Type"] = "application/json";
  if (idempotencyKey) headers["Idempotency-Key"] = idempotencyKey;

  let response: Response;
  try {
    response = await fetch(resolveUrl(path), {
      method,
      headers,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal,
      cache: "no-store",
    });
  } catch (cause) {
    throw new ApiError(
      0,
      "network_error",
      cause instanceof Error ? `cannot reach the AgentOS server: ${cause.message}` : "network error",
    );
  }

  if (raw) return response as T;

  if (response.status === 204) return undefined as T;

  const text = await response.text();
  let parsed: unknown;
  try {
    parsed = text ? JSON.parse(text) : undefined;
  } catch {
    parsed = undefined;
  }

  if (!response.ok) {
    const body = parsed as ServerErrorBody | undefined;
    const code =
      typeof body?.error === "object" && body.error !== null
        ? (body.error.code ?? "error")
        : typeof body?.error === "string"
          ? body.error
          : `http_${response.status}`;
    const message =
      typeof body?.error === "object" && body.error !== null
        ? (body.error.message ?? response.statusText)
        : typeof body?.error === "string"
          ? body.error
          : response.statusText;
    throw new ApiError(response.status, code, message, parsed);
  }

  return parsed as T;
}
