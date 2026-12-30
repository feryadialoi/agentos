//! Code Mode — sandboxed programmable interface for MCP capabilities (ADR 0027).
//!
//! Agents write short, restricted JavaScript that discovers MCP tools via the
//! injected `mcp` facade (`list`/`search`/`inspect`/`call`), orchestrates
//! multi-step workflows in a single execution, and returns one structured
//! result. All security boundaries are host-enforced; generated code has no
//! filesystem, network, process, or environment access and can never see MCP
//! credentials.

pub mod gate;
pub mod runtime;
pub mod scripts;
pub mod source;
pub mod tools;

pub use gate::{
    AllowAllGate, CallFailure, CodeModeError, DenyAllGate, GateRef, McpCallGate,
    McpCapabilitySource, ServerAvailability, ToolSummary,
};
pub use runtime::{ExecutionSummary, RuntimeLimits, execute};
pub use scripts::ScriptStore;
pub use source::{BridgeEntry, PolicyGate, ToolSource};
pub use tools::{McpDiscoverTool, McpExecuteTool, declared_tool_ids};
