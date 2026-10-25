import { STATE } from "./global-setup";

export default function globalTeardown() {
  STATE.studio?.kill("SIGTERM");
  STATE.agentOs?.kill("SIGTERM");
}
