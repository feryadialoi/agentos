//! Starting a program that prints JSON lines, and ending all of it.

use std::io::Write as _;
use std::process::Stdio;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// Error output kept for the reason of a failure.
const STDERR_TAIL: usize = 2000;

pub(super) struct Program {
    child: Child,
    group: i32,
    input: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
    stderr: tokio::task::JoinHandle<String>,
    trace: std::fs::File,
}

impl Program {
    /// Starts `command` in a process group of its own. Every line it prints is
    /// added to `trace`.
    pub(super) fn start(mut command: Command, trace: std::fs::File) -> std::io::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let group = child.id().map_or(0, |pid| pid as i32);
        let stdout = child.stdout.take().expect("piped");
        let mut errors = child.stderr.take().expect("piped");
        let stderr = tokio::spawn(async move {
            let mut text = Vec::new();
            let _ = errors.read_to_end(&mut text).await;
            let text = String::from_utf8_lossy(&text).trim().to_owned();
            let cut = text.char_indices().rev().nth(STDERR_TAIL);
            text[cut.map_or(0, |(at, _)| at)..].to_owned()
        });
        Ok(Self {
            input: child.stdin.take(),
            lines: BufReader::new(stdout).lines(),
            child,
            group,
            stderr,
            trace,
        })
    }

    pub(super) async fn say(&mut self, line: &Value) -> std::io::Result<()> {
        if let Some(input) = &mut self.input {
            input.write_all(format!("{line}\n").as_bytes()).await?;
            input.flush().await?;
        }
        Ok(())
    }

    /// Nothing more will be said: the program may end.
    pub(super) fn done_talking(&mut self) {
        self.input = None;
    }

    /// The next JSON object it prints; `None` at the end of its output.
    pub(super) async fn next(&mut self) -> std::io::Result<Option<Value>> {
        while let Some(line) = self.lines.next_line().await? {
            writeln!(self.trace, "{line}")?;
            if let Ok(event @ Value::Object(_)) = serde_json::from_str(&line) {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    /// Waits for its end and returns the last of its error output.
    pub(super) async fn end(mut self) -> String {
        let _ = self.child.wait().await;
        // What it left running holds the pipe open.
        self.kill();
        self.group = 0;
        let stderr = std::mem::replace(&mut self.stderr, tokio::spawn(async { String::new() }));
        stderr.await.unwrap_or_default()
    }

    fn kill(&self) {
        if self.group > 0 {
            // SAFETY: a signal to a group this program started.
            unsafe { libc::killpg(self.group, libc::SIGKILL) };
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.kill();
    }
}
