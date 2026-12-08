//! Prompt suggestions: after a run, guess the next thing the user would type and
//! offer it as ghost text in the input box (Tab accepts). Opt-in via config
//! `suggestions.enabled`.
//!
//! No provider API is involved: it is one more ordinary `run_turn` over the same
//! system prompt, tools, notes and transcript (so a prompt cache keeps it cheap),
//! with a fixed instruction appended. The reply is then filtered by
//! [`clean`]; anything that is not a short, user-voiced next step is dropped.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::LlmClient;
use crate::tools::ToolRegistry;
use crate::types::{ContentBlock, Message, Role};

const PROMPT: &str = "\
[SUGGESTION MODE: Suggest what the user might naturally type next into this coding agent.]
FIRST: Look at the user's recent messages and original request.
Your job is to predict what THEY would type - not what you think they should do.
THE TEST: Would they think \"I was just about to type that\"?
EXAMPLES:
User asked \"fix the bug and run tests\", bug is fixed -> \"run the tests\"
After code written -> \"try it out\"
Assistant offers options -> suggest the one the user would likely pick, based on conversation
Assistant asks to continue -> \"yes\" or \"go ahead\"
Task complete, obvious follow-up -> \"commit this\" or \"push it\"
After error or misunderstanding -> silence (let them assess/correct)
Be specific: \"run the tests\" beats \"continue\".
NEVER SUGGEST:
- Evaluative (\"looks good\", \"thanks\")
- Questions (\"what about...?\")
- Assistant-voice (\"Let me...\", \"I'll...\", \"Here's...\")
- New ideas they didn't ask about
- The agent's own bookkeeping (working notes, task contract, plan, todo list, tools)
- Multiple sentences
Stay silent if the next step isn't obvious from what the user said.
Do not call any tool.
Format: 2-12 words, in the user's language, matching the user's style. Or nothing.
Reply with ONLY the suggestion, no quotes or explanation.";

/// Generate a suggestion for the conversation in `history`, or `None` when the
/// conversation is too young, the last turn did not end on an assistant reply,
/// the call fails or is cancelled, the model reached for a tool, or the reply
/// does not pass [`clean`]. Never retried: a missed suggestion costs nothing.
pub async fn suggest(
    client: Arc<dyn LlmClient>,
    system_prompt: &str,
    history: &[Message],
    tools: &ToolRegistry,
    cancel: &CancellationToken,
) -> Option<String> {
    let assistant_turns = history.iter().filter(|m| m.role == Role::Assistant).count();
    if assistant_turns < 2 || history.last()?.role != Role::Assistant {
        return None;
    }
    // Same prefix as the agent's own turn (system, notes, transcript) so the
    // provider's prompt cache covers everything but the appended instruction.
    let system = Message::system(system_prompt);
    let notes = super::state::note_messages(tools);
    let ask = Message::injected(PROMPT);
    let messages: Vec<&Message> = std::iter::once(&system)
        .chain(notes.iter())
        .chain(history.iter())
        .chain(std::iter::once(&ask))
        .collect();
    // Stream events (chunks, usage) belong to no UI: drain and drop them.
    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let result = client.run_turn(&messages, tools, &tx, cancel).await;
    drop(tx);
    drain.await.ok();
    let reply = result.ok()?.assistant_message;
    if cancel.is_cancelled()
        || reply
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
    {
        return None;
    }
    clean(&crate::types::extract_text(&reply.content))
}

/// Normalize a raw model reply into a suggestion, or reject it.
pub fn clean(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    for tag in ["suggestion", "response", "output", "answer"] {
        if let Some(inner) = s
            .strip_prefix(&format!("<{tag}>"))
            .and_then(|r| r.strip_suffix(&format!("</{tag}>")))
        {
            s = inner.trim();
        }
    }
    let lower = s.to_lowercase();
    for label in ["suggestion:", "suggested reply:", "suggested prompt:", "reply:"] {
        if lower.starts_with(label) {
            s = s[label.len()..].trim();
            break;
        }
    }
    let s = s.trim_matches(|c| matches!(c, '"' | '\'' | '`' | '“' | '”')).trim();
    let lower = s.to_lowercase();
    let words = s.split_whitespace().count();

    let meta = lower == "done"
        || lower.starts_with("nothing")
        || lower.starts_with("no suggestion")
        || lower.contains("silence")
        || lower.contains("stay silent")
        || (s.starts_with('(') && s.ends_with(')'))
        || (s.starts_with('[') && s.ends_with(']'));
    let error = ["api error", "prompt is too long", "request timed out", "invalid api key"]
        .iter()
        .any(|p| lower.starts_with(p));
    let labelled = s
        .split_once(": ")
        .is_some_and(|(head, _)| !head.is_empty() && head.chars().all(char::is_alphanumeric));
    let one_word_ok = s.starts_with('/')
        || [
            "yes", "yeah", "ok", "okay", "sure", "push", "commit", "deploy", "stop", "continue",
            "no", "si", "sì", "procedi", "continua", "vai",
        ]
        .contains(&lower.trim_end_matches(['.', '!']));
    let shape_bad = s.is_empty()
        || s.chars().count() >= 100
        || words > 12
        || (words < 2 && !one_word_ok)
        || s.contains('\n')
        || s.contains('*')
        || multiple_sentences(s);
    let evaluative = [
        "thanks", "thank you", "looks good", "sounds good", "that works", "nice", "great",
        "perfect", "makes sense", "awesome", "excellent", "grazie", "perfetto", "ottimo",
    ]
    .iter()
    .any(|w| lower.contains(w));
    let assistant_voice = [
        "let me", "i'll", "i've", "i'm", "i can", "i would", "i think", "here's", "here is",
        "here are", "you can", "you should", "you could", "sure,", "of course", "certainly",
        "lascia che", "ecco", "posso", "puoi",
    ]
    .iter()
    .any(|p| lower.starts_with(p));
    // The agent's internal state (injected notes/contract, todo tool) is in the
    // prompt for cache reasons only; a user never asks to tend it.
    let bookkeeping = ["working notes", "task contract", "todo list", "note tool"]
        .iter()
        .any(|w| lower.contains(w));

    (!(meta || error || labelled || shape_bad || evaluative || assistant_voice || bookkeeping))
        .then(|| s.to_string())
}

/// `.`/`!`/`?` followed by whitespace and an uppercase letter — a second sentence.
fn multiple_sentences(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    chars.windows(3).any(|w| {
        matches!(w[0], '.' | '!' | '?') && w[1].is_whitespace() && w[2].is_uppercase()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_short_user_voiced_steps() {
        assert_eq!(clean("run the tests").as_deref(), Some("run the tests"));
        assert_eq!(clean("  \"commit this\" ").as_deref(), Some("commit this"));
        assert_eq!(clean("<suggestion>try it out</suggestion>").as_deref(), Some("try it out"));
        assert_eq!(clean("Suggestion: push it").as_deref(), Some("push it"));
        assert_eq!(clean("yes").as_deref(), Some("yes"));
        assert_eq!(clean("procedi").as_deref(), Some("procedi"));
        assert_eq!(clean("/compact").as_deref(), Some("/compact"));
        assert_eq!(clean("lancia i test").as_deref(), Some("lancia i test"));
        assert_eq!(clean("add release notes").as_deref(), Some("add release notes"));
    }

    #[test]
    fn drops_everything_else() {
        for bad in [
            "",
            "done",
            "Nothing to suggest",
            "(silence)",
            "[no suggestion]",
            "fix",
            "API Error: 529",
            "Next: run the tests",
            "looks good, thanks",
            "perfetto grazie",
            "Now update the working notes to reflect it's done.",
            "update the todo list",
            "Let me run the tests",
            "Here's the next step",
            "run the tests. Then commit them",
            "run the tests\ncommit",
            "**run the tests**",
            "one two three four five six seven eight nine ten eleven twelve thirteen",
        ] {
            assert_eq!(clean(bad), None, "{bad:?} should be dropped");
        }
        assert_eq!(clean(&"a ".repeat(60)), None);
    }

    /// Replies with a fixed message and records what it was sent.
    struct Fixed {
        reply: Message,
        seen: std::sync::Mutex<Vec<Message>>,
    }

    #[async_trait::async_trait]
    impl LlmClient for Fixed {
        async fn run_turn(
            &self,
            messages: &[&Message],
            _registry: &ToolRegistry,
            _events: &crate::types::EventTx,
            _cancel: &CancellationToken,
        ) -> anyhow::Result<crate::agent::TurnResult> {
            *self.seen.lock().unwrap() = messages.iter().copied().cloned().collect();
            Ok(crate::agent::TurnResult {
                assistant_message: self.reply.clone(),
                state: crate::types::AgentState::Done,
                usage: Default::default(),
                tripped_rule: None,
            })
        }
    }

    fn history() -> Vec<Message> {
        vec![
            Message::user("fix the bug and run tests"),
            Message::assistant("fixed"),
            Message::user("ok"),
            Message::assistant("done, want me to run the tests?"),
        ]
    }

    #[tokio::test]
    async fn appends_instruction_after_the_transcript() {
        let client = Arc::new(Fixed {
            reply: Message::assistant("run the tests"),
            seen: Default::default(),
        });
        let got = suggest(
            client.clone(),
            "SYS",
            &history(),
            &ToolRegistry::new(),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(got.as_deref(), Some("run the tests"));
        let seen = client.seen.lock().unwrap();
        assert_eq!(seen.len(), 6); // system + 4 history + instruction
        assert_eq!(seen[0].role, Role::System);
        let last = crate::types::extract_text(&seen[5].content);
        assert!(last.starts_with("[SUGGESTION MODE"));
    }

    #[tokio::test]
    async fn skips_young_conversations_and_tool_calls() {
        let reg = ToolRegistry::new();
        let ct = CancellationToken::new();
        let text = Arc::new(Fixed {
            reply: Message::assistant("run the tests"),
            seen: Default::default(),
        });
        let young = &history()[..2];
        assert_eq!(suggest(text.clone(), "S", young, &reg, &ct).await, None);
        assert!(text.seen.lock().unwrap().is_empty(), "no call for a young chat");

        let tool = Arc::new(Fixed {
            reply: Message::assistant_with_tools(vec![crate::types::ToolCall {
                id: "t".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
            }]),
            seen: Default::default(),
        });
        assert_eq!(suggest(tool, "S", &history(), &reg, &ct).await, None);
    }
}
