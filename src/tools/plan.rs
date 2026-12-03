use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::TypedTool;
use crate::types::lock_or_recover;

/// Bound on list size — a step list past this is a planning smell, and the cap
/// keeps the per-turn re-render and the schema payload trivially small.
const MAX_ITEMS: usize = 50;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct PlanStep {
    /// The step, imperative and short (e.g. "Add failing test for the parser").
    pub content: String,
    pub status: PlanStatus,
}

#[derive(Deserialize, JsonSchema)]
pub struct PlanInput {
    /// The full updated list (REPLACES the previous one). Keep at most one
    /// item in_progress at a time; mark items completed as soon as they are.
    #[serde(alias = "todos")]
    pub steps: Vec<PlanStep>,
}

/// Shared step list. Lives in the `ToolRegistry` like [`super::note::NoteStore`],
/// so it survives context compaction and every UI (TUI, REPL, ACP) can read the
/// current plan state without parsing tool events.
#[derive(Clone, Default)]
pub struct PlanStore(Arc<Mutex<Vec<PlanStep>>>);

impl PlanStore {
    pub fn get(&self) -> Vec<PlanStep> {
        lock_or_recover(&self.0).clone()
    }
    pub fn set(&self, items: Vec<PlanStep>) {
        *lock_or_recover(&self.0) = items;
    }
}

/// One-line-per-step plain-text render, shared by the tool result (what the
/// model and headless mode see) and any UI without styled output.
pub fn render_plain(items: &[PlanStep]) -> String {
    items
        .iter()
        .map(|t| {
            let mark = match t.status {
                PlanStatus::Completed => "✔",
                PlanStatus::InProgress => "❯",
                PlanStatus::Pending => "☐",
            };
            format!("{mark} {}\n", t.content)
        })
        .collect()
}

/// The step list carried by a `plan` call's input, for UIs that render the
/// call (TUI, ACP, session memory). Sessions recorded before the rename call
/// the tool `todo` with a `todos` field; both spellings are read.
pub fn steps_from_call(name: &str, input: &serde_json::Value) -> Option<Vec<PlanStep>> {
    if !matches!(name, "plan" | "todo") {
        return None;
    }
    let list = input.get("steps").or_else(|| input.get("todos"))?;
    serde_json::from_value(list.clone()).ok()
}

pub struct PlanTool {
    pub store: PlanStore,
}

#[async_trait]
impl TypedTool for PlanTool {
    type Input = PlanInput;

    fn name(&self) -> &'static str {
        "plan"
    }

    fn description(&self) -> &'static str {
        "Track your step list for multi-step tasks (3+ steps): break the task into \
         short imperative steps, mark exactly one in_progress while working on it, \
         and mark it completed as soon as it's done. Send the FULL list each call — \
         it replaces the previous one. The user sees this list as your live plan, \
         so keep it current; skip it for trivial single-step requests."
    }

    async fn run(&self, input: PlanInput) -> Result<String> {
        let mut items = input.steps;
        items.truncate(MAX_ITEMS);
        let done = items
            .iter()
            .filter(|t| t.status == PlanStatus::Completed)
            .count();
        let total = items.len();
        let body = render_plain(&items);
        self.store.set(items);
        Ok(format!("{body}{done}/{total} completed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(content: &str, status: PlanStatus) -> PlanStep {
        PlanStep {
            content: content.into(),
            status,
        }
    }

    #[test]
    fn steps_from_call_reads_current_and_legacy_calls() {
        let step = serde_json::json!([{ "content": "a", "status": "in_progress" }]);
        let current = steps_from_call("plan", &serde_json::json!({ "steps": step })).unwrap();
        assert_eq!(current[0].status, PlanStatus::InProgress);
        // Sessions recorded before the rename.
        let legacy = steps_from_call("todo", &serde_json::json!({ "todos": step })).unwrap();
        assert_eq!(legacy[0].content, "a");
        assert!(steps_from_call("bash", &serde_json::json!({ "steps": step })).is_none());
        // The tool itself still accepts the old field name.
        let input: PlanInput = serde_json::from_value(serde_json::json!({ "todos": step })).unwrap();
        assert_eq!(input.steps.len(), 1);
    }

    #[tokio::test]
    async fn replaces_caps_and_counts() {
        let store = PlanStore::default();
        let tool = PlanTool {
            store: store.clone(),
        };
        let out = tool
            .run(PlanInput {
                steps: vec![
                    item("a", PlanStatus::Completed),
                    item("b", PlanStatus::InProgress),
                    item("c", PlanStatus::Pending),
                ],
            })
            .await
            .unwrap();
        assert!(out.contains("1/3 completed"), "{out}");
        assert!(out.contains("✔ a") && out.contains("❯ b") && out.contains("☐ c"));
        assert_eq!(store.get().len(), 3);

        // Replace semantics, not append.
        tool.run(PlanInput {
            steps: vec![item("only", PlanStatus::Pending)],
        })
        .await
        .unwrap();
        assert_eq!(store.get().len(), 1);

        // Cap.
        tool.run(PlanInput {
            steps: (0..100)
                .map(|i| item(&i.to_string(), PlanStatus::Pending))
                .collect(),
        })
        .await
        .unwrap();
        assert_eq!(store.get().len(), MAX_ITEMS);
    }
}
