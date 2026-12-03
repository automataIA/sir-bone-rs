//! Session-scoped image attachments.
//!
//! One ingest path for every front-end (TUI Ctrl-V, REPL `/attach` and `/paste`,
//! the VS Code webview via `--image`): bytes land in a directory next to the
//! session JSONL, and the turn that follows carries them as `ContentBlock::Image`.
//!
//! Attachments live beside the session, not in the project tree: a screenshot in
//! the workspace would show up in `git status`, in `glob`, and in `code_map`. And
//! not in `/tmp` either — sessions are resumable, so the file has to outlive the
//! boot that created it.
//!
//! Whether the model can actually *see* the image is a mechanical property of the
//! endpoint, not something the prompt negotiates: `set_vision_supported` records
//! what `main` resolved — inferred for Anthropic, declared with `--vision` on an
//! OpenAI-compatible endpoint — and every front-end warns off the same fact.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{bail, Context as _, Result};

use crate::types::ContentBlock;

/// Refuse anything past this. Anthropic rejects oversized images anyway, and a
/// stray clipboard bitmap should not silently push a session into the hundreds
/// of megabytes.
const MAX_BYTES: usize = 5 * 1024 * 1024;

static VISION_SUPPORTED: OnceLock<bool> = OnceLock::new();

/// Record whether the active endpoint really reads images (resolved in `main`
/// from the provider and base URL). First write wins.
pub fn set_vision_supported(ok: bool) {
    let _ = VISION_SUPPORTED.set(ok);
}

/// True when the active endpoint reads images. Defaults to `false`, so a caller
/// that never resolved a provider warns instead of promising vision.
pub fn vision_supported() -> bool {
    *VISION_SUPPORTED.get().unwrap_or(&false)
}

/// The warning shown when an image is attached to an endpoint that ignores it.
pub const NO_VISION_WARNING: &str =
    "attached, but the active model is not known to read images — it may ignore or \
     hallucinate it; set SIRBONE_VISION=1 (or --vision) if this endpoint does read images";

/// Whether `model` behind `base_url` reads images, when nothing was declared.
///
/// Only cases verified against the live endpoint are inferred; everything else
/// is `false` and left to `SIRBONE_VISION`. The official Anthropic API reads
/// images. On z.ai (its OpenAI and Anthropic surfaces, Coding Plan included)
/// the GLM vision family does — the `…v` models (`glm-4.6v`, `glm-5v-turbo`)
/// and the natively multimodal `glm-5.3-flash` — while the text GLMs accept the
/// block and hallucinate, which is why this is decided per model.
pub fn infer_vision(base_url: &str, model: &str) -> bool {
    let Some(host) = url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
    else {
        return false;
    };
    // Match the host, not a substring, so a proxy whose name merely contains a
    // known domain doesn't inherit its capability.
    let on = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    if on("api.anthropic.com") {
        return true;
    }
    if !(on("z.ai") || on("bigmodel.cn")) {
        return false;
    }
    let m = model.to_ascii_lowercase();
    let version = m
        .strip_prefix("glm-")
        .and_then(|rest| rest.split('-').next())
        .unwrap_or("");
    version.ends_with('v') || m.starts_with("glm-5.3-flash")
}

/// One stored image, owned by the session that ingested it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Short human-facing label (`image_1`), assigned by the front-end.
    pub label: String,
    pub path: PathBuf,
    pub media_type: String,
    pub bytes: usize,
    /// Pixel size when known — clipboard images always, files never (no decode).
    pub dimensions: Option<(u32, u32)>,
}

impl Attachment {
    /// `image_1 · 1440×900 · 214 KB`
    pub fn describe(&self) -> String {
        let size = format!("{} KB", self.bytes.div_ceil(1024));
        match self.dimensions {
            Some((w, h)) => format!("{} · {w}×{h} · {size}", self.label),
            None => format!("{} · {size}", self.label),
        }
    }

    /// Base64-encode for the wire. Reads from disk so the bytes are never held
    /// twice: the file is the attachment, the block is a projection of it.
    pub fn to_block(&self) -> Result<ContentBlock> {
        use base64::Engine as _;
        let data = std::fs::read(&self.path)
            .with_context(|| format!("reading attachment {}", self.path.display()))?;
        Ok(ContentBlock::Image {
            media_type: self.media_type.clone(),
            data: base64::engine::general_purpose::STANDARD.encode(&data),
        })
    }
}

/// Attachment directory for a session JSONL path: `<session>.attachments/`.
pub fn dir_for(session_path: &Path) -> PathBuf {
    let mut name = session_path.file_stem().unwrap_or_default().to_os_string();
    name.push(".attachments");
    session_path.with_file_name(name)
}

fn media_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "image/png",
    }
}

/// Content-addressed name, so pasting the same screenshot twice stores one file.
/// Not a security boundary — just deduplication within a session.
fn digest(bytes: &[u8]) -> String {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    format!("{:016x}", h.finish())
}

fn write_once(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating attachment dir {}", dir.display()))?;
    let path = dir.join(name);
    if !path.exists() {
        std::fs::write(&path, bytes)
            .with_context(|| format!("writing attachment {}", path.display()))?;
    }
    Ok(path)
}

/// Copy an image file into the session store.
pub fn save_file(dir: &Path, label: impl Into<String>, src: &Path) -> Result<Attachment> {
    let bytes = std::fs::read(src).with_context(|| format!("reading image {}", src.display()))?;
    if bytes.len() > MAX_BYTES {
        bail!(
            "image is {} MB — the limit is {} MB",
            bytes.len() / (1024 * 1024),
            MAX_BYTES / (1024 * 1024)
        );
    }
    let media_type = media_type_for(src);
    let ext = media_type.rsplit('/').next().unwrap_or("png");
    let path = write_once(dir, &format!("{}.{ext}", digest(&bytes)), &bytes)?;
    Ok(Attachment {
        label: label.into(),
        path,
        media_type: media_type.to_string(),
        bytes: bytes.len(),
        dimensions: None,
    })
}

/// Encode raw RGBA into PNG and store it. PNG, not JPEG: screenshots are text,
/// icons and hairlines, and JPEG ringing is exactly what a vision model misreads.
pub fn save_rgba(
    dir: &Path,
    label: impl Into<String>,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Attachment> {
    let mut encoded = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut encoded, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().context("writing PNG header")?;
        writer.write_image_data(rgba).context("encoding PNG")?;
    }
    if encoded.len() > MAX_BYTES {
        bail!(
            "clipboard image encodes to {} MB — the limit is {} MB",
            encoded.len() / (1024 * 1024),
            MAX_BYTES / (1024 * 1024)
        );
    }
    let path = write_once(dir, &format!("{}.png", digest(&encoded)), &encoded)?;
    Ok(Attachment {
        label: label.into(),
        path,
        media_type: "image/png".to_string(),
        bytes: encoded.len(),
        dimensions: Some((width, height)),
    })
}

/// Read an image from the system clipboard. Only ever called from an explicit
/// user gesture (Ctrl-V, `/paste`) — sirbone never polls the clipboard on its own.
///
/// A bitmap wins; otherwise a file copied in a file manager (which lands on the
/// clipboard as a `text/uri-list`, not as pixels) is attached if it is an image.
pub fn from_clipboard(dir: &Path, label: impl Into<String>) -> Result<Attachment> {
    let mut clipboard = arboard::Clipboard::new().context("opening the system clipboard")?;
    if let Ok(image) = clipboard.get_image() {
        let (w, h) = (image.width as u32, image.height as u32);
        return save_rgba(dir, label, w, h, &image.bytes);
    }
    // arboard (3.6) splits the CRLF-terminated uri-list on `\n` only, so each
    // path keeps a trailing `\r` that hides its extension; trim it here.
    let files: Vec<PathBuf> = clipboard
        .get()
        .file_list()
        .unwrap_or_default()
        .iter()
        .map(|p| PathBuf::from(p.to_string_lossy().trim_end()))
        .collect();
    match files.iter().find(|p| is_image_path(p)) {
        Some(p) => save_file(dir, label, p),
        None if files.is_empty() => {
            bail!("no image in the clipboard (text paste is handled by the terminal)")
        }
        None => bail!(
            "the clipboard holds {} copied file(s), none of them an image (png/jpg/gif/webp)",
            files.len()
        ),
    }
}

/// True for the extensions `save_file` can label with a real media type.
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            ["png", "jpg", "jpeg", "gif", "webp"]
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        })
}

/// Existing image files a prompt names, in order of first mention.
///
/// Candidates are the whitespace tokens (stripped of surrounding punctuation)
/// plus every span between quote characters, so a quoted path with spaces —
/// what a terminal inserts on drag & drop — is found too. Accepts absolute,
/// `~/`, cwd-relative and `file://` forms. Only real files count, so prose that
/// merely mentions `logo.png` attaches nothing.
pub fn image_paths_in(text: &str, cwd: &Path) -> Vec<PathBuf> {
    let quoted = text.split(['\'', '"', '`']).map(str::trim);
    let bare = text.split_whitespace().map(|t| {
        t.trim_start_matches(['(', '<', '[', '\'', '"', '`'])
            .trim_end_matches([')', '>', ']', ',', ';', ':', '.', '!', '?', '\'', '"', '`'])
    });
    let resolve = |tok: &str| -> Option<PathBuf> {
        let p = if tok.starts_with("file://") {
            url::Url::parse(tok).ok()?.to_file_path().ok()?
        } else if let Some(rest) = tok.strip_prefix("~/") {
            dirs::home_dir()?.join(rest)
        } else {
            cwd.join(tok)
        };
        (is_image_path(&p) && p.is_file()).then_some(p)
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for p in quoted.chain(bare).filter(|t| !t.is_empty()).filter_map(resolve) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Attach every image file `text` names after the ones already in `items`.
/// A file already attached (same bytes) is not added twice. Returns one line
/// per path that could not be attached, for the front-end to show.
pub fn attach_named(
    dir: &Path,
    text: &str,
    cwd: &Path,
    items: &mut Vec<Attachment>,
) -> Vec<String> {
    let mut skipped = Vec::new();
    for p in image_paths_in(text, cwd) {
        match save_file(dir, format!("image_{}", items.len() + 1), &p) {
            Ok(a) if items.iter().any(|b| b.path == a.path) => {}
            Ok(a) => items.push(a),
            Err(e) => skipped.push(format!("{}: {e:#}", p.display())),
        }
    }
    skipped
}

/// `[image_1] [image_2] ` — the inline marker a front-end shows in place of a
/// path, so the composer stays readable.
pub fn pills(items: &[Attachment]) -> String {
    items
        .iter()
        .map(|a| format!("[{}] ", a.label))
        .collect::<String>()
}

/// Build the user message content: images first, then the text. Anthropic reads
/// an image better when the question follows it. Fails if an attachment can no
/// longer be read: a turn that silently lost its screenshot would have the model
/// answer about an image it never received.
pub fn user_content(items: &[Attachment], text: String) -> Result<Vec<ContentBlock>> {
    items
        .iter()
        .map(Attachment::to_block)
        .chain(std::iter::once(Ok(ContentBlock::Text { text })))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_sits_beside_the_session_file() {
        let dir = dir_for(Path::new("/home/u/.sirbone/sessions/abc.jsonl"));
        assert_eq!(
            dir,
            PathBuf::from("/home/u/.sirbone/sessions/abc.attachments")
        );
    }

    #[test]
    fn identical_bytes_store_one_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rgba = vec![7u8; 4 * 2 * 2];
        let a = save_rgba(tmp.path(), "image_1", 2, 2, &rgba).expect("first save");
        let b = save_rgba(tmp.path(), "image_2", 2, 2, &rgba).expect("second save");
        assert_eq!(a.path, b.path);
        let stored = std::fs::read_dir(tmp.path()).expect("read dir").count();
        assert_eq!(stored, 1);
    }

    #[test]
    fn rgba_round_trips_to_a_png_block() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let att = save_rgba(tmp.path(), "image_1", 2, 2, &[9u8; 16]).expect("save");
        assert_eq!(att.dimensions, Some((2, 2)));
        assert_eq!(att.media_type, "image/png");
        assert!(att.describe().starts_with("image_1 · 2×2 · "));
        let ContentBlock::Image { media_type, data } = att.to_block().expect("block") else {
            panic!("expected an image block");
        };
        assert_eq!(media_type, "image/png");
        use base64::Engine as _;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&data)
            .expect("base64");
        assert_eq!(&raw[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn files_keep_their_media_type_and_reject_oversize() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("shot.jpeg");
        std::fs::write(&src, b"not really a jpeg").expect("write");
        let att = save_file(tmp.path(), "image_1", &src).expect("save");
        assert_eq!(att.media_type, "image/jpeg");
        assert_eq!(att.dimensions, None);

        let big = tmp.path().join("big.png");
        std::fs::write(&big, vec![0u8; MAX_BYTES + 1]).expect("write");
        assert!(save_file(tmp.path(), "image_2", &big).is_err());
    }

    #[test]
    fn images_precede_the_text_in_a_turn() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let att = save_rgba(tmp.path(), "image_1", 1, 1, &[1, 2, 3, 4]).expect("save");
        let content = user_content(std::slice::from_ref(&att), "why does this fail?".into())
            .expect("content");
        assert!(matches!(content[0], ContentBlock::Image { .. }));
        assert!(matches!(content[1], ContentBlock::Text { .. }));
        assert_eq!(pills(&[att]), "[image_1] ");
    }

    #[test]
    fn a_vanished_attachment_fails_the_turn_instead_of_dropping_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let att = save_rgba(tmp.path(), "image_1", 1, 1, &[1, 2, 3, 4]).expect("save");
        std::fs::remove_file(&att.path).expect("remove");
        assert!(user_content(&[att], "q".into()).is_err());
    }

    #[test]
    fn vision_is_inferred_only_for_verified_endpoints_and_models() {
        let cases = [
            ("https://api.anthropic.com", "claude-opus-4-7", true),
            (
                "https://api.anthropic.com.evil.io",
                "claude-opus-4-7",
                false,
            ),
            ("https://api.z.ai/api/paas/v4", "glm-5.3-flash", true),
            ("https://api.z.ai/api/coding/paas/v4", "GLM-5.3-Flash", true),
            ("https://api.z.ai/api/anthropic", "glm-5.3-flash", true),
            ("https://api.z.ai/api/paas/v4", "glm-4.6v", true),
            ("https://api.z.ai/api/paas/v4", "glm-5v-turbo", true),
            ("https://open.bigmodel.cn/api/paas/v4", "glm-4.5v", true),
            ("https://api.z.ai/api/paas/v4", "glm-5.2", false),
            ("https://api.z.ai/api/paas/v4", "glm-5.1-air", false),
            ("https://notz.ai/v1", "glm-5.3-flash", false),
            ("http://localhost:8080/v1", "glm-5.3-flash", false),
            ("https://api.openai.com/v1", "gpt-4o", false),
        ];
        for (base, model, want) in cases {
            assert_eq!(infer_vision(base, model), want, "{base} {model}");
        }
    }

    #[test]
    fn prompt_paths_resolve_only_to_existing_images() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let abs = tmp.path().join("shot.png");
        let spaced = tmp.path().join("my shot.JPG");
        std::fs::write(&abs, [1u8]).expect("write");
        std::fs::write(&spaced, [2u8]).expect("write");
        std::fs::write(tmp.path().join("notes.txt"), "x").expect("write");
        std::fs::write(tmp.path().join("rel.webp"), [3u8]).expect("write");
        let text = format!(
            "guarda l'immagine {}, poi '{}' e rel.webp; anche file://{} \
             (ignora missing.png e notes.txt)",
            abs.display(),
            spaced.display(),
            abs.display(),
        );
        let found = image_paths_in(&text, tmp.path());
        assert_eq!(found, vec![spaced, abs, tmp.path().join("rel.webp")]);
    }

    #[test]
    fn attach_named_skips_files_already_attached() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = tmp.path().join("store");
        let img = tmp.path().join("a.png");
        std::fs::write(&img, [7u8; 4]).expect("write");
        let mut items = vec![save_file(&store, "image_1", &img).expect("save")];
        let skipped = attach_named(&store, &format!("vedi {}", img.display()), tmp.path(), &mut items);
        assert!(skipped.is_empty());
        assert_eq!(items.len(), 1);

        let other = tmp.path().join("b.gif");
        std::fs::write(&other, [8u8; 4]).expect("write");
        attach_named(&store, "b.gif", tmp.path(), &mut items);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].label, "image_2");
        assert_eq!(items[1].media_type, "image/gif");
    }
}
