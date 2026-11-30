use anyhow::Result;
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use super::TypedTool;

/// Input for the `agent` tool: one delegated subtask.
#[derive(Deserialize, JsonSchema)]
pub struct AgentInput {
    /// Short (3-6 words) label for the subtask, shown in the UI.
    pub description: String,
    /// The complete, self-contained task. The subagent sees nothing of this
    /// conversation: include the goal, the relevant files, constraints, and what
    /// its final report must contain.
    pub prompt: String,
}

/// Delegate a subtask to a subagent. Registered for its schema only: the agent
/// loop intercepts every `agent` call ([`crate::agent`]) and runs the calls of
/// one batch in parallel, each in a fresh context with its own tools.
pub struct AgentTool;

#[async_trait]
impl TypedTool for AgentTool {
    type Input = AgentInput;

    fn name(&self) -> &'static str {
        "agent"
    }

    fn description(&self) -> &'static str {
        "Delegate a self-contained subtask to a subagent that runs in its own fresh \
         context (it does not see this conversation) and reports back. Several \
         `agent` calls in the same turn run in parallel. A subagent can read, \
         search, edit, write and run bash. Each file belongs to the first subagent \
         that writes it: a parallel subagent trying to write the same file is \
         refused, so split parallel work by disjoint files. The result is the \
         subagent's final report plus the files it changed — verify what matters \
         before relying on it. Use it for independent work that would bloat your \
         context (broad investigations, edits to separate modules); do not \
         delegate a single quick step you can do yourself."
    }

    async fn run(&self, _input: AgentInput) -> Result<String> {
        // Reached only when the loop has no subagent runtime installed.
        Ok("Subagents are unavailable in this session; do the task yourself.".into())
    }
}
