//! `! command`: a command that the person runs, not the agent. It needs no
//! approval, its output shows while it runs, and the agent reads both with
//! the next message.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use super::Msg;
use crate::chat_text::keep_end;

/// How a command ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    /// The person stopped it, or a signal did.
    Stopped,
    /// It did not start, and why.
    NotStarted(String),
}

/// The process group of a command. Dropping it ends all that still runs
/// there, also when agentos closes.
struct Group(i32);

impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: killpg has no memory effects; a missing group is an error
        // that says nothing here.
        let _ = unsafe { libc::killpg(self.0, libc::SIGKILL) };
    }
}

/// Runs `command` in `folder` with the shell of the person. What it prints
/// comes as `Msg::Printed` for `id`, its end as `Msg::ShellEnded`.
pub fn run(
    id: String,
    command: &str,
    folder: PathBuf,
    tx: UnboundedSender<Msg>,
) -> CancellationToken {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty());
    let mut program = Command::new(shell.unwrap_or_else(|| "/bin/sh".into()));
    program
        .args(["-c", command])
        .current_dir(folder)
        // It cannot ask anything: the keyboard belongs to agentos.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    agentos_tools::shell::in_own_session(&mut program);
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    tokio::spawn(async move {
        let printed = Arc::new(Mutex::new(Vec::new()));
        let exit = follow(program, &id, &printed, &tx, &stopped).await;
        let output = match printed.lock() {
            Ok(printed) => printed.clone(),
            Err(broken) => broken.into_inner().clone(),
        };
        let _ = tx.send(Msg::ShellEnded(id, output, exit));
    });
    stop
}

async fn follow(
    mut program: Command,
    id: &str,
    printed: &Arc<Mutex<Vec<u8>>>,
    tx: &UnboundedSender<Msg>,
    stop: &CancellationToken,
) -> Exit {
    let mut child = match program.spawn() {
        Ok(child) => child,
        Err(error) => return Exit::NotStarted(error.to_string()),
    };
    let _group = child.id().map(|pid| Group(pid as i32));
    let mut readers = tokio::task::JoinSet::new();
    if let Some(out) = child.stdout.take() {
        readers.spawn(read(out, id.to_owned(), printed.clone(), tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        readers.spawn(read(err, id.to_owned(), printed.clone(), tx.clone()));
    }
    let status = tokio::select! {
        _ = stop.cancelled() => return Exit::Stopped,
        status = child.wait() => status,
    };
    // Something it left behind can hold the output open for ever.
    let rest = async { while readers.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(Duration::from_millis(300), rest).await;
    match status.map(|status| status.code()) {
        Ok(Some(code)) => Exit::Code(code),
        Ok(None) => Exit::Stopped,
        Err(error) => Exit::NotStarted(error.to_string()),
    }
}

async fn read(
    mut from: impl AsyncRead + Unpin,
    id: String,
    printed: Arc<Mutex<Vec<u8>>>,
    tx: UnboundedSender<Msg>,
) {
    let mut buffer = vec![0; 16 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buffer).await {
        if let Ok(mut printed) = printed.lock() {
            keep_end(&mut printed, &buffer[..n]);
        }
        if tx
            .send(Msg::Printed(id.clone(), buffer[..n].to_vec()))
            .is_err()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ended(command: &str, stop: bool) -> (String, Exit) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let token = run("1".into(), command, std::env::temp_dir(), tx);
        if stop {
            token.cancel();
        }
        loop {
            match rx.recv().await {
                Some(Msg::ShellEnded(_, output, exit)) => {
                    return (String::from_utf8(output).unwrap(), exit);
                }
                Some(_) => {}
                None => panic!("it never ended"),
            }
        }
    }

    #[tokio::test]
    async fn a_command_says_what_it_printed_and_how_it_ended() {
        let (output, exit) = ended("echo out; echo err >&2; exit 3", false).await;
        assert!(output.contains("out\n") && output.contains("err\n"));
        assert_eq!(exit, Exit::Code(3));
    }

    #[tokio::test]
    async fn it_can_be_stopped_and_leaves_nothing_that_blocks() {
        assert_eq!(ended("sleep 60", true).await.1, Exit::Stopped);
        let before = std::time::Instant::now();
        assert_eq!(ended("sleep 60 & echo hi", false).await.1, Exit::Code(0));
        assert!(before.elapsed() < Duration::from_secs(20));
    }
}
