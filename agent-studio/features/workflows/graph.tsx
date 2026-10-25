"use client";

/**
 * Live task-dependency graph (React Flow). Layout is a deterministic
 * layered DAG: longest-path layering computed from `deps`, no external
 * layout engine needed at typical workflow scale. Node state derives
 * from the snapshot (authoritative) with live transitions merged from
 * the event feed. Selecting a node drives the inspector panel.
 */
"use client";

import { useCallback, useMemo } from "react";
import {
  Background,
  BackgroundVariant,
  Controls,
  ReactFlow,
  type Edge,
  type Node,
  type NodeMouseHandler,
} from "@xyflow/react";
import "@xyflow/react/dist/style.css";
import { CircleDot, GitMerge, Timer } from "lucide-react";
import { cn } from "@/lib/utils";
import type { TaskState, WorkflowTask } from "@/lib/api/types";

const NODE_W = 216;
const NODE_H = 84;
const GAP_X = 72;
const GAP_Y = 44;

/** Longest-path layering: layer(t) = 0 when no deps, else max(layer(deps))+1. */
function layers(tasks: WorkflowTask[]): Map<string, number> {
  const byId = new Map(tasks.map((t) => [t.id, t]));
  const memo = new Map<string, number>();
  const visit = (id: string, stack: Set<string>): number => {
    if (memo.has(id)) return memo.get(id)!;
    if (stack.has(id)) return 0; // cycle guard (server validates acyclic)
    stack.add(id);
    const deps = byId.get(id)?.deps ?? [];
    const layer = deps.length === 0 ? 0 : Math.max(...deps.map((d) => visit(d, stack) + 1));
    stack.delete(id);
    memo.set(id, layer);
    return layer;
  };
  tasks.forEach((t) => visit(t.id, new Set()));
  return memo;
}

export const stateStyles: Record<TaskState, { ring: string; dot: string; label: string }> = {
  pending: { ring: "border-border bg-card", dot: "bg-pending", label: "text-muted-foreground" },
  ready: { ring: "border-border bg-card", dot: "bg-blocked/70", label: "text-muted-foreground" },
  assigned: { ring: "border-running/40 bg-card", dot: "bg-running", label: "text-running" },
  running: { ring: "border-running bg-card shadow-[0_0_0_2px_var(--status-running)/20]", dot: "bg-running", label: "text-running" },
  blocked: { ring: "border-blocked bg-card", dot: "bg-blocked", label: "text-blocked" },
  failed: { ring: "border-failed bg-card", dot: "bg-failed", label: "text-failed" },
  completed: { ring: "border-completed/50 bg-card", dot: "bg-completed", label: "text-completed" },
  cancelled: { ring: "border-border bg-card opacity-60", dot: "bg-pending", label: "text-muted-foreground" },
};

interface TaskNodeData {
  task: WorkflowTask;
  selected?: boolean;
  [key: string]: unknown;
}

function TaskNode({ data }: { data: TaskNodeData }) {
  const { task, selected } = data;
  const style = stateStyles[task.state];
  return (
    <div
      className={cn(
        "flex flex-col justify-between rounded-lg border px-3 py-2.5 text-left transition-shadow",
        style.ring,
        selected && "ring-2 ring-ring",
      )}
      style={{ width: NODE_W, minHeight: NODE_H }}
    >
      <div className="flex items-start justify-between gap-2">
        <span className={cn("font-mono text-[10px] uppercase", style.label)}>{task.id}</span>
        <span className={cn("mt-1 size-2 shrink-0 rounded-full", style.dot)} aria-hidden />
      </div>
      <p className="line-clamp-2 text-xs font-medium leading-snug">{task.title}</p>
      <div className="flex items-center justify-between text-[10px] text-muted-foreground">
        <span className="flex items-center gap-1">
          <CircleDot className="size-2.5" />
          {task.assignedTo ?? task.role}
        </span>
        <span className="flex items-center gap-2">
          {task.attempts > 1 || task.reworkRounds > 0 ? (
            <span className="flex items-center gap-0.5 text-blocked">
              <Timer className="size-2.5" />
              {task.reworkRounds > 0 ? `r${task.reworkRounds}` : `a${task.attempts}`}
            </span>
          ) : null}
          {task.integrated ? <GitMerge className="size-2.5 text-completed" /> : null}
        </span>
      </div>
    </div>
  );
}

const nodeTypes = { task: TaskNode };

export function WorkflowGraph({
  tasks,
  selectedTaskId,
  onSelectTask,
  failedDependencyIds,
}: {
  tasks: WorkflowTask[];
  selectedTaskId: string | null;
  onSelectTask: (taskId: string | null) => void;
  /** Live-derived: tasks whose dependencies failed (highlight their edges). */
  failedDependencyIds?: Set<string>;
}) {
  const { nodes, edges } = useMemo(() => {
    const layerOf = layers(tasks);
    const columns = new Map<number, WorkflowTask[]>();
    tasks.forEach((t) => {
      const layer = layerOf.get(t.id) ?? 0;
      if (!columns.has(layer)) columns.set(layer, []);
      columns.get(layer)!.push(t);
    });
    const nodes: Node<TaskNodeData>[] = [];
    for (const [layer, column] of [...columns.entries()].sort((a, b) => a[0] - b[0])) {
      column.forEach((task, index) => {
        nodes.push({
          id: task.id,
          type: "task",
          position: { x: layer * (NODE_W + GAP_X), y: index * (NODE_H + GAP_Y) },
          data: { task, selected: task.id === selectedTaskId },
          selected: task.id === selectedTaskId,
        });
      });
    }
    const edges: Edge[] = [];
    for (const task of tasks) {
      for (const dep of task.deps) {
        const depFailed = failedDependencyIds?.has(dep) ?? false;
        edges.push({
          id: `${dep}->${task.id}`,
          source: dep,
          target: task.id,
          animated: task.state === "running" || task.state === "assigned",
          style: {
            stroke: depFailed ? "var(--status-failed)" : undefined,
            strokeWidth: depFailed ? 2 : 1.5,
          },
        });
      }
    }
    return { nodes, edges };
  }, [tasks, selectedTaskId, failedDependencyIds]);

  const handleSelect = useCallback<NodeMouseHandler>(
    (_event, node) => onSelectTask(node.id),
    [onSelectTask],
  );

  return (
    <div className="h-full w-full" data-testid="workflow-graph">
      <ReactFlow
        nodes={nodes}
        edges={edges}
        nodeTypes={nodeTypes}
        onNodeClick={handleSelect}
        onPaneClick={() => onSelectTask(null)}
        fitView
        fitViewOptions={{ padding: 0.15 }}
        minZoom={0.3}
        maxZoom={1.6}
        nodesDraggable={false}
        nodesConnectable={false}
        elementsSelectable
      >
        <Background variant={BackgroundVariant.Dots} gap={18} size={1} />
        <Controls showInteractive={false} position="bottom-right" />
      </ReactFlow>
    </div>
  );
}
