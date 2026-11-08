import { describe, expect, it } from "vitest";
import { approvalOutcome, deriveWorkflowState } from "@/lib/events/derive";
import { sequencedEventSchema, type SequencedEvent } from "@/lib/api/types";

function ev(seq: number, event: Record<string, unknown>): SequencedEvent {
  return { seq, event: event as SequencedEvent["event"] };
}

const wf = "wf-1";

describe("deriveWorkflowState", () => {
  it("derives task runtime with transitions and assignment", () => {
    const state = deriveWorkflowState([
      ev(1, { type: "workflow_started", workflow_id: wf, goal: "ship it" }),
      ev(2, {
        type: "task_transition",
        workflow_id: wf,
        task_id: "t1",
        from: "pending",
        to: "ready",
        reason: "deps satisfied",
      }),
      ev(4, {
        type: "task_assigned",
        workflow_id: wf,
        task_id: "t1",
        agent: "dev",
        role: "developer",
      }),
      ev(6, {
        type: "task_transition",
        workflow_id: wf,
        task_id: "t1",
        from: "ready",
        to: "running",
        reason: "agent started",
      }),
      ev(9, {
        type: "task_transition",
        workflow_id: wf,
        task_id: "t1",
        from: "running",
        to: "completed",
        reason: "completed",
      }),
    ]);

    expect(state.goal).toBe("ship it");
    const t1 = state.tasks.get("t1");
    expect(t1).toBeDefined();
    expect(t1!.state).toBe("completed");
    expect(t1!.assignedTo).toBe("dev");
    expect(t1!.transitions).toHaveLength(3);
    // Transition reasons preserved for the inspector audit trail.
    expect(t1!.transitions[0].reason).toBe("deps satisfied");
  });

  it("matches approval requests to decisions by fingerprint (at-least-once delivery)", () => {
    const fingerprint = "abc123";
    const state = deriveWorkflowState([
      ev(1, {
        type: "approval_requested",
        workflow_id: wf,
        fingerprint,
        action: "deliver to main: deadbeef",
      }),
      // Duplicate delivery of the same seq must not double-count.
      ev(1, {
        type: "approval_requested",
        workflow_id: wf,
        fingerprint,
        action: "deliver to main: deadbeef",
      }),
      ev(2, {
        type: "approval_decided",
        workflow_id: wf,
        fingerprint,
        approved: true,
        authority: "operator-over-http",
      }),
    ]);
    expect(state.pendingApprovals).toHaveLength(0);
    expect(state.approvalHistory).toHaveLength(1);
    expect(state.approvalHistory[0].approved).toBe(true);
  });

  it("keeps approvals pending when only requested", () => {
    const state = deriveWorkflowState([
      ev(1, {
        type: "approval_requested",
        workflow_id: wf,
        fingerprint: "fp",
        action: "external side effect",
      }),
    ]);
    expect(state.pendingApprovals).toHaveLength(1);
    expect(state.pendingApprovals[0].action).toBe("external side effect");
  });

  it("records messages, gates, integration outcomes and rework", () => {
    const state = deriveWorkflowState([
      ev(2, {
        type: "message_recorded",
        workflow_id: wf,
        message: {
          id: "m1",
          workflowId: wf,
          kind: "artifact_handoff",
          from: "dev",
          to: "integrator",
          taskId: "t1",
          correlationId: "t1",
          createdAtMs: 1,
          payload: { type: "artifact", files_touched: ["a.rs"], summary: "done" },
        },
      }),
      ev(3, {
        type: "gate_evaluated",
        workflow_id: wf,
        gate: "tests",
        verdict: "pass",
        round: 1,
        evidence: { exitCode: 0 },
      }),
      ev(5, {
        type: "integration_outcome",
        workflow_id: wf,
        task_id: "t1",
        detail: "merged 1234",
      }),
      ev(7, {
        type: "rework_scheduled",
        workflow_id: wf,
        task_id: "t2",
        round: 1,
        reason: "review findings",
      }),
    ]);
    expect(state.messages).toHaveLength(1);
    expect(state.messages[0].from).toBe("dev");
    expect(state.gateResults[0].verdict).toBe("pass");
    expect(state.integrationOutcomes[0].detail).toContain("merged");
    expect(state.rework[0].taskId).toBe("t2");
  });

  it("treats workflow_terminal as authoritative phase", () => {
    const state = deriveWorkflowState([
      ev(1, {
        type: "workflow_phase_changed",
        workflow_id: wf,
        from: "execution",
        to: "delivery",
        reason: "gates passed",
      }),
      ev(2, {
        type: "workflow_terminal",
        workflow_id: wf,
        phase: "completed",
        detail: "delivered",
      }),
    ]);
    expect(state.phase).toBe("completed");
    expect(state.terminal).toEqual({ phase: "completed", detail: "delivered" });
  });

  it("handles out-of-order seq delivery (live tail after replay merge)", () => {
    const state = deriveWorkflowState([
      ev(9, {
        type: "task_transition",
        workflow_id: wf,
        task_id: "t1",
        from: "running",
        to: "completed",
        reason: "completed",
      }),
      ev(4, {
        type: "task_transition",
        workflow_id: wf,
        task_id: "t1",
        from: "ready",
        to: "running",
        reason: "agent started",
      }),
    ]);
    // Last write wins per delivery order; ordering is the feed's job.
    expect(state.tasks.get("t1")!.state).toBe("running");
  });
});

describe("approval closed by a workflow cancel", () => {
  const closed = (extra: Record<string, unknown>) =>
    deriveWorkflowState([
      ev(1, { type: "approval_requested", workflow_id: wf, fingerprint: "fp", action: "deploy" }),
      ev(2, {
        type: "approval_decided",
        workflow_id: wf,
        fingerprint: "fp",
        approved: false,
        authority: "workflow-cancelled",
        ...extra,
      }),
    ]);

  it("reads as closed, not rejected, from the cancelled flag", () => {
    const parsed = sequencedEventSchema.parse({
      seq: 2,
      event: {
        type: "approval_decided",
        workflow_id: wf,
        fingerprint: "fp",
        approved: false,
        authority: "workflow-cancelled",
        cancelled: true,
      },
    });
    expect(parsed.event).toMatchObject({ cancelled: true });

    const state = closed({ cancelled: true });
    expect(state.pendingApprovals).toHaveLength(0);
    const item = state.approvalHistory[0];
    expect(item.cancelled).toBe(true);
    expect(approvalOutcome(item)).toEqual({
      label: "Closed: workflow cancelled",
      tone: "neutral",
      by: null,
      text: "Closed: workflow cancelled",
    });
  });

  it("falls back to the cancel authority for events without the flag", () => {
    const item = closed({}).approvalHistory[0];
    expect(item.cancelled).toBe(true);
    expect(approvalOutcome(item).label).toBe("Closed: workflow cancelled");
  });

  it("keeps an operator rejection a rejection", () => {
    const state = deriveWorkflowState([
      ev(1, {
        type: "approval_decided",
        workflow_id: wf,
        fingerprint: "fp",
        approved: false,
        authority: "operator-over-http",
      }),
    ]);
    const outcome = approvalOutcome(state.approvalHistory[0]);
    expect(outcome).toMatchObject({ label: "rejected", tone: "failed", by: "operator-over-http" });
    expect(outcome.text).toBe("rejected by operator-over-http");
  });
});
