//! Experimental, opt-in semantic retry detector used by the benchmark.
//!
//! Only an allowlisted command name and a coarse error category leave the
//! process. Command arguments, tool output, and user text are never sent.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::types::{ContentBlock, Message};

const URL: &str = "https://api.typesafe.ai/v1/systemone";
const THRESHOLD: f64 = 0.90;

pub(super) struct LoopDetector {
    client: reqwest::Client,
    key: String,
    last_result_id: Option<String>,
}

/// The transmitted tool/command labels come from finite allowlists, rather
/// than from arbitrary tool names or command text in the transcript.
fn tool_label(name: &str, input: &Value) -> &'static str {
    match name {
        "bash" => match input
            .get("command")
            .and_then(Value::as_str)
            .and_then(|s| s.split_whitespace().next())
            .unwrap_or("")
        {
            "cargo" => "bash:cargo",
            "git" => "bash:git",
            "rg" => "bash:rg",
            "python" | "python3" => "bash:python",
            "npm" => "bash:npm",
            "pytest" => "bash:pytest",
            "ls" => "bash:ls",
            "cat" => "bash:cat",
            _ => "bash:other",
        },
        "read" => "read",
        "grep" => "grep",
        "glob" => "glob",
        "edit" => "edit",
        "write" => "write",
        "verify" => "verify",
        _ => "other",
    }
}

fn error_category(text: &str) -> &'static str {
    let text = text.to_ascii_lowercase();
    if text.contains("timeout") || text.contains("timed out") {
        "timeout"
    } else if text.contains("assertion") || text.contains("test failed") {
        "test_failure"
    } else if text.contains("could not compile") || text.contains("error[e") {
        "compilation"
    } else if text.contains("permission denied") {
        "permission"
    } else if text.contains("not found") || text.contains("no such file") {
        "not_found"
    } else {
        "other"
    }
}

/// `bash` returns nonzero exits as an `Ok` result with a final status line.
/// That footer is indistinguishable from identical text printed by a
/// successful command, so it remains a best-effort signal, not proof of exit.
fn failed_result(tool: &str, content: &str, is_error: bool) -> bool {
    if is_error {
        return true;
    }
    if !tool.starts_with("bash:") {
        return false;
    }
    let Some(last) = content.lines().last() else {
        return false;
    };
    if let Some(code) = last.strip_prefix("exit code: ") {
        return code.parse::<i32>().is_ok_and(|code| code != 0);
    }
    last.strip_prefix("killed by signal ")
        .and_then(|signal| signal.parse::<u32>().ok())
        .is_some_and(|signal| signal > 0)
}

/// Returns only a trailing run of three failures, never raw arguments/results.
fn candidate(messages: &[Message]) -> Option<(String, Value)> {
    let mut calls = HashMap::new();
    let mut results = Vec::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse { id, name, input } => {
                    calls.insert(id.as_str(), tool_label(name, input));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    if let Some(tool) = calls.get(tool_use_id.as_str()) {
                        results.push((
                            tool_use_id.as_str(),
                            *tool,
                            failed_result(tool, content, *is_error),
                            error_category(content),
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    let tail = results.get(results.len().checked_sub(3)?..)?;
    if tail.iter().any(|item| !item.2) {
        return None;
    }
    let trace: Vec<_> = tail
        .iter()
        .map(|(_, tool, _, error)| json!({"tool": tool, "is_error": true, "error_category": error}))
        .collect();
    Some((tail.last()?.0.to_owned(), json!({"trace": trace})))
}

impl LoopDetector {
    pub(super) fn from_env() -> Option<Self> {
        if std::env::var("SIRBONE_JEV_LOOPS").ok().as_deref() != Some("1") {
            return None;
        }
        let key = std::env::var("TYPESAFE_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty())?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .ok()?;
        Some(Self {
            client,
            key,
            last_result_id: None,
        })
    }

    pub(super) async fn nudge(&mut self, messages: &mut [Message]) {
        // The existing deterministic guard already intervenes in this case.
        if super::policy::stuck_tool(messages).is_some() {
            return;
        }
        let Some((last_id, state)) = candidate(messages) else {
            return;
        };
        if self.last_result_id.as_deref() == Some(&last_id) {
            return;
        }
        self.last_result_id = Some(last_id);
        let payload = json!({
            "model": "jev-1.13.0",
            "state": state,
            "questions": {"q": {"type":"noul", "instructions":
                "Do these failed attempts indicate the agent is stuck repeating the same strategy without meaningful progress? Only answer yes when strongly supported; coarse labels omit details."}}
        });
        let start = Instant::now();
        let response = self
            .client
            .post(URL)
            .bearer_auth(&self.key)
            .json(&payload)
            .send()
            .await;
        let (body, status) = match response {
            Ok(response) if response.status().is_success() => {
                match response.json::<Value>().await {
                    Ok(body) => (Some(body), "ok"),
                    Err(_) => (None, "invalid_json"),
                }
            }
            Ok(_) => (None, "http_error"),
            Err(_) => (None, "network_error"),
        };
        let input = body
            .as_ref()
            .and_then(|b| b.pointer("/usage/input_tokens"))
            .and_then(Value::as_u64);
        let output = body
            .as_ref()
            .and_then(|b| b.pointer("/usage/output_tokens"))
            .and_then(Value::as_u64);
        let score = body
            .as_ref()
            .and_then(|b| b.pointer("/answers/q/noul"))
            .and_then(Value::as_f64);
        eprintln!("[jev_usage] calls=1 elapsed_ms={} input_tokens={} output_tokens={} status={} triggered={}",
            start.elapsed().as_millis(), input.map_or_else(|| "unknown".into(), |n| n.to_string()),
            output.map_or_else(|| "unknown".into(), |n| n.to_string()), status,
            score.is_some_and(|s| s >= THRESHOLD) as u8);
        if score.is_some_and(|s| s >= THRESHOLD) {
            if let Some(ContentBlock::ToolResult { content, .. }) =
                messages.last_mut().and_then(|m| m.content.last_mut())
            {
                content.push_str("\n\n[system] Recent failed tool calls may indicate a repeated approach. Reassess the errors and consider a different diagnostic before retrying.");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Role, ToolCall};

    #[test]
    fn bash_footer_nonzero_is_failed_and_success_is_not() {
        assert!(failed_result("bash:cargo", "error\nexit code: 101", false));
        assert!(failed_result("bash:other", "killed by signal 9", false));
        assert!(failed_result("bash:other", "timeout", true));
        assert!(!failed_result("bash:cargo", "tests passed", false));
        assert!(!failed_result("bash:cargo", "exit code: 0", false));
        assert!(!failed_result(
            "bash:cargo",
            "exit code: 2\nmore output",
            false
        ));
        assert!(!failed_result("read", "exit code: 1", false));
    }

    #[test]
    fn three_nonzero_bash_results_form_a_candidate() {
        let mut messages = Vec::new();
        for i in 0..3 {
            messages.push(Message::assistant_with_tools(vec![ToolCall {
                id: i.to_string(),
                name: "bash".into(),
                arguments: json!({"command":"cargo test private"}),
            }]));
            messages.push(Message {
                role: Role::User,
                injected: false,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: i.to_string(),
                    content: "assertion private\nexit code: 101".into(),
                    is_error: false,
                }],
            });
        }
        assert!(candidate(&messages).is_some());
        if let ContentBlock::ToolResult { content, .. } =
            &mut messages.last_mut().unwrap().content[0]
        {
            *content = "tests passed".into();
        }
        assert!(candidate(&messages).is_none());
    }

    #[test]
    fn only_allowlisted_metadata_is_sent_and_success_breaks_streak() {
        let mut messages = Vec::new();
        for i in 0..3 {
            messages.push(Message::assistant_with_tools(vec![ToolCall {
                id: i.to_string(),
                name: "bash".into(),
                arguments: json!({"command":"cargo test SECRET_KEY=private"}),
            }]));
            messages.push(Message {
                role: Role::User,
                injected: false,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: i.to_string(),
                    content: "assertion private secret".into(),
                    is_error: true,
                }],
            });
        }
        let (_, state) = candidate(&messages).unwrap();
        let sent = state.to_string();
        assert!(!sent.contains("SECRET"));
        assert!(!sent.contains("private"));
        assert!(sent.contains("bash:cargo"));
        if let ContentBlock::ToolResult { is_error, .. } =
            &mut messages.last_mut().unwrap().content[0]
        {
            *is_error = false;
        }
        assert!(candidate(&messages).is_none());
    }
}
