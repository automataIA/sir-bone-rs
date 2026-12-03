//! Subagents: the `agent` tool. Every `agent` call of one tool batch runs in
//! parallel (bounded), each in a fresh [`AgentContext`] with its own client,
//! tool registry and transcript, then reports its final text back as the call's
//! result. Depth is 1: a child registry never carries the `agent` tool.
//!
//! Children may write, so two of them must not clobber each other. The scheme is
//! the one shared by multi-agent coding harnesses that do not isolate in
//! worktrees: an advisory per-file **lease** (the first subagent that writes a
//! path owns it for the rest of the batch; another one is refused with a result
//! that names the owner) plus the existing per-registry read stamps, which turn a
//! write based on a read that another agent has since invalidated into a
//! "re-read it first" error. A bash write is leased up front only when its
//! target is statically known (`mutation_target`); any other shell side effect
//! on a file another child owns is detected after the command (content
//! fingerprint + the owner's write counter) and reported as a conflict — not
//! prevented, not reverted. Background jobs and hooks are not checked.
//!
//! The runtime pieces the library cannot build itself (provider client, the
//! front-end's tool set) come from a process-wide [`SubagentKit`] that the binary
//! installs at startup. No kit = the tool answers "unavailable".

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::{bail, Result};
use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use tokio::sync::mpsc;

use super::state::{run_tools, run_turn};
use super::{AgentContext, ConfirmBridge, LlmClient, PromptReply};
use crate::telemetry;
use crate::tools::{DynTool, ToolRegistry};
use crate::types::{extract_text, AgentEvent, AgentState, Message, Role, ToolCall};

/// Name of the delegating tool.
pub const TOOL: &str = "agent";
/// Children of one batch running at once.
const MAX_PARALLEL: usize = 4;
/// LLM turns a child may take before it is stopped.
const MAX_TURNS: usize = 40;

const CHILD_SUFFIX: &str = "\n\n# Subagent\nYou are a subagent: another agent delegated \
    the task below to you and will read only your final message. Do the task, then end \
    with a concise report — what you did, what you found, and anything left undone. \
    Other subagents may be working in parallel: a file another subagent owns cannot be \
    written; leave it alone and mention it in your report.";

/// Builders the binary hands to the library: a client for a model id and the
/// tool set a child gets (no `agent`, no interactive-only tools).
/// Builds a client for a model id.
pub type ClientFor = Box<dyn Fn(&str) -> Arc<dyn LlmClient> + Send + Sync>;

pub struct SubagentKit {
    pub client_for: ClientFor,
    pub tools: Box<dyn Fn() -> ToolRegistry + Send + Sync>,
}

static KIT: OnceLock<SubagentKit> = OnceLock::new();

/// Install the process-wide kit (first call wins).
pub fn install(kit: SubagentKit) {
    let _ = KIT.set(kit);
}

/// False when the user turned subagents off: `SIRBONE_NO_SUBAGENTS`, config
/// `subagent.enabled: false`, or the `tool:agent` ablation. On by default.
pub fn enabled() -> bool {
    std::env::var_os("SIRBONE_NO_SUBAGENTS").is_none()
        && !crate::ablate::disabled_tool(TOOL)
        && crate::config::section("subagent")
            .and_then(|s| s.get("enabled").and_then(serde_json::Value::as_bool))
            .unwrap_or(true)
}

/// The model children run on: `SIRBONE_SUBAGENT_MODEL`, else config
/// `subagent.model`, else `None` (= the main model). Read at every spawn, so a
/// settings change applies to the next delegation.
pub fn configured_model() -> Option<String> {
    std::env::var("SIRBONE_SUBAGENT_MODEL")
        .ok()
        .or_else(|| {
            crate::config::section("subagent")?
                .get("model")?
                .as_str()
                .map(str::to_string)
        })
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
}

/// Persist the project's `subagent.model` (`None` = follow the main model).
pub fn set_model(cwd: &Path, model: Option<&str>) -> std::io::Result<()> {
    crate::config::update_project_config(cwd, |root| {
        let section = root
            .entry("subagent")
            .or_insert_with(|| serde_json::json!({}));
        let Some(obj) = section.as_object_mut() else {
            return Err(std::io::Error::other("config `subagent` is not an object"));
        };
        match model.map(str::trim).filter(|m| !m.is_empty()) {
            Some(m) => obj.insert("model".into(), m.into()),
            None => obj.remove("model"),
        };
        Ok(())
    })
    .map(|_| ())
}

/// One leased path: its owner (`agent` call id + label) and a write counter
/// bumped around every owner write, so a concurrent bash can tell an owner's
/// own edit from its own trespass.
struct Lease {
    id: String,
    label: String,
    gen: u64,
}

/// Path → [`Lease`], shared by the children of one batch. Keyed by call id: two
/// children with the same description stay distinct.
#[derive(Clone, Default)]
pub struct Leases(Arc<Mutex<HashMap<PathBuf, Lease>>>);

impl Leases {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Lease>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take `path` for owner `id` (bumping its counter), or return the label of
    /// the agent holding it.
    fn acquire(&self, path: PathBuf, id: &str, label: &str) -> std::result::Result<(), String> {
        let mut map = self.map();
        let lease = map.entry(path).or_insert_with(|| Lease {
            id: id.to_string(),
            label: label.to_string(),
            gen: 0,
        });
        if lease.id != id {
            return Err(lease.label.clone());
        }
        lease.gen += 1;
        Ok(())
    }

    /// The owner finished writing `path`.
    fn written(&self, path: &Path) {
        if let Some(lease) = self.map().get_mut(path) {
            lease.gen += 1;
        }
    }

    /// Paths leased by anyone but `id`, with label and counter.
    fn others(&self, id: &str) -> Vec<(PathBuf, String, u64)> {
        self.map()
            .iter()
            .filter(|(_, l)| l.id != id)
            .map(|(p, l)| (p.clone(), l.label.clone(), l.gen))
            .collect()
    }

    fn generation(&self, path: &Path) -> Option<u64> {
        self.map().get(path).map(|l| l.gen)
    }
}

/// Content fingerprint of a file (`None` = missing/unreadable).
fn fingerprint(path: &Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(path).ok()?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    Some(h.finish())
}

/// Absolute, canonical form of a mutation target. A path that does not exist
/// yet is normalized lexically (`.`/`..` folded), then its nearest existing
/// ancestor is canonicalized, so `a/../b.txt`, `./b.txt` and a symlinked
/// parent all map to one key.
fn lease_key(raw: PathBuf) -> PathBuf {
    use std::path::Component;
    let abs = if raw.is_relative() {
        std::env::current_dir().map(|d| d.join(&raw)).unwrap_or(raw)
    } else {
        raw
    };
    let mut norm = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                norm.pop();
            }
            c => norm.push(c),
        }
    }
    let mut tail = Vec::new();
    let mut base = norm.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(base) {
            return tail.iter().rev().fold(real, |p: PathBuf, c| p.join(c));
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                base = parent;
            }
            _ => return norm,
        }
    }
}

/// Wraps a child's tool: every write goes through the batch's lease map, and the
/// paths actually written are recorded for the report. A `bash` call, whose
/// side effects are not statically known, is checked after the fact: a file
/// another child owns that changed under it (and not by its owner) is a
/// conflict, reported to the model and in the final report.
struct Leased {
    inner: Arc<dyn DynTool>,
    leases: Leases,
    /// The owning `agent` call id (lease identity) and its label (messages).
    owner: (String, String),
    changed: Arc<Mutex<BTreeSet<PathBuf>>>,
    /// Foreign-owned files this child's bash modified, as report lines.
    conflicts: Arc<Mutex<BTreeSet<String>>>,
}

impl Leased {
    async fn leased_call(&self, args: serde_json::Value) -> Result<String> {
        let Some(path) = self.inner.mutation_target(&args).map(lease_key) else {
            return self.inner.call(args).await;
        };
        if let Err(holder) = self
            .leases
            .acquire(path.clone(), &self.owner.0, &self.owner.1)
        {
            bail!(
                "{} is being edited by the parallel subagent '{holder}' — do not write it; \
                 finish the rest of your task and mention the file in your report",
                path.display()
            );
        }
        let out = self.inner.call(args).await;
        self.leases.written(&path);
        let out = out?;
        self.changed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path);
        Ok(out)
    }
}

#[async_trait]
impl DynTool for Leased {
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn description(&self) -> &'static str {
        self.inner.description()
    }
    fn schema(&self) -> serde_json::Value {
        self.inner.schema()
    }
    async fn call(&self, args: serde_json::Value) -> Result<String> {
        if self.inner.name() != "bash" {
            return self.leased_call(args).await;
        }
        let before: Vec<_> = self
            .leases
            .others(&self.owner.0)
            .into_iter()
            .map(|(path, label, gen)| {
                let print = fingerprint(&path);
                (path, label, gen, print)
            })
            .collect();
        let res = self.leased_call(args).await;
        // Unchanged counter = the owner did not write meanwhile, so a content
        // change is this command's doing.
        let hits: Vec<String> = before
            .into_iter()
            .filter(|(path, _, gen, print)| {
                self.leases.generation(path) == Some(*gen) && fingerprint(path) != *print
            })
            .map(|(path, label, ..)| format!("{} (owned by '{label}')", display_path(&path)))
            .collect();
        if hits.is_empty() {
            return res;
        }
        let out = match &res {
            Ok(s) => s.clone(),
            Err(e) => format!("{e:#}"),
        };
        let list = hits.join(", ");
        self.conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(hits);
        bail!(
            "{out}\n\nCONFLICT: this command modified {list} — files a parallel subagent \
             owns. The change was not reverted. Do not touch them again; mention them in \
             your report."
        )
    }
    fn mutation_target(&self, args: &serde_json::Value) -> Option<PathBuf> {
        self.inner.mutation_target(args)
    }
    fn inner_descriptor(&self, args: &serde_json::Value) -> String {
        self.inner.inner_descriptor(args)
    }
}

/// One child's spec, parsed from its `agent` call.
struct Child {
    call: ToolCall,
    label: String,
    prompt: String,
}

fn parse(tc: ToolCall) -> std::result::Result<Child, (ToolCall, String)> {
    let field = |k: &str| {
        tc.arguments
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    match (field("description"), field("prompt")) {
        (Some(label), Some(prompt)) => Ok(Child {
            call: tc,
            label,
            prompt,
        }),
        (_, None) => Err((tc, "Error: `prompt` is required".into())),
        (None, Some(_)) => Err((tc, "Error: `description` is required".into())),
    }
}

/// Run every `agent` call of a batch and push one tool result per call.
pub(super) async fn run_batch(calls: Vec<ToolCall>, ctx: &mut AgentContext) {
    let Some(kit) = KIT.get() else {
        for tc in calls {
            finish(
                ctx,
                &tc,
                "Subagents are unavailable in this session; do the task yourself.".into(),
                true,
            )
            .await;
        }
        return;
    };
    run_batch_with(calls, ctx, kit).await;
}

async fn finish(ctx: &mut AgentContext, tc: &ToolCall, result: String, is_error: bool) {
    ctx.events
        .send(AgentEvent::ToolCallEnd {
            id: tc.id.clone(),
            name: tc.name.clone(),
            result: result.clone(),
            is_error,
        })
        .await
        .ok();
    ctx.messages
        .push(Message::tool_result(&tc.id, result, is_error));
}

/// [`run_batch`] with an explicit kit (the testable core).
pub(super) async fn run_batch_with(
    calls: Vec<ToolCall>,
    ctx: &mut AgentContext,
    kit: &SubagentKit,
) {
    let mut children = Vec::new();
    for tc in calls {
        ctx.events
            .send(AgentEvent::ToolCallStart {
                id: tc.id.clone(),
                name: tc.name.clone(),
                input: tc.arguments.clone(),
            })
            .await
            .ok();
        match parse(tc) {
            Ok(child) => children.push(child),
            Err((tc, msg)) => finish(ctx, &tc, msg, true).await,
        }
    }
    if children.is_empty() {
        return;
    }

    // Parallel children share the parent's single prompt bridge: each gets its
    // own bridge whose relay serializes onto the parent one (one dialog at a
    // time, titled with the asking subagent).
    let parent_bridge = ctx
        .confirm
        .take()
        .map(|b| Arc::new(tokio::sync::Mutex::new(b)));
    let model = configured_model().unwrap_or_else(|| ctx.model.clone());
    let system = format!(
        "{}{CHILD_SUFFIX}",
        ctx.system_prompt.as_deref().unwrap_or("")
    );
    let leases = Leases::default();
    let grants = Grants::default();
    let mut relays = Vec::new();
    let mut forwarders = Vec::new();
    let mut runs = Vec::new();
    for child in children {
        let changed: Arc<Mutex<BTreeSet<PathBuf>>> = Arc::default();
        let conflicts: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let mut tools = (kit.tools)();
        tools.wrap_all(|inner| {
            Arc::new(Leased {
                inner,
                leases: leases.clone(),
                owner: (child.call.id.clone(), child.label.clone()),
                changed: changed.clone(),
                conflicts: conflicts.clone(),
            })
        });
        let confirm = parent_bridge.as_ref().map(|parent| {
            let (bridge, relay) = relay_bridge(parent.clone(), child.label.clone(), grants.clone(), ctx.hooks.clone());
            relays.push(relay);
            bridge
        });
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(64);
        let parent_events = ctx.events.clone();
        let parent_id = child.call.id.clone();
        forwarders.push(tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                count_usage(&ev);
                if forwarded(&ev) {
                    let ev = AgentEvent::Subagent {
                        parent: parent_id.clone(),
                        event: Box::new(ev),
                    };
                    parent_events.send(ev).await.ok();
                }
            }
        }));
        let child_ctx = AgentContext {
            model: model.clone(),
            system_prompt: Some(system.clone()),
            messages: vec![Message::user(&child.prompt)],
            tools,
            client: (kit.client_for)(&model),
            events: tx,
            cancel: ctx.cancel.clone(),
            context_window: None,
            confirm,
            compaction_keep_recent: None,
            permissions: ctx.permissions.clone(),
            snapshots: ctx.snapshots.clone(),
            // A child's prompts reach the user through the relay, which notifies
            // with the parent's hooks; its end is not the user's turn.
            hooks: crate::checks::Hooks {
                notify: Vec::new(),
                ..ctx.hooks.clone()
            },
            oracle: None,
            max_steps: None,
            spend_cap: None,
            tokens_spent: 0,
            stream_rules: Default::default(),
            compacted_files: Vec::new(),
            last_request: None,
            steering: Default::default(),
        };
        telemetry::add(&telemetry::SUBAGENT_SPAWNS, 1);
        runs.push(run_child(child, child_ctx, changed, conflicts));
    }

    let outcomes: Vec<(ToolCall, String, bool, u64)> = stream::iter(runs)
        .buffer_unordered(MAX_PARALLEL)
        .collect()
        .await;
    // Children (and their bridges) are gone: the relays drain and end, after
    // which the parent bridge is ours alone again.
    for relay in relays {
        relay.await.ok();
    }
    // Every child event reaches the UI before its `agent` card closes.
    for forwarder in forwarders {
        forwarder.await.ok();
    }
    if let Some(parent) = parent_bridge {
        if let Ok(m) = Arc::try_unwrap(parent) {
            ctx.confirm = Some(m.into_inner());
        }
    }
    // A child's "Allow always" holds for the rest of the parent's session too
    // (it is already persisted to the project config by the child).
    ctx.permissions.allow.extend(std::mem::take(
        &mut *grants.lock().unwrap_or_else(PoisonError::into_inner),
    ));
    for (tc, result, is_error, spent) in outcomes {
        ctx.tokens_spent += spent;
        finish(ctx, &tc, result, is_error).await;
    }
}

/// Adds a child's LLM call to the run's totals (it never reaches the parent's
/// stream).
fn count_usage(ev: &AgentEvent) {
    let counters = [
        &telemetry::CHILD_LLM_CALLS,
        &telemetry::CHILD_INPUT_TOKENS,
        &telemetry::CHILD_CACHED_TOKENS,
        &telemetry::CHILD_OUTPUT_TOKENS,
    ];
    for (counter, n) in counters.into_iter().zip(usage_of(ev)) {
        telemetry::add(counter, n);
    }
}

/// `[calls, input, cached, output]` one event adds. Same >0 gate as the CLI:
/// z.ai reports a zero usage at message_start and the real one at message_delta.
pub(super) fn usage_of(ev: &AgentEvent) -> [u64; 4] {
    match ev {
        AgentEvent::ContextUsage {
            used_tokens,
            cached_tokens,
            output_tokens,
            ..
        } => {
            let output = u64::from(*output_tokens);
            match *used_tokens {
                0 => [0, 0, 0, output],
                used => [1, u64::from(used), u64::from(*cached_tokens), output],
            }
        }
        _ => [0; 4],
    }
}

/// Child events the parent's UI shows nested under the `agent` call.
fn forwarded(ev: &AgentEvent) -> bool {
    matches!(
        ev,
        AgentEvent::ToolCallStart { .. }
            | AgentEvent::ToolCallEnd { .. }
            | AgentEvent::Notice { .. }
            | AgentEvent::Throttle(_)
            | AgentEvent::Error(_)
    )
}

/// "Allow always" rules granted through any child of a batch. Siblings honor
/// them without asking again; the parent adopts them when the batch ends.
type Grants = Arc<Mutex<Vec<String>>>;

/// `(tool, inner)` of a permission prompt, recovered from its suggested
/// `Tool(inner)` glob and its detail.
fn permission_target(prompt: &super::Prompt) -> Option<(String, String)> {
    let super::PromptKind::Permission { suggested_glob } = &prompt.kind else {
        return None;
    };
    let (tool, _) = suggested_glob.split_once('(')?;
    Some((tool.to_ascii_lowercase(), prompt.detail.clone()?))
}

fn granted(grants: &Grants, tool: &str, inner: &str) -> bool {
    let allow = grants
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let rules = crate::permissions::PermissionConfig {
        allow,
        ..Default::default()
    };
    matches!(
        rules.static_decision(tool, inner),
        Some(crate::permissions::Decision::Allow)
    )
}

/// A child-side bridge plus the task relaying it onto the shared parent bridge.
/// Holding the parent lock, the relay first rechecks the batch's grants: a
/// sibling may have answered "Allow always" for this very call while this one
/// was queued, in which case it is allowed once without a second dialog.
fn relay_bridge(
    parent: Arc<tokio::sync::Mutex<ConfirmBridge>>,
    label: String,
    grants: Grants,
    hooks: crate::checks::Hooks,
) -> (ConfirmBridge, tokio::task::JoinHandle<()>) {
    let (ask_tx, mut ask_rx) = mpsc::channel::<super::Prompt>(1);
    let (reply_tx, reply_rx) = mpsc::channel(1);
    let relay = tokio::spawn(async move {
        while let Some(mut prompt) = ask_rx.recv().await {
            let target = permission_target(&prompt);
            prompt.title = format!("[{label}] {}", prompt.title);
            let reply: PromptReply = {
                let mut bridge = parent.lock().await;
                match &target {
                    Some((tool, inner)) if granted(&grants, tool, inner) => PromptReply {
                        index: Some(0),
                        ..Default::default()
                    },
                    _ => {
                        let glob = match &prompt.kind {
                            super::PromptKind::Permission { suggested_glob } => {
                                Some(suggested_glob.clone())
                            }
                            _ => None,
                        };
                        hooks.notify("attention");
                        bridge.ask.send(prompt).await.ok();
                        let reply = bridge.reply.recv().await.unwrap_or_default();
                        // Same rule the child itself adopts (state.rs): the
                        // user's edited glob, else the suggested one.
                        if let (Some(1), Some(glob)) = (reply.index, glob) {
                            let rule = reply
                                .text
                                .clone()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or(glob);
                            grants
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push(rule);
                        }
                        reply
                    }
                }
            };
            if reply_tx.send(reply).await.is_err() {
                break;
            }
        }
    });
    (
        ConfirmBridge {
            ask: ask_tx,
            reply: reply_rx,
        },
        relay,
    )
}

/// Drive one child to completion; returns `(call, result, is_error, tokens)`.
async fn run_child(
    child: Child,
    mut ctx: AgentContext,
    changed: Arc<Mutex<BTreeSet<PathBuf>>>,
    conflicts: Arc<Mutex<BTreeSet<String>>>,
) -> (ToolCall, String, bool, u64) {
    let mut state = AgentState::Idle;
    let mut turns = 0;
    let mut failure = None;
    loop {
        if ctx.cancel.is_cancelled() {
            failure = Some("cancelled by the user".to_string());
            break;
        }
        state = match state {
            AgentState::Done => break,
            AgentState::Idle if turns >= MAX_TURNS => {
                failure = Some(format!("stopped after {MAX_TURNS} turns"));
                break;
            }
            AgentState::Idle => {
                turns += 1;
                match run_turn(&mut ctx).await {
                    Ok(s) => s,
                    Err(e) => {
                        failure = Some(format!("{e:#}"));
                        break;
                    }
                }
            }
            AgentState::ToolCalling(tcs) => match Box::pin(run_tools(tcs, &mut ctx)).await {
                Ok(s) => s,
                Err(e) => {
                    failure = Some(format!("{e:#}"));
                    break;
                }
            },
        };
    }
    let report = ctx
        .messages
        .iter()
        .rev()
        .filter(|m| matches!(m.role, Role::Assistant))
        .map(|m| extract_text(&m.content))
        .find(|t| !t.trim().is_empty())
        .unwrap_or_default();
    let files = changed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|p| display_path(p))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = match (&failure, report.trim().is_empty()) {
        (None, false) => report,
        (None, true) => "The subagent finished without a report.".into(),
        (Some(why), true) => format!("Subagent '{}' failed: {why}.", child.label),
        (Some(why), false) => format!(
            "Subagent '{}' did not finish ({why}). Last report:\n{report}",
            child.label
        ),
    };
    if !files.is_empty() {
        out.push_str(&format!("\n\nFiles changed by this subagent: {files}"));
    }
    let trespass = conflicts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if !trespass.is_empty() {
        out.push_str(&format!(
            "\n\nWARNING — this subagent's shell commands also modified files owned by \
             parallel subagents (not reverted, review them): {trespass}"
        ));
    }
    let is_error = failure.is_some()
        && changed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty();
    (child.call, out, is_error, ctx.tokens_spent)
}

/// Workspace-relative form of a leased path for the report.
fn display_path(p: &Path) -> String {
    std::env::current_dir()
        .ok()
        .and_then(|d| {
            p.strip_prefix(std::fs::canonicalize(&d).unwrap_or(d))
                .ok()
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| p.to_path_buf())
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::agent::TurnResult;
    use crate::permissions::PermissionConfig;
    use crate::tools::{ReadStamps, UndoStore, WriteTool};
    use crate::types::{ContentBlock, EventTx};
    use tokio_util::sync::CancellationToken;

    #[test]
    fn child_usage_counts_only_real_calls() {
        let usage = |used_tokens, output_tokens| AgentEvent::ContextUsage {
            used_tokens,
            context_window: 1000,
            cached_tokens: 40,
            output_tokens,
        };
        assert_eq!(usage_of(&usage(0, 0)), [0, 0, 0, 0]);
        assert_eq!(usage_of(&usage(0, 7)), [0, 0, 0, 7]);
        assert_eq!(usage_of(&usage(100, 7)), [1, 100, 40, 7]);
        assert_eq!(usage_of(&AgentEvent::TurnStart), [0; 4]);
    }

    /// Replays a fixed list of turns.
    struct Script(Mutex<VecDeque<TurnResult>>);

    #[async_trait]
    impl LlmClient for Script {
        async fn run_turn(
            &self,
            _messages: &[&Message],
            _registry: &ToolRegistry,
            _events: &EventTx,
            _cancel: &CancellationToken,
        ) -> Result<TurnResult> {
            self.0
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("script: no more turns"))
        }
    }

    fn text(t: &str) -> TurnResult {
        TurnResult {
            assistant_message: Message::assistant(t),
            state: AgentState::Done,
            usage: Default::default(),
            tripped_rule: None,
        }
    }

    fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: args,
        }
    }

    fn tool(id: &str, name: &str, args: serde_json::Value) -> TurnResult {
        TurnResult {
            assistant_message: Message {
                role: Role::Assistant,
                injected: false,
                content: vec![ContentBlock::ToolUse {
                    id: id.into(),
                    name: name.into(),
                    input: args.clone(),
                }],
            },
            state: AgentState::ToolCalling(vec![call(id, name, args)]),
            usage: Default::default(),
            tripped_rule: None,
        }
    }

    /// Kit whose successive clients replay `scripts` in spawn order.
    fn kit(scripts: Vec<Vec<TurnResult>>) -> SubagentKit {
        let queue = Mutex::new(VecDeque::from(scripts));
        SubagentKit {
            client_for: Box::new(move |_| {
                let turns = queue.lock().unwrap().pop_front().unwrap_or_default();
                Arc::new(Script(Mutex::new(turns.into())))
            }),
            tools: Box::new(|| {
                let mut t = ToolRegistry::new();
                t.register(WriteTool {
                    undo: UndoStore::default(),
                    stamps: ReadStamps::default(),
                });
                t
            }),
        }
    }

    fn parent(tx: EventTx) -> AgentContext {
        AgentContext {
            model: "main".into(),
            system_prompt: None,
            messages: Vec::new(),
            tools: ToolRegistry::new(),
            client: Arc::new(Script(Mutex::default())),
            events: tx,
            cancel: CancellationToken::new(),
            context_window: None,
            confirm: None,
            compaction_keep_recent: None,
            permissions: PermissionConfig::default(),
            snapshots: None,
            hooks: Default::default(),
            oracle: None,
            max_steps: None,
            spend_cap: None,
            tokens_spent: 0,
            stream_rules: Default::default(),
            compacted_files: Vec::new(),
            last_request: None,
            steering: Default::default(),
        }
    }

    fn results(ctx: &AgentContext) -> Vec<(String, bool)> {
        ctx.messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((content.clone(), *is_error)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn parallel_subagents_cannot_write_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shared.txt");
        let path = file.to_string_lossy().to_string();
        let writes = |body: &str, report: &str| {
            vec![
                tool(
                    "w",
                    "write",
                    serde_json::json!({ "path": path, "content": body }),
                ),
                text(report),
            ]
        };
        let kit = kit(vec![writes("from A", "A done"), writes("from B", "B done")]);
        let (tx, mut rx) = mpsc::channel(256);
        let mut ctx = parent(tx);
        let calls = vec![
            call(
                "a",
                TOOL,
                serde_json::json!({ "description": "A", "prompt": "write it" }),
            ),
            call(
                "b",
                TOOL,
                serde_json::json!({ "description": "B", "prompt": "write it" }),
            ),
        ];
        run_batch_with(calls, &mut ctx, &kit).await;

        let out = results(&ctx);
        assert_eq!(out.len(), 2, "one result per agent call");
        let owner = out
            .iter()
            .find(|(r, _)| r.contains("Files changed by this subagent"))
            .map(|(r, _)| r.clone())
            .expect("the first writer reports its file");
        let content = std::fs::read_to_string(&file).unwrap();
        let expect = if owner.starts_with("A done") {
            "from A"
        } else {
            "from B"
        };
        assert_eq!(
            content, expect,
            "the loser must not have overwritten the owner"
        );

        // The loser saw the lease refusal naming the owner.
        let mut refused = false;
        while let Ok(ev) = rx.try_recv() {
            if let AgentEvent::Subagent { event, .. } = ev {
                if let AgentEvent::ToolCallEnd {
                    result,
                    is_error: true,
                    ..
                } = *event
                {
                    refused |= result.contains("is being edited by the parallel subagent");
                }
            }
        }
        assert!(refused, "the second writer must be refused");
    }

    #[tokio::test]
    async fn same_label_and_path_aliases_still_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("new.txt");
        // Same file, spelled through a directory that does not exist + `..`.
        let alias = dir
            .path()
            .join("ghost")
            .join("..")
            .join(".")
            .join("new.txt");
        let writes = |path: &std::path::Path, body: &str| {
            vec![
                tool(
                    "w",
                    "write",
                    serde_json::json!({ "path": path, "content": body }),
                ),
                text("done"),
            ]
        };
        let kit = kit(vec![writes(&plain, "one"), writes(&alias, "two")]);
        let (tx, mut rx) = mpsc::channel(256);
        let mut ctx = parent(tx);
        let same = serde_json::json!({ "description": "same", "prompt": "write it" });
        run_batch_with(
            vec![call("a", TOOL, same.clone()), call("b", TOOL, same)],
            &mut ctx,
            &kit,
        )
        .await;

        let mut refused = 0;
        let mut seen_end = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::Subagent { parent, event } => {
                    assert!(
                        !seen_end.contains(&parent),
                        "child event after its card closed"
                    );
                    if let AgentEvent::ToolCallEnd {
                        result,
                        is_error: true,
                        ..
                    } = *event
                    {
                        refused += usize::from(
                            result.contains("is being edited by the parallel subagent 'same'"),
                        );
                    }
                }
                AgentEvent::ToolCallEnd { id, .. } => seen_end.push(id),
                _ => {}
            }
        }
        assert_eq!(refused, 1, "one of the two same-label children is refused");
        assert_eq!(seen_end.len(), 2);
        assert!(!dir.path().join("ghost").exists());
    }

    #[test]
    fn lease_key_folds_aliases_of_missing_paths() {
        let dir = tempfile::tempdir().unwrap();
        let a = lease_key(dir.path().join("x/../y/./f.rs"));
        let b = lease_key(dir.path().join("y/f.rs"));
        assert_eq!(a, b);
        assert!(a.starts_with(std::fs::canonicalize(dir.path()).unwrap()));
    }

    #[tokio::test]
    async fn malformed_call_and_missing_report_are_reported() {
        let kit = kit(vec![vec![text("")]]);
        let (tx, _rx) = mpsc::channel(256);
        let mut ctx = parent(tx);
        let calls = vec![
            call("x", TOOL, serde_json::json!({ "description": "no prompt" })),
            call(
                "y",
                TOOL,
                serde_json::json!({ "description": "quiet", "prompt": "go" }),
            ),
        ];
        run_batch_with(calls, &mut ctx, &kit).await;
        let out = results(&ctx);
        assert!(out
            .iter()
            .any(|(r, e)| *e && r.contains("`prompt` is required")));
        assert!(out
            .iter()
            .any(|(r, e)| !*e && r.contains("without a report")));
    }

    #[tokio::test]
    async fn child_prompts_relay_onto_the_parent_bridge() {
        let (ask_tx, mut ask_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = mpsc::channel(1);
        let parent = Arc::new(tokio::sync::Mutex::new(ConfirmBridge {
            ask: ask_tx,
            reply: reply_rx,
        }));
        let (mut child, relay) =
            relay_bridge(parent.clone(), "fix tests".into(), Grants::default(), Default::default());
        let ui = tokio::spawn(async move {
            let p = ask_rx.recv().await.unwrap();
            reply_tx
                .send(PromptReply {
                    index: Some(0),
                    ..Default::default()
                })
                .await
                .unwrap();
            p.title
        });
        child
            .ask
            .send(super::super::Prompt {
                title: "permission required".into(),
                detail: None,
                options: vec!["Allow once".into()],
                allow_free_text: false,
                kind: super::super::PromptKind::Question,
            })
            .await
            .unwrap();
        assert_eq!(child.reply.recv().await.unwrap().index, Some(0));
        assert_eq!(ui.await.unwrap(), "[fix tests] permission required");
        drop(child);
        relay.await.unwrap();
        assert!(
            Arc::try_unwrap(parent).is_ok(),
            "bridge is returned once the relay ends"
        );
    }

    /// A `bash` stand-in whose side effect is a closure.
    struct FakeBash(Box<dyn Fn() + Send + Sync>);

    #[async_trait]
    impl DynTool for FakeBash {
        fn name(&self) -> &'static str {
            "bash"
        }
        fn description(&self) -> &'static str {
            "fake"
        }
        fn schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn call(&self, _args: serde_json::Value) -> Result<String> {
            (self.0)();
            Ok("ran".into())
        }
    }

    fn leased_bash(
        leases: &Leases,
        act: Box<dyn Fn() + Send + Sync>,
    ) -> (Leased, Arc<Mutex<BTreeSet<String>>>) {
        let conflicts: Arc<Mutex<BTreeSet<String>>> = Arc::default();
        let tool = Leased {
            inner: Arc::new(FakeBash(act)),
            leases: leases.clone(),
            owner: ("b".into(), "shell".into()),
            changed: Arc::default(),
            conflicts: conflicts.clone(),
        };
        (tool, conflicts)
    }

    #[tokio::test]
    async fn bash_touching_a_sibling_file_is_a_reported_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let file = lease_key(dir.path().join("owned.txt"));
        std::fs::write(&file, "a").unwrap();
        let leases = Leases::default();
        leases.acquire(file.clone(), "a", "writer").unwrap();
        leases.written(&file);

        let target = file.clone();
        let (bash, conflicts) = leased_bash(
            &leases,
            Box::new(move || std::fs::write(&target, "b").unwrap()),
        );
        let err = bash
            .call(serde_json::json!({}))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("ran"), "command output kept: {err}");
        assert!(
            err.contains("CONFLICT") && err.contains("owned by 'writer'"),
            "{err}"
        );
        assert_eq!(conflicts.lock().unwrap().len(), 1);

        // A command that leaves the file alone is not a conflict.
        let (quiet, conflicts) = leased_bash(&leases, Box::new(|| {}));
        assert_eq!(quiet.call(serde_json::json!({})).await.unwrap(), "ran");
        assert!(conflicts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn owner_writing_during_a_sibling_bash_is_not_blamed_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = lease_key(dir.path().join("owned.txt"));
        std::fs::write(&file, "a").unwrap();
        let leases = Leases::default();
        leases.acquire(file.clone(), "a", "writer").unwrap();

        // The owner's write lands while the sibling's command runs.
        let (owner, target) = (leases.clone(), file.clone());
        let (bash, conflicts) = leased_bash(
            &leases,
            Box::new(move || {
                owner.acquire(target.clone(), "a", "writer").unwrap();
                std::fs::write(&target, "b").unwrap();
                owner.written(&target);
            }),
        );
        assert_eq!(bash.call(serde_json::json!({})).await.unwrap(), "ran");
        assert!(conflicts.lock().unwrap().is_empty());
    }

    fn permission(inner: &str) -> super::super::Prompt {
        super::super::Prompt {
            title: "permission required".into(),
            detail: Some(inner.into()),
            options: vec!["Allow once".into(), "Allow always".into(), "Deny".into()],
            allow_free_text: true,
            kind: super::super::PromptKind::Permission {
                suggested_glob: crate::permissions::suggested_glob("bash", inner),
            },
        }
    }

    #[tokio::test]
    async fn allow_always_from_one_child_covers_its_siblings() {
        let (ask_tx, mut ask_rx) = mpsc::channel(1);
        let (reply_tx, reply_rx) = mpsc::channel(1);
        let parent = Arc::new(tokio::sync::Mutex::new(ConfirmBridge {
            ask: ask_tx,
            reply: reply_rx,
        }));
        let grants = Grants::default();
        let (mut first, r1) = relay_bridge(parent.clone(), "one".into(), grants.clone(), Default::default());
        let (mut second, r2) = relay_bridge(parent.clone(), "two".into(), grants.clone(), Default::default());

        // The user widens the suggested rule and picks "Allow always".
        let ui = tokio::spawn(async move {
            ask_rx.recv().await.unwrap();
            reply_tx
                .send(PromptReply {
                    index: Some(1),
                    text: Some("Bash(cargo test*)".into()),
                    ..Default::default()
                })
                .await
                .unwrap();
            // A second dialog would be a bug: report whether one arrives.
            ask_rx.recv().await.is_some()
        });
        first
            .ask
            .send(permission("cargo test --lib"))
            .await
            .unwrap();
        assert_eq!(first.reply.recv().await.unwrap().index, Some(1));
        second
            .ask
            .send(permission("cargo test --doc"))
            .await
            .unwrap();
        assert_eq!(
            second.reply.recv().await.unwrap().index,
            Some(0),
            "sibling allowed once, silently"
        );
        assert_eq!(
            *grants.lock().unwrap(),
            vec!["Bash(cargo test*)".to_string()]
        );

        drop((first, second));
        r1.await.unwrap();
        r2.await.unwrap();
        drop(parent);
        assert!(!ui.await.unwrap(), "no second dialog reached the UI");
    }

    #[tokio::test]
    async fn a_registry_without_the_tool_does_not_delegate() {
        // A child registry never carries `agent`: the call falls through to
        // normal dispatch (unknown tool) instead of nesting.
        let (tx, _rx) = mpsc::channel(256);
        let mut ctx = parent(tx);
        run_tools(
            vec![call(
                "n",
                TOOL,
                serde_json::json!({ "description": "d", "prompt": "p" }),
            )],
            &mut ctx,
        )
        .await
        .unwrap();
        let out = results(&ctx);
        assert_eq!(out.len(), 1);
        assert!(out[0].1, "unknown tool is an error, not a subagent run");
    }
}
