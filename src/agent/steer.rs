//! Mid-run user input ("steering"): messages the human types while the agent is
//! still working, delivered at the next point where the provider APIs accept a
//! user message.
//!
//! No provider lets a message enter an open stream, so delivery happens only
//! between LLM calls: after a tool batch (the text rides after the tool results —
//! Anthropic requires `tool_result` blocks first) or when the model was about to
//! finish (the run continues instead of ending). [`Steering::interrupt`] also
//! aborts the LLM stream in flight; the partial generation is dropped (a partial
//! Anthropic thinking block carries no signature and could not be resent) and
//! the turn restarts with the correction. Running tools are never interrupted:
//! every `tool_use` still gets its `tool_result`.

use std::sync::{Arc, Mutex, PoisonError};

use tokio_util::sync::CancellationToken;

/// Shared handle between a front-end (producer) and the agent loop (consumer).
/// Cheap to clone; all clones address the same inbox.
#[derive(Clone, Default)]
pub struct Steering {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    pending: Vec<String>,
    /// Cancels the LLM stream of the turn in flight, if one is open.
    stream: Option<CancellationToken>,
}

impl Steering {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queue `text` for the next delivery point; the current step finishes first.
    pub fn push(&self, text: impl Into<String>) {
        self.lock().pending.push(text.into());
    }

    /// Queue `text` and abort the LLM stream in flight so the correction lands
    /// now. With tools running instead, this degrades to [`Steering::push`].
    pub fn interrupt(&self, text: impl Into<String>) {
        let mut inner = self.lock();
        inner.pending.push(text.into());
        if let Some(token) = &inner.stream {
            token.cancel();
        }
    }

    /// Drain everything queued. Front-ends call this after a run ends to recover
    /// a message that arrived too late to be delivered.
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().pending)
    }

    pub fn has_pending(&self) -> bool {
        !self.lock().pending.is_empty()
    }

    /// A token for one LLM stream: cancelled by the run's token or by
    /// [`Steering::interrupt`]. Pending messages are kept.
    pub(crate) fn open_stream(&self, run: &CancellationToken) -> CancellationToken {
        let token = run.child_token();
        self.lock().stream = Some(token.clone());
        token
    }

    pub(crate) fn close_stream(&self) {
        self.lock().stream = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupt_cancels_only_the_open_stream() {
        let s = Steering::default();
        let run = CancellationToken::new();
        // No stream open: interrupt only queues.
        s.interrupt("a");
        let stream = s.open_stream(&run);
        assert!(!stream.is_cancelled());
        s.push("b");
        assert!(!stream.is_cancelled(), "push never aborts");
        s.interrupt("c");
        assert!(stream.is_cancelled());
        assert!(!run.is_cancelled(), "the run itself keeps going");
        s.close_stream();
        assert!(s.has_pending());
        assert_eq!(s.take(), ["a", "b", "c"]);
        assert!(!s.has_pending());
    }

    #[test]
    fn run_cancel_reaches_the_stream_token() {
        let s = Steering::default();
        let run = CancellationToken::new();
        let stream = s.open_stream(&run);
        run.cancel();
        assert!(stream.is_cancelled());
    }
}
