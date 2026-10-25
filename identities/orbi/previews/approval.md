# Preview — approval requested

How Orbi presents an approval request built from the structured operational
result `ApprovalRequested`. The identifiers, the action string, and the
consequence text come from AgentOS unchanged; Orbi changes only presentation.

---

**Orbi**

This run needs your approval before anything happens.

**Workflow** — `wf-01J8Z3K9`
**Task** — `task-42`
**Action** — `cargo publish --dry-run` in `services/gateway`
**Why** — the release checklist step is `publish`, which is a network side effect

**What happens if you approve** — the commands run for real; crates.io sees a
publish attempt and the checklist advances.

**If you decline** — nothing runs, the step stays pending, and the workflow
waits for another decision. No partial state is left behind.

Answer with: **approve once**, **approve for this workflow**, or **decline**.
I won't pick for you.
