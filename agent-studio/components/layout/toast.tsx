"use client";

import * as React from "react";
import { create } from "zustand";
import { cn } from "@/lib/utils";
import { CheckCircle2, Info, XCircle } from "lucide-react";

type ToastKind = "success" | "error" | "info";

interface ToastItem {
  id: string;
  kind: ToastKind;
  title: string;
  description?: string;
}

interface ToastStore {
  toasts: ToastItem[];
  push: (toast: Omit<ToastItem, "id">) => void;
  dismiss: (id: string) => void;
}

const useToastStore = create<ToastStore>((set) => ({
  toasts: [],
  push: (toast) => {
    const id = crypto.randomUUID();
    set((state) => ({ toasts: [...state.toasts.slice(-4), { ...toast, id }] }));
    setTimeout(() => set((state) => ({ toasts: state.toasts.filter((t) => t.id !== id) })), 6000);
  },
  dismiss: (id) => set((state) => ({ toasts: state.toasts.filter((t) => t.id !== id) })),
}));

export function toast(kind: ToastKind, title: string, description?: string) {
  useToastStore.getState().push({ kind, title, description });
}

const icons: Record<ToastKind, React.ComponentType<{ className?: string }>> = {
  success: CheckCircle2,
  error: XCircle,
  info: Info,
};

const tones: Record<ToastKind, string> = {
  success: "text-completed",
  error: "text-failed",
  info: "text-running",
};

export function ToastViewport() {
  const { toasts, dismiss } = useToastStore();
  return (
    <div className="pointer-events-none fixed bottom-4 right-4 z-[100] flex w-80 flex-col gap-2" role="region" aria-label="Notifications">
      {toasts.map((t) => {
        const Icon = icons[t.kind];
        return (
          <button
            key={t.id}
            onClick={() => dismiss(t.id)}
            className={cn(
              "pointer-events-auto flex w-full items-start gap-2.5 rounded-lg border bg-popover p-3 text-left shadow-lg transition-opacity hover:opacity-90",
            )}
          >
            <Icon className={cn("mt-0.5 size-4 shrink-0", tones[t.kind])} />
            <span className="flex flex-col gap-0.5">
              <span className="text-xs font-medium">{t.title}</span>
              {t.description ? <span className="text-xs text-muted-foreground">{t.description}</span> : null}
            </span>
          </button>
        );
      })}
    </div>
  );
}
