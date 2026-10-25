import * as React from "react";
import { cva, type VariantProps } from "class-variance-authority";
import { cn } from "@/lib/utils";

/**
 * Semantic status badge: one visual language for task states, workflow
 * phases, gate verdicts and permissions across every screen.
 */
const badgeVariants = cva(
  "inline-flex items-center gap-1 rounded-sm border px-1.5 py-px text-[11px] font-medium leading-4 transition-colors",
  {
    variants: {
      status: {
        neutral: "border-border bg-secondary/60 text-muted-foreground",
        running: "border-running/30 bg-running/10 text-running",
        completed: "border-completed/30 bg-completed/10 text-completed",
        failed: "border-failed/30 bg-failed/10 text-failed",
        blocked: "border-blocked/30 bg-blocked/10 text-blocked",
        pending: "border-border bg-transparent text-muted-foreground",
        approval: "border-approval/30 bg-approval/10 text-approval",
        cancelled: "border-border bg-secondary/60 text-muted-foreground line-through decoration-1",
        outline: "border-border bg-transparent text-foreground",
      },
    },
    defaultVariants: { status: "neutral" },
  },
);

export type StatusTone = NonNullable<VariantProps<typeof badgeVariants>["status"]>;

/** Maps any wire status string to the badge tone set. */
export function statusTone(status: string): StatusTone {
  switch (status) {
    case "running":
    case "assigned":
    case "queued":
    case "execution":
    case "delivery":
    case "planning":
      return "running";
    case "completed":
    case "pass":
      return "completed";
    case "failed":
    case "fail":
      return "failed";
    case "blocked":
      return "blocked";
    case "cancelled":
      return "cancelled";
    case "approval_requested":
    case "asked":
      return "approval";
    default:
      return status === "ready" ? "pending" : "neutral";
  }
}

function Badge({ className, status, ...props }: React.HTMLAttributes<HTMLSpanElement> & VariantProps<typeof badgeVariants>) {
  return <span className={cn(badgeVariants({ status }), className)} {...props} />;
}

export { Badge, badgeVariants };
