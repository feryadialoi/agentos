//! Built-in tools for AgentOS.
//!
//! All filesystem tools enforce workspace containment: paths are
//! canonicalized and must resolve inside the workspace root, which defeats
//! path traversal and symlink escapes. The shell tool runs commands with a
//! filtered environment, a workspace-bound working directory, output caps,
//! and process-group termination on timeout or cancellation.
//!
//! This is containment hardening, **not** a sandbox: the shell executes with
//! the process's own OS privileges. True isolation requires an OS-level
//! sandbox backend (planned).

pub mod fs_safety;
pub mod list_files;
pub mod read_file;
pub mod registry;
pub mod shell;
pub mod trunc;

pub use list_files::ListFilesTool;
pub use read_file::ReadFileTool;
pub use registry::{ToolRegistry, validate_arguments};
#[cfg(unix)]
pub use shell::ShellTool;
