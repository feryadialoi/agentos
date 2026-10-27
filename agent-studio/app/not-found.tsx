"use client";

import Link from "next/link";
import { Compass, LayoutList } from "lucide-react";
import { buttonVariants } from "@/components/ui/button";
import { cn } from "@/lib/utils";

/**
 * 404 with recovery actions (v0.12 §5): never a dead end — return to
 * Mission Control or browse workflows.
 */
export default function NotFound() {
  return (
    <div className="grid min-h-full place-items-center p-6">
      <div className="flex max-w-sm flex-col items-center gap-4 text-center">
        <div className="grid size-12 place-items-center rounded-full bg-secondary">
          <Compass className="size-6 text-muted-foreground" aria-hidden />
        </div>
        <div className="grid gap-1">
          <h1 className="text-lg font-semibold">This page does not exist</h1>
          <p className="text-sm text-muted-foreground">
            The link may be stale — a workflow or view it pointed at may have been removed.
          </p>
        </div>
        <div className="flex items-center gap-2">
          <Link href="/" className={cn(buttonVariants({ size: "sm" }))}>
            <Compass /> Mission Control
          </Link>
          <Link href="/workflows" className={cn(buttonVariants({ variant: "outline", size: "sm" }))}>
            <LayoutList /> View workflows
          </Link>
        </div>
      </div>
    </div>
  );
}
