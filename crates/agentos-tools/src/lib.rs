//! Built-in tools for AgentOS.
//!
//! All filesystem tools enforce workspace containment: paths are
//! canonicalized and must resolve inside the workspace root, which defeats
//! path traversal and symlink escapes. Mutating tools replace files
//! atomically (temp file + fsync + rename). The shell and git tools run
//! their processes with filtered environments, workspace-bound working
//! directories, bounded output, and timeouts.
//!
//! This is containment hardening, **not** a sandbox: external processes
//! execute with the runtime's OS privileges. True isolation requires an
//! OS-level sandbox backend (planned).

pub mod auto_rules;
#[cfg(unix)]
mod background;
mod capture;
pub mod command_risk;
pub mod edit_file;
pub mod fs_safety;
pub mod git;
pub mod glob;
pub mod grep;
pub mod host;
pub mod list_files;
pub mod net_guard;
pub mod read_file;
pub mod registry;
pub mod sandbox;
pub mod shell;
mod shell_syntax;
pub mod task_list;
pub mod trunc;
pub mod undo;
pub mod web_fetch;
pub mod write_file;

pub use edit_file::EditFileTool;
pub use git::{GitCommitTool, GitDiffTool, GitStatusTool};
pub use glob::GlobTool;
pub use grep::GrepTool;
pub use list_files::ListFilesTool;
pub use read_file::ReadFileTool;
pub use registry::{ToolRegistry, validate_arguments};
pub use sandbox::SandboxPreference;
#[cfg(unix)]
pub use shell::{ShellConfig, ShellTool};
pub use task_list::TaskListTool;
pub use web_fetch::WebFetchTool;
pub use write_file::WriteFileTool;
