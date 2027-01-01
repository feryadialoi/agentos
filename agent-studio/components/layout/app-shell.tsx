"use client";

import Link from "next/link";
import { usePathname } from "next/navigation";
import { useTheme } from "next-themes";
import {
  Activity,
  Bot,
  CheckCircle2,
  FileDiff,
  FlaskConical,
  GitBranch,
  Library,
  Monitor,
  Moon,
  Plug,
  PlugZap,
  Puzzle,
  Send,
  Sun,
  Workflow,
} from "lucide-react";
import { cn } from "@/lib/utils";
import { connectionLabel, useConnection } from "@/lib/api/health";
import { useMounted } from "@/lib/hooks/use-mounted";
import { Logo, TabIcon } from "@/components/brand/logo";
import { IdentityChip } from "@/components/identity/identity-chip";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";

/**
 * Persistent application shell: navigation sections mirror the operating
 * model — run (Mission Control, Teams, Workflows, Agents), control
 * (Approvals, Artifacts, Gateway), platform (Knowledge, Skills, MCP, Evaluations,
 * Settings).
 */
const NAV_SECTIONS: {
  label: string;
  items: { href: string; label: string; icon: React.ComponentType<{ className?: string }> }[];
}[] = [
  {
    label: "Operate",
    items: [
      { href: "/", label: "Mission Control", icon: Monitor },
      { href: "/teams", label: "Teams", icon: Bot },
      { href: "/workflows", label: "Workflows", icon: Workflow },
      { href: "/agents", label: "Agents", icon: Activity },
    ],
  },
  {
    label: "Control",
    items: [
      { href: "/approvals", label: "Approvals", icon: CheckCircle2 },
      { href: "/artifacts", label: "Artifacts", icon: FileDiff },
      { href: "/gateway", label: "Gateway", icon: Send },
    ],
  },
  {
    label: "Platform",
    items: [
      { href: "/knowledge", label: "Knowledge", icon: Library },
      { href: "/skills", label: "Skills", icon: Puzzle },
      { href: "/mcp", label: "MCP", icon: Plug },
      { href: "/models", label: "Models & providers", icon: PlugZap },
      { href: "/evaluations", label: "Evaluations", icon: FlaskConical },
      { href: "/settings", label: "Settings", icon: PlugZap },
    ],
  },
];

export function Sidebar() {
  const pathname = usePathname();
  const connection = useConnection();

  return (
    <aside className="flex h-full w-56 shrink-0 flex-col border-r bg-sidebar text-sidebar-foreground">
      <div className="flex h-12 items-center gap-2 border-b px-4">
        <TabIcon />
        <Logo className="size-5 shrink-0" />
        <Link href="/" className="text-[13px] font-semibold tracking-tight">
          AgentOS <span className="font-mono text-[11px] font-normal text-muted-foreground">/ studio</span>
        </Link>
      </div>

      <nav className="flex-1 overflow-y-auto p-2" aria-label="Primary">
        {NAV_SECTIONS.map((section) => (
          <div key={section.label} className="mb-4">
            <p className="px-2 pb-1 text-[10px] font-semibold uppercase tracking-widest text-muted-foreground/70">
              {section.label}
            </p>
            <ul className="flex flex-col gap-0.5">
              {section.items.map((item) => {
                const active =
                  item.href === "/" ? pathname === "/" : pathname.startsWith(item.href);
                return (
                  <li key={item.href}>
                    <Link
                      href={item.href}
                      aria-current={active ? "page" : undefined}
                      className={cn(
                        "flex items-center gap-2.5 rounded-md px-2 py-1.5 text-[13px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground",
                        active && "bg-accent font-medium text-foreground",
                      )}
                    >
                      <item.icon className={cn("size-4", active && "text-primary")} />
                      {item.label}
                    </Link>
                  </li>
                );
              })}
            </ul>
          </div>
        ))}
      </nav>

      <div className="border-t p-3">
        <div className="flex items-center justify-between">
          <div className="flex items-center gap-2">
            <span
              aria-hidden
              className={cn(
                "size-2 rounded-full",
                connection.state === "connected" || connection.state === "refreshing"
                  ? "bg-completed"
                  : connection.state === "checking"
                    ? "bg-muted-foreground/40 animate-pulse"
                    : "bg-failed",
              )}
            />
            <span className="text-[11px] text-muted-foreground">
              {connection.state === "offline"
                ? "server offline"
                : connection.state === "checking"
                  ? "checking server…"
                  : `server ${connection.version ?? ""}`.trimEnd()}
            </span>
          </div>
          <GitBranch className="size-3 text-muted-foreground/50" />
        </div>
      </div>
    </aside>
  );
}

export function Topbar() {
  const theme = useTheme();
  const connection = useConnection();
  const mounted = useMounted();

  return (
    <header className="flex h-12 shrink-0 items-center justify-between border-b bg-topbar px-4">
      <div className="flex items-center gap-2 text-xs text-muted-foreground">
        <IdentityChip
          className="flex items-center gap-1.5"
          nameClassName="font-mono text-foreground"
          iconClassName="size-4 text-primary"
        />
        <span className="font-mono">AgentOS</span>
        <Badge
          status={
            connection.state === "connected" || connection.state === "refreshing"
              ? "completed"
              : connection.state === "checking"
                ? "pending"
                : "failed"
          }
        >
          {connectionLabel[connection.state]}
        </Badge>
      </div>

      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button variant="ghost" size="icon-sm" aria-label="Appearance">
            {/* Server and first client render must agree: before mount
                both render the neutral moon (theme.resolvedTheme is
                undefined during SSR). */}
            {mounted && theme.resolvedTheme === "light" ? (
              <Sun className="size-4" />
            ) : (
              <Moon className="size-4" />
            )}
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuLabel className="text-xs">Theme</DropdownMenuLabel>
          <DropdownMenuSeparator />
          <DropdownMenuItem onClick={() => theme.setTheme("dark")}>Dark</DropdownMenuItem>
          <DropdownMenuItem onClick={() => theme.setTheme("light")}>Light</DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </header>
  );
}
