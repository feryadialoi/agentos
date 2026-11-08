/**
 * Derivations over the workflow event log: task ownership, approval
 * state, agent conversations. Pure functions — unit-tested.
 */
import type { SequencedEvent, TaskState, WorkflowPhase, AgentMessage } from "@/lib/api/types";

export interface TaskRuntime {
  taskId: string;
  state: TaskState;
  assignedTo: string | null;
  transitions: { seq: number; from: TaskState; to: TaskState; reason: string }[];
  lastChangedSeq: number;
}

export interface PendingApproval {
  fingerprint: string;
  action: string;
  requestedSeq: number;
}

export interface ApprovalHistoryItem {
  fingerprint: string;
  approved: boolean;
  authority: string;
  /** Closed by a workflow cancel: neither approved nor rejected. */
  cancelled: boolean;
  seq: number;
}

/** Authority the engine records when a workflow cancel closes a parked approval. */
export const CANCELLED_AUTHORITY = "workflow-cancelled";

/**
 * Whether an approval_decided event is a cancel close. Prefers the event's
 * `cancelled` flag; events recorded before the flag existed fall back to the
 * engine's cancel authority.
 */
export function isCancelledDecision(event: { cancelled?: boolean; authority: string }): boolean {
  return event.cancelled ?? event.authority === CANCELLED_AUTHORITY;
}

/**
 * How one approval outcome reads in the UI: badge text, badge tone, who
 * decided (none for a cancel close), and the one-line event summary.
 */
export function approvalOutcome(item: { approved: boolean; cancelled: boolean; authority: string }): {
  label: string;
  tone: "completed" | "failed" | "neutral";
  by: string | null;
  text: string;
} {
  if (item.cancelled) {
    const label = "Closed: workflow cancelled";
    return { label, tone: "neutral", by: null, text: label };
  }
  const label = item.approved ? "approved" : "rejected";
  return {
    label,
    tone: item.approved ? "completed" : "failed",
    by: item.authority,
    text: `${label} by ${item.authority}`,
  };
}

export interface DerivedWorkflowState {
  phase: WorkflowPhase | null;
  phaseReason: string | null;
  tasks: Map<string, TaskRuntime>;
  messages: AgentMessage[];
  pendingApprovals: PendingApproval[];
  approvalHistory: ApprovalHistoryItem[];
  gateResults: { gate: string; verdict: string; round: number; evidence: unknown; seq: number }[];
  integrationOutcomes: { taskId: string; detail: string; seq: number }[];
  rework: { taskId: string; round: number; reason: string; seq: number }[];
  goal: string | null;
  terminal: { phase: WorkflowPhase; detail: string } | null;
}

export function deriveWorkflowState(events: SequencedEvent[]): DerivedWorkflowState {
  const state: DerivedWorkflowState = {
    phase: null,
    phaseReason: null,
    tasks: new Map(),
    messages: [],
    pendingApprovals: [],
    approvalHistory: [],
    gateResults: [],
    integrationOutcomes: [],
    rework: [],
    goal: null,
    terminal: null,
  };

  for (const { seq, event } of events) {
    switch (event.type) {
      case "workflow_started":
        state.goal = event.goal;
        break;
      case "workflow_phase_changed":
        state.phase = event.to;
        state.phaseReason = event.reason;
        break;
      case "workflow_terminal":
        state.terminal = { phase: event.phase, detail: event.detail };
        state.phase = event.phase;
        break;
      case "task_transition": {
        let runtime = state.tasks.get(event.task_id);
        if (!runtime) {
          runtime = {
            taskId: event.task_id,
            state: event.from,
            assignedTo: null,
            transitions: [],
            lastChangedSeq: seq,
          };
          state.tasks.set(event.task_id, runtime);
        }
        runtime.transitions.push({ seq, from: event.from, to: event.to, reason: event.reason });
        runtime.state = event.to;
        runtime.lastChangedSeq = seq;
        break;
      }
      case "task_assigned": {
        let runtime = state.tasks.get(event.task_id);
        if (!runtime) {
          runtime = {
            taskId: event.task_id,
            state: "assigned",
            assignedTo: null,
            transitions: [],
            lastChangedSeq: seq,
          };
          state.tasks.set(event.task_id, runtime);
        }
        runtime.assignedTo = event.agent;
        break;
      }
      case "message_recorded":
        state.messages.push(event.message);
        break;
      case "gate_evaluated":
        state.gateResults.push({
          gate: event.gate,
          verdict: event.verdict,
          round: event.round,
          evidence: event.evidence,
          seq,
        });
        break;
      case "integration_outcome":
        state.integrationOutcomes.push({ taskId: event.task_id, detail: event.detail, seq });
        break;
      case "rework_scheduled":
        state.rework.push({ taskId: event.task_id, round: event.round, reason: event.reason, seq });
        break;
      case "approval_requested":
        state.pendingApprovals.push({
          fingerprint: event.fingerprint,
          action: event.action,
          requestedSeq: seq,
        });
        break;
      case "approval_decided": {
        state.approvalHistory.push({
          fingerprint: event.fingerprint,
          approved: event.approved,
          authority: event.authority,
          cancelled: isCancelledDecision(event),
          seq,
        });
        state.pendingApprovals = state.pendingApprovals.filter(
          (p) => p.fingerprint !== event.fingerprint,
        );
        break;
      }
      default:
        break;
    }
  }

  return state;
}
