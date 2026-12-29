//! What a program that hosts the agent, such as a code editor, can take over
//! from the tools: the text of files, and showing output while it is printed.

use std::path::Path;
use std::sync::Arc;

use agentos_core::tool::ToolError;
use async_trait::async_trait;
use tokio::sync::Notify;

/// Files as the host has them, which includes text not saved yet.
#[async_trait]
pub trait HostFiles: Send + Sync {
    /// The text of an existing file. `Ok(None)`: the host does not have it,
    /// so what is on the disk counts. `Err`: the host refuses.
    async fn read(&self, path: &Path) -> Result<Option<String>, String>;

    /// Writes the file. `Ok(false)`: the host writes no files, so the tool
    /// does. `Err`: the host refuses, and nobody else may write it.
    async fn write(&self, path: &Path, text: &str) -> Result<bool, String>;
}

/// The bytes of `path`: from the host where it has them, else `on_disk`.
pub(crate) async fn current(
    host: Option<&Arc<dyn HostFiles>>,
    path: &Path,
    on_disk: Vec<u8>,
) -> Result<Vec<u8>, ToolError> {
    let Some(host) = host else {
        return Ok(on_disk);
    };
    match host.read(path).await {
        Ok(Some(text)) => Ok(text.into_bytes()),
        Ok(None) => Ok(on_disk),
        Err(error) => Err(ToolError::Execution(format!(
            "the editor refused to read {}: {error}",
            path.display()
        ))),
    }
}

/// Gets every piece a command prints, as soon as it is there.
pub type Printed = Arc<dyn Fn(&[u8]) + Send + Sync>;

tokio::task_local! {
    static PRINTED: Printed;
    static LEAVE: Option<Arc<Notify>>;
}

/// Runs `call`, a tool call, and gives what its command prints to `printed`.
/// `leave` moves the command to the background when it is notified.
pub async fn show_output<F: Future>(
    printed: Printed,
    leave: Option<Arc<Notify>>,
    call: F,
) -> F::Output {
    PRINTED.scope(printed, LEAVE.scope(leave, call)).await
}

/// Who wants the output of the tool call this task runs.
pub(crate) fn shown_to() -> Option<Printed> {
    PRINTED.try_with(Clone::clone).ok()
}

/// Notified when the command of this tool call goes to the background.
pub(crate) fn leave() -> Option<Arc<Notify>> {
    LEAVE.try_with(Clone::clone).ok().flatten()
}
