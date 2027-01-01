//! Commands that go on while the model does something else.
//!
//! They are started by the shell tool, with its checks and its approval, and
//! belong to one run: when the run ends, or AgentOS dies, they end too.

use std::collections::BTreeMap;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio::process::{ChildStdin, Command};
use tokio::sync::Notify;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::capture::Capture;
use crate::shell::GroupGuard;

/// More at once than this is a model starting servers without stopping them.
const MAX_RUNNING: usize = 8;

/// Longest wait for output in one call.
const MAX_WAIT_SECS: u32 = 120;

/// Runs `$1` and ends it, with all it started, when standard input closes.
/// That is a pipe AgentOS holds and never writes to, so the system closes it
/// however AgentOS ends. SIGTERM first, SIGKILL 2 s later. This shell itself
/// survives the SIGTERM, because its end is what kills the rest.
pub(crate) const RUN_WITH_LIFELINE: &str = r#"
trap : TERM
exec 3<&0
( trap '' TERM; cat <&3; kill -TERM 0; sleep 2; kill -KILL 0 ) >/dev/null 2>&1 &
exec 3<&- </dev/null
sh -c "$1" 2>&1
"#;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The background commands of one run.
#[derive(Default)]
pub(crate) struct Jobs(Mutex<BTreeMap<String, Arc<Job>>>);

struct Job {
    command: String,
    /// One stream, or standard output and standard error.
    output: Vec<Capture>,
    state: Mutex<State>,
    changed: Arc<Notify>,
    /// Dropped to end the command.
    lifeline: Mutex<Option<Lifeline>>,
}

/// What keeps a command alive.
enum Lifeline {
    /// The standard input of [`RUN_WITH_LIFELINE`].
    Input { _open: ChildStdin },
    /// A command that began in the foreground.
    Group(GroupGuard),
}

#[derive(Default)]
struct State {
    /// How it ended, in words. `None` while it runs.
    ended: Option<String>,
    /// The model knows that it ended.
    told: bool,
}

fn how_it_ended(status: std::io::Result<ExitStatus>) -> String {
    match status.map(|status| status.code()) {
        Ok(Some(code)) => format!("ended with exit code {code}"),
        Ok(None) => "was killed".to_owned(),
        Err(error) => format!("was lost: {error}"),
    }
}

/// Adds the job and notes how it ended once `ending` says so. Returns its id.
fn watch(
    jobs: &mut BTreeMap<String, Arc<Job>>,
    job: Job,
    ending: impl Future<Output = std::io::Result<ExitStatus>> + Send + 'static,
) -> String {
    let job = Arc::new(job);
    let id = format!("b{}", jobs.len() + 1);
    jobs.insert(id.clone(), job.clone());
    // Weak: only `Jobs` keeps the command alive, so dropping them ends it.
    let watched = Arc::downgrade(&job);
    tokio::spawn(async move {
        let status = ending.await;
        if let Some(job) = watched.upgrade() {
            let stopped = {
                let mut lifeline = locked(&job.lifeline);
                // It was reaped: its number may belong to another by now.
                if let Some(Lifeline::Group(group)) = &mut *lifeline {
                    group.armed = false;
                }
                lifeline.is_none()
            };
            locked(&job.state).ended = Some(if stopped {
                "was stopped".to_owned()
            } else {
                how_it_ended(status)
            });
            job.changed.notify_waiters();
        }
    });
    id
}

impl Jobs {
    /// Starts `command`, prepared to run [`RUN_WITH_LIFELINE`], and returns
    /// what the model is told.
    pub(crate) fn start(
        &self,
        shown: &str,
        mut command: Command,
        max_output: usize,
    ) -> Result<String, ToolError> {
        let mut jobs = locked(&self.0);
        let running = jobs.values().filter(|job| job.is_running()).count();
        if running >= MAX_RUNNING {
            return Err(ToolError::Execution(format!(
                "{running} background commands are running already; stop one first"
            )));
        }
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut child = crate::shell::in_own_session(&mut command)
            .spawn()
            .map_err(|e| ToolError::Execution(format!("failed to spawn command: {e}")))?;
        let (Some(stdout), Some(group)) = (child.stdout.take(), child.id()) else {
            return Err(ToolError::Execution("the command did not start".into()));
        };
        let changed = Arc::new(Notify::new());
        let output = Capture::notifying(max_output, changed.clone());
        let job = Job {
            command: shown.to_owned(),
            output: vec![output.clone()],
            state: Mutex::default(),
            changed,
            lifeline: Mutex::new(child.stdin.take().map(|_open| Lifeline::Input { _open })),
        };
        let ending = async move {
            let reading = tokio::spawn(async move { output.read_all(stdout).await });
            let status = child.wait().await;
            // What the command left behind goes too, and the watcher of
            // RUN_WITH_LIFELINE, which would hold the group for ever.
            crate::shell::kill_group(group);
            let _ = reading.await;
            status
        };
        let id = watch(&mut jobs, job, ending);
        Ok(format!(
            "started in the background as {id}. You are told when it ends. Read its output or stop \
             it with `background_command`. It ends with your turn at the latest."
        ))
    }

    /// Takes over a command that runs in the foreground, whose `ending`
    /// reads its output to the end, and returns its id. The person asked for
    /// it, so the limit of running commands does not count.
    pub(crate) fn adopt(
        &self,
        shown: &str,
        output: Vec<Capture>,
        changed: Arc<Notify>,
        group: GroupGuard,
        ending: impl Future<Output = std::io::Result<ExitStatus>> + Send + 'static,
    ) -> String {
        let job = Job {
            command: shown.to_owned(),
            output,
            state: Mutex::default(),
            changed,
            lifeline: Mutex::new(Some(Lifeline::Group(group))),
        };
        watch(&mut locked(&self.0), job, ending)
    }

    fn get(&self, id: &str) -> Result<Arc<Job>, ToolError> {
        let jobs = locked(&self.0);
        jobs.get(id).cloned().ok_or_else(|| {
            let known: Vec<&str> = jobs.keys().map(String::as_str).collect();
            ToolError::InvalidInput(format!(
                "no background command {id:?}; there are: {}",
                if known.is_empty() {
                    "none".to_owned()
                } else {
                    known.join(", ")
                }
            ))
        })
    }
}

impl Job {
    fn is_running(&self) -> bool {
        locked(&self.state).ended.is_none()
    }

    /// Waits until `done` holds, at most `limit`.
    async fn wait(&self, limit: Duration, done: impl Fn(&Self) -> bool) {
        let waiting = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                // Registered before the check, so no change is missed.
                changed.as_mut().enable();
                if done(self) {
                    return;
                }
                changed.await;
            }
        };
        let _ = tokio::time::timeout(limit, waiting).await;
    }

    /// State and new output. Tells the end only once.
    fn report(&self, id: &str) -> String {
        let mut state = locked(&self.state);
        state.told = state.ended.is_some();
        let mut output: Vec<String> = self.output.iter().map(Capture::take_text).collect();
        output.retain(|text| !text.is_empty());
        let output = output.join("\n");
        format!(
            "{id} (`{}`) {}\n{}",
            self.command,
            state.ended.as_deref().unwrap_or("is running"),
            if output.is_empty() {
                "(no new output)"
            } else {
                &output
            }
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Action {
    #[default]
    Read,
    Stop,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "BackgroundCommandInput",
    description = "Read or stop a background command"
)]
struct Input {
    /// The id the shell tool returned, such as `b1`.
    id: String,
    /// `read` returns the output since the last read; `stop` ends the
    /// command. Default: read.
    #[serde(default)]
    action: Action,
    /// With `read`: wait up to this many seconds (at most 120) for new output
    /// or the end, instead of asking again and again. Default: 0.
    #[serde(default)]
    wait_secs: Option<u32>,
}

/// Reads and stops the commands that the shell tool of the same run started
/// in the background.
pub(crate) struct BackgroundTool {
    jobs: Arc<Jobs>,
    schema: Value,
}

impl BackgroundTool {
    pub(crate) fn new(jobs: Arc<Jobs>) -> Self {
        Self {
            jobs,
            schema: serde_json::to_value(schemars::schema_for!(Input))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        }
    }
}

#[async_trait]
impl Tool for BackgroundTool {
    fn name(&self) -> &str {
        "background_command"
    }

    fn description(&self) -> &str {
        "Read the new output of a command started with the shell tool's `background`, or stop it."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    /// It reaches nothing but commands this run was allowed to start.
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(u64::from(MAX_WAIT_SECS) + 10)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let input: Input = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let job = self.jobs.get(&input.id)?;
        let waiting = async {
            if input.action == Action::Stop {
                drop(locked(&job.lifeline).take());
                job.wait(Duration::from_secs(5), |job| !job.is_running())
                    .await;
            } else if let Some(secs) = input.wait_secs {
                let limit = Duration::from_secs(u64::from(secs.min(MAX_WAIT_SECS)));
                let printed = |job: &Job| job.output.iter().any(|output| !output.is_empty());
                // The command goes on; only the wait for it ends early.
                tokio::select! {
                    () = crate::host::message_waiting() => {}
                    () = job.wait(limit, |job| printed(job) || !job.is_running()) => {}
                }
            }
        };
        tokio::select! {
            _ = ctx.cancellation.cancelled() => return Err(ToolError::Cancelled),
            () = waiting => {}
        }
        Ok(ToolOutput::text(job.report(&input.id)))
    }

    fn take_notice(&self) -> Option<String> {
        let jobs = locked(&self.jobs.0);
        let ended: Vec<String> = jobs
            .iter()
            .filter_map(|(id, job)| {
                let mut state = locked(&job.state);
                let how = state.ended.clone().filter(|_| !state.told)?;
                state.told = true;
                Some(format!("{id} (`{}`) {how}.", job.command))
            })
            .collect();
        (!ended.is_empty()).then(|| {
            format!(
                "<background-commands>\n{}\nRead the output with `background_command`.\n\
                 </background-commands>",
                ended.join("\n")
            )
        })
    }

    fn after_compaction(&self) -> Option<String> {
        let jobs = locked(&self.jobs.0);
        let running: Vec<String> = jobs
            .iter()
            .filter(|(_, job)| job.is_running())
            .map(|(id, job)| format!("{id} (`{}`)", job.command))
            .collect();
        (!running.is_empty()).then(|| {
            format!(
                "<background-commands>\nStill running: {}.\n</background-commands>",
                running.join(", ")
            )
        })
    }
}
