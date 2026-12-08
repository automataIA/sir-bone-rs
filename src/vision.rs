//! Whether the active model reads images — measured on the live endpoint, never
//! guessed from the model's name.
//!
//! No provider says so up front: z.ai's `/models` lists bare ids on both its
//! OpenAI and its Anthropic surface, and a text model behind the Anthropic
//! surface takes an image block without an error and answers anyway. So the
//! first time an image is about to go out, [`supported`] shows the model two
//! solid-colour squares and checks that it names both colours. The verdict is
//! kept per endpoint and model in `~/.sirbone/vision.json`; a probe that could
//! not run (network, quota, a rejected request) is reported and not stored.
//!
//! `--vision` / `SIRBONE_VISION` decide without a probe, either way.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, Result};
use base64::Engine as _;
use tokio_util::sync::CancellationToken;

use crate::agent::LlmClient;
use crate::tools::ToolRegistry;
use crate::types::{extract_text, ContentBlock, Message, Role};

/// Colours a probe square can be, under the name the model must answer with.
const COLOURS: [(&str, [u8; 3]); 4] = [
    ("red", [220, 30, 30]),
    ("green", [30, 160, 30]),
    ("blue", [30, 60, 220]),
    ("yellow", [240, 220, 20]),
];

/// Side of the probe square in pixels. z.ai silently drops a 32×32 image and
/// the model then answers blind; 256×256 was read on every surface tried.
const SIDE: u32 = 256;

/// One probe request may not hold the turn longer than this.
const TIMEOUT: Duration = Duration::from_secs(90);

struct Probe {
    client: Arc<dyn LlmClient>,
    endpoint: String,
    declared: Option<bool>,
}

static PROBE: OnceLock<Probe> = OnceLock::new();

/// Record the client to probe with, the endpoint that keys its verdicts, and
/// what the user declared with `--vision` (which then skips the probe). First
/// call wins.
pub fn install(client: Arc<dyn LlmClient>, endpoint: impl Into<String>, declared: Option<bool>) {
    let _ = PROBE.set(Probe {
        client,
        endpoint: endpoint.into(),
        declared,
    });
}

/// What the user declared, for a front-end that must answer before any image
/// exists (ACP's `promptCapabilities`).
pub fn declared() -> Option<bool> {
    PROBE.get().and_then(|p| p.declared)
}

/// Whether `model`, the client's active model, reads images: the declared
/// value, else the stored verdict, else a probe run now and stored. An `Err`
/// means the probe could not run; nothing is stored, so the next image retries.
pub async fn supported(model: &str) -> Result<bool> {
    let Some(p) = PROBE.get() else {
        return Ok(false);
    };
    if let Some(d) = p.declared {
        return Ok(d);
    }
    let key = format!("{} {model}", p.endpoint);
    if let Some(&v) = load().get(&key) {
        return Ok(v);
    }
    let v = probe(p.client.as_ref()).await?;
    let mut all = load();
    all.insert(key, v);
    save(&all);
    Ok(v)
}

/// Show two squares of different, randomly chosen colours; the model reads
/// images only if it names both. Two rounds keep a blind lucky guess at 1/12.
async fn probe(client: &dyn LlmClient) -> Result<bool> {
    let mut r = [0u8; 2];
    getrandom::fill(&mut r).context("OS randomness unavailable")?;
    let first = usize::from(r[0]) % COLOURS.len();
    let second = (first + 1 + usize::from(r[1]) % (COLOURS.len() - 1)) % COLOURS.len();
    for colour in [first, second] {
        if !names(client, colour).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// One round: does the model name the colour of a square filled with it?
async fn names(client: &dyn LlmClient, colour: usize) -> Result<bool> {
    let (name, rgb) = COLOURS[colour];
    let ask = Message {
        role: Role::User,
        injected: false,
        content: vec![
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: square(rgb)?,
            },
            ContentBlock::Text {
                text: "What colour fills this image? Answer with one word.".into(),
            },
        ],
    };
    // Stream events belong to no UI: drain and drop them.
    let (tx, mut rx) = tokio::sync::mpsc::channel(256);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let turn = tokio::time::timeout(
        TIMEOUT,
        client.run_turn(&[&ask], &ToolRegistry::new(), &tx, &CancellationToken::new()),
    )
    .await;
    drop(tx);
    drain.await.ok();
    let reply = turn.context("image probe timed out")??.assistant_message;
    Ok(said(&extract_text(&reply.content), name))
}

/// `answer` names `colour` and no other probe colour.
fn said(answer: &str, colour: &str) -> bool {
    let lower = answer.to_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !c.is_alphabetic()).collect();
    COLOURS
        .iter()
        .all(|(n, _)| words.contains(n) == (*n == colour))
}

/// A `SIDE`×`SIDE` PNG filled with `rgb`, base64-encoded.
fn square(rgb: [u8; 3]) -> Result<String> {
    let pixels = rgb.repeat((SIDE * SIDE) as usize);
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, SIDE, SIDE);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&pixels)?;
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(png_bytes))
}

/// `~/.sirbone/vision.json`, if HOME is set.
fn path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".sirbone").join("vision.json"))
}

fn load() -> BTreeMap<String, bool> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Best-effort: an unwritable cache only means the next session probes again.
fn save(all: &BTreeMap<String, bool>) {
    let (Some(p), Ok(s)) = (path(), serde_json::to_string_pretty(all)) else {
        return;
    };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::TurnResult;
    use crate::types::{AgentState, EventTx};

    /// Answers the probe like a model that sees (`sees`) or one that does not.
    struct Model {
        sees: bool,
    }

    #[async_trait::async_trait]
    impl LlmClient for Model {
        async fn run_turn(
            &self,
            messages: &[&Message],
            _registry: &ToolRegistry,
            _events: &EventTx,
            _cancel: &CancellationToken,
        ) -> Result<TurnResult> {
            let answer = match (self.sees, &messages[0].content[0]) {
                (true, ContentBlock::Image { data, .. }) => colour_of(data),
                _ => "White",
            };
            Ok(TurnResult {
                assistant_message: Message::assistant(answer),
                state: AgentState::Done,
                usage: Default::default(),
                tripped_rule: None,
            })
        }
    }

    /// Decode a probe square and name its colour, as a seeing model would.
    fn colour_of(b64: &str) -> &'static str {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("base64");
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .expect("png");
        let mut buf = vec![0; reader.output_buffer_size().expect("size")];
        let info = reader.next_frame(&mut buf).expect("frame");
        assert_eq!((info.width, info.height), (SIDE, SIDE));
        COLOURS
            .iter()
            .find(|(_, rgb)| buf[..3] == rgb[..])
            .map(|(n, _)| *n)
            .expect("probe colour")
    }

    #[tokio::test]
    async fn a_model_that_names_both_colours_reads_images() {
        assert!(probe(&Model { sees: true }).await.expect("probe"));
    }

    #[tokio::test]
    async fn a_model_that_answers_blind_does_not() {
        assert!(!probe(&Model { sees: false }).await.expect("probe"));
    }

    #[test]
    fn an_answer_counts_only_when_it_names_the_one_colour() {
        assert!(said("Green", "green"));
        assert!(said("The image is **blue**.", "blue"));
        assert!(!said("White", "red"));
        assert!(!said("red or green", "red"));
        assert!(!said("greenish", "green"));
    }
}
