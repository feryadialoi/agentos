//! The model's list of tasks for a longer piece of work.
//!
//! The person follows it through the calls of this tool, and it is repeated
//! to the model when compaction dropped those calls.

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use agentos_core::ids::RunId;
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

/// Name of the tool, for a surface that shows its calls as a list.
pub const TASK_LIST: &str = "task_list";

const MAX_TASKS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    InProgress,
    Done,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Task {
    /// What is to be done, in a few words.
    title: String,
    status: Status,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "TaskListInput",
    description = "The whole list; it replaces the one before"
)]
struct TaskListInput {
    /// All tasks in their order, also the done ones.
    tasks: Vec<Task>,
}

/// The list in `input` of a [`TASK_LIST`] call as lines of text; `None` when
/// the input is not such a list.
pub fn as_text(input: &Value) -> Option<String> {
    let input = TaskListInput::deserialize(input).ok()?;
    let lines = input.tasks.iter().map(|task| {
        let mark = match task.status {
            Status::Pending => "[ ]",
            Status::InProgress => "[>]",
            Status::Done => "[x]",
        };
        // One line per task, whatever the title holds.
        let title = task.title.split_whitespace().collect::<Vec<_>>().join(" ");
        format!("{mark} {title}")
    });
    Some(lines.collect::<Vec<_>>().join("\n"))
}

/// Keeps the task list of one run.
pub struct TaskListTool {
    schema: Value,
    /// The latest list as text.
    list: Mutex<String>,
}

impl TaskListTool {
    pub fn new() -> Self {
        Self {
            schema: serde_json::to_value(schemars::schema_for!(TaskListInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
            list: Mutex::default(),
        }
    }
}

impl Default for TaskListTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for TaskListTool {
    fn name(&self) -> &str {
        TASK_LIST
    }

    fn description(&self) -> &str {
        "Keep a list of tasks for work with three or more separate steps; the person sees it. Send \
         the whole list each time: when you start, and when a task begins or is done. Leave it out \
         for small work. Mark a task done only when it really is."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    /// It changes nothing outside the run.
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    async fn execute(&self, input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed = TaskListInput::deserialize(input)
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        if parsed.tasks.len() > MAX_TASKS {
            return Err(ToolError::InvalidInput(format!(
                "at most {MAX_TASKS} tasks; join small ones"
            )));
        }
        let open = parsed.tasks.iter().filter(|t| t.status != Status::Done);
        let reply = format!("saved; {} of {} open", open.count(), parsed.tasks.len());
        *self.list.lock().unwrap_or_else(PoisonError::into_inner) =
            as_text(input).unwrap_or_default();
        Ok(ToolOutput::text(reply))
    }

    fn for_run(&self, _run: RunId) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(Self {
            schema: self.schema.clone(),
            list: Mutex::default(),
        })]
    }

    fn resumed(&self, input: &Value) {
        *self.list.lock().unwrap_or_else(PoisonError::into_inner) =
            as_text(input).unwrap_or_default();
    }

    fn after_compaction(&self) -> Option<String> {
        let list = self.list.lock().unwrap_or_else(PoisonError::into_inner);
        (!list.is_empty()).then(|| format!("<task-list>\n{list}\n</task-list>"))
    }
}
