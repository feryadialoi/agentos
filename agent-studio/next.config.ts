import type { NextConfig } from "next";

const agentOsTarget = process.env.AGENTOS_SERVER_URL ?? "http://127.0.0.1:4096";

const nextConfig: NextConfig = {
  // Dev resources (HMR, hydration bootstrap) are origin-checked in
  // Next 16; 127.0.0.1 is a common local hostname alongside localhost.
  allowedDevOrigins: ["127.0.0.1", "localhost"],
  // Allow a build alongside a running dev server (CI/verification).
  ...(process.env.NEXT_DIST_DIR ? { distDir: process.env.NEXT_DIST_DIR } : {}),
  async rewrites() {
    // The Studio proxies the AgentOS server same-origin: no CORS setup is
    // required for local operation, and SSE streams pass through. Point
    // AGENTOS_SERVER_URL at a remote server when needed.
    return [
      {
        source: "/api-server/:path*",
        destination: `${agentOsTarget}/:path*`,
      },
    ];
  },
};

export default nextConfig;
