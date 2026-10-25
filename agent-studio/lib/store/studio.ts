/**
 * Studio-wide client state: server connection (base URL, bearer token)
 * and theme. Persisted to localStorage — the token identifies the single
 * shared principal the AgentOS server defines (brief §15); it never
 * leaves the browser except to the configured server.
 */
"use client";

import { create } from "zustand";
import { persist } from "zustand/middleware";

export type Theme = "dark" | "light";

interface StudioState {
  baseUrl: string;
  token: string;
  theme: Theme;
  setConnection: (baseUrl: string, token: string) => void;
  setTheme: (theme: Theme) => void;
}

export const useStudioStore = create<StudioState>()(
  persist(
    (set) => ({
      baseUrl: "/api-server",
      token: "",
      theme: "dark",
      setConnection: (baseUrl, token) => set({ baseUrl, token }),
      setTheme: (theme) => set({ theme }),
    }),
    { name: "agent-studio" },
  ),
);
