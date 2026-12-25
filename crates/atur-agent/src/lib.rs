//! Drives coding agents through their structured protocols instead of a
//! terminal.
//!
//! Three agent protocols cover the agents Atur supports:
//!
//! | Agent | Protocol | Adapter |
//! | --- | --- | --- |
//! | Claude Code, and Z.ai through Claude Code | the Agent SDK's stream-json control protocol of the `claude` CLI | [`ClaudeAdapter`] |
//! | Codex | `codex app-server` JSON-RPC | [`CodexAdapter`] |
//! | Antigravity (`agy acp`) and other ACP agents | Agent Client Protocol | [`AcpAdapter`] |
//!
//! Each adapter is a state machine without I/O: it is fed the agent's JSON
//! messages and returns [`ThreadEvent`]s for the apps plus the JSON messages to
//! write back. [`AgentRun`] starts the agent's process and wires an adapter to
//! it. Keeping the protocol logic free of I/O lets the tests replay recorded
//! transcripts without starting an agent.

mod acp;
mod adapter;
mod claude;
mod codex;
mod diff;
mod event;
mod image;
mod json;
mod models;
mod prompt;
mod runner;
mod spec;

pub use acp::AcpAdapter;
pub use adapter::{Adapter, Step, adapter_for};
pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
pub use event::{
    Approval, ApprovalId, BackgroundTask, Compaction, Decision, FileChange, FileChangeKind, Image,
    Question, QuestionAnswer, QuestionId, QuestionOption, QuestionPrompt, ThreadEvent, ToolKind,
    TurnOutcome, Usage, UsageLimit,
};
pub use models::{
    AgentCommand, AgentListing, ModelInfo, claude_commands, claude_context_window, claude_models,
    codex_models, list_models,
};
pub use prompt::{PromptImage, UserPrompt};
pub use runner::AgentRun;
pub use spec::{Access, AgentKind, AgentSpec, ToolServer};
