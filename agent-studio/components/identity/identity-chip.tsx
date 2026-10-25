"use client";

/**
 * Companion identity chip: the active agent-side persona as reported by
 * the server's read-only identity API (AgentOS identity subsystem; the
 * studio owns nothing about the identity besides presenting it).
 *
 * - While loading or on error, renders the neutral placeholder (generic
 *   glyph + "Assistant"), which keeps server and first client render
 *   identical (no hydration mismatch).
 * - The avatar comes from the server (`/api/v1/identity/avatar` through
 *   the configured base URL) with the identity's own alt text.
 */
import { Bot } from "lucide-react";
import { identitySchema, type Identity } from "@/lib/api/types";
import { resolveUrl } from "@/lib/api/client";
import { useIdentity } from "@/lib/api/hooks";

export function useActiveIdentity(): { data?: Identity; displayName: string } {
  const query = useIdentity();
  return { data: query.data, displayName: query.data?.displayName ?? "Assistant" };
}

export function IdentityChip({ className, nameClassName, iconClassName }: {
  className?: string;
  nameClassName?: string;
  iconClassName?: string;
}) {
  const { data, displayName } = useActiveIdentity();
  const avatarUrl = data ? resolveUrl(data.appearance.avatarUrl) : undefined;
  return (
    <span
      className={className}
      title={data ? `${data.name} — ${data.role}` : undefined}
    >
      {avatarUrl ? (
        // eslint-disable-next-line @next/next/no-img-element
        <img
          src={avatarUrl}
          alt={data?.appearance.altText ?? ""}
          className="size-5 shrink-0 rounded-sm object-cover"
        />
      ) : (
        <Bot className={iconClassName} aria-hidden />
      )}
      <span className={nameClassName}>{displayName}</span>
    </span>
  );
}
