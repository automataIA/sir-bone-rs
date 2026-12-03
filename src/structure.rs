//! Deterministic project structure extraction ("Pass 0/1").
//!
//! Pass 0 walks the workspace with `ignore`'s parallel walker (honouring
//! `.gitignore`) plus a hardcoded prune list, so a fresh clone with a huge
//! `node_modules`/`target` can't tank the walk. Pass 1 extracts per-language
//! symbol definitions (with full signatures) and imports with pre-compiled
//! regexes — no tree-sitter, no LLM. File reads + regex scans fan out over
//! scoped std threads ([`par_map`]). Results are cached per file by mtime, so
//! re-scans only reparse changed files. The cache lives under
//! `~/.sirbone/projects/<slug>/structure.bin` (no artifacts in the repo),
//! reusing the stable slug from [`crate::project_store`].
//!
//! Regex extraction is heuristic: a keyword inside a string or comment can be
//! mis-captured. For an agent's project map this is acceptable; a precise
//! caller→callee graph needs semantic resolution. The separate opt-in
//! [`rust_syntax`] view parses function bodies but does not resolve dependencies.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

use anyhow::{Context, Result};
use ignore::WalkBuilder;
use regex::Regex;
use serde::{Deserialize, Serialize};

// New modules: no `unwrap` outside tests (legacy code is accepted debt).
#[deny(clippy::unwrap_used)]
pub mod impact;
pub mod mentions;
#[deny(clippy::unwrap_used)]
pub mod rust_syntax;

/// Directories always pruned, even when no `.gitignore` excludes them.
const PRUNE_DIRS: &[&str] = &["node_modules", "target", ".venv", "dist", "build", ".git"];

/// Files larger than this are skipped during discovery (aider's 1 MB cap) — a
/// guard against megabyte-scale generated/serialized blobs that aren't ignored.
const MAX_FILE_BYTES: u64 = 1_000_000;

/// Lines longer than this count as minified; a file whose bytes sit mostly on
/// such lines is skipped (after scc's mean-line ≥ 255 heuristic). Catches
/// minified bundles that slip under [`MAX_FILE_BYTES`].
const MAX_MEAN_LINE: usize = 255;

/// Languages recognised by file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lang {
    Rust,
    Python,
    JsTs,
    Sql,
}

impl Lang {
    fn from_ext(ext: &str) -> Option<Lang> {
        match ext {
            "rs" => Some(Lang::Rust),
            "py" | "pyi" => Some(Lang::Python),
            "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" => Some(Lang::JsTs),
            "sql" => Some(Lang::Sql),
            _ => None,
        }
    }
}

/// Symbols a single file declares (`defs`) and depends on (`imports`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStructure {
    pub lang: Option<Lang>,
    pub defs: Vec<String>,
    /// Full declaration signatures, index-aligned with `defs`. `defs` stays
    /// names-only because the graph's alternation regex matches names; `sigs`
    /// is what `code_map list` shows the model (params + return types, so it
    /// can call a symbol without opening the file).
    pub sigs: Vec<String>,
    pub imports: Vec<String>,
}

/// One cached file: its mtime plus the extracted structure. No `serde(flatten)`
/// — bincode (the cache format) is not self-describing and can't flatten.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileCache {
    pub mtime: SystemTime,
    pub data: FileStructure,
}

/// The whole-project index, persisted as bincode.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Index {
    pub files: HashMap<PathBuf, FileCache>,
}

// --- Pre-compiled per-language regexes (compiled once) ---------------------

struct LangRegex {
    defs: Vec<Regex>,
    imports: Vec<Regex>,
}

fn rx(p: &str) -> Regex {
    Regex::new(p).expect("static regex must compile")
}

/// Optional Rust visibility prefix: `pub`, `pub(crate)`, `pub(in path)`, etc.
const RUST_VIS: &str = r"(?:pub(?:\([^)]*\))?\s+)?";

static RUST: LazyLock<LangRegex> = LazyLock::new(|| LangRegex {
    defs: vec![
        // fn — through any of: pub, default, const, async, unsafe, extern "C"
        rx(&format!(
            r#"(?m)^\s*{RUST_VIS}(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+"[^"]*"\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)"#
        )),
        // struct / enum / trait / union
        rx(&format!(
            r"(?m)^\s*{RUST_VIS}(?:unsafe\s+)?(?:struct|enum|trait|union)\s+([A-Za-z_][A-Za-z0-9_]*)"
        )),
    ],
    imports: vec![rx(r"(?m)^\s*(?:pub\s+)?use\s+([^;]+);")],
});

static PYTHON: LazyLock<LangRegex> = LazyLock::new(|| LangRegex {
    defs: vec![
        rx(r"(?m)^\s*(?:async\s+)?def\s+([A-Za-z_][A-Za-z0-9_]*)"),
        rx(r"(?m)^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)"),
    ],
    imports: vec![
        rx(r"(?m)^\s*from\s+([.\w]+)\s+import"),
        rx(r"(?m)^\s*import\s+([.\w]+)"),
    ],
});

static JSTS: LazyLock<LangRegex> = LazyLock::new(|| LangRegex {
    defs: vec![
        rx(
            r"(?m)^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)",
        ),
        rx(r"(?m)^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][\w$]*)"),
        // const foo = (...) => / const Foo = async (...) =>
        rx(
            r"(?m)^\s*(?:export\s+)?(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s*=\s*(?:async\s*)?(?:\([^)]*\)|[A-Za-z_$][\w$]*)\s*=>",
        ),
    ],
    imports: vec![rx(r#"(?m)^\s*import\s+.*?from\s+['"]([^'"]+)['"]"#)],
});

static SQL: LazyLock<LangRegex> = LazyLock::new(|| LangRegex {
    defs: vec![
        rx(
            r#"(?i)CREATE\s+(?:TEMP(?:ORARY)?\s+)?TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?[`"\[]?([A-Za-z0-9_.]+)"#,
        ),
        rx(
            r#"(?i)CREATE\s+(?:OR\s+REPLACE\s+)?(?:MATERIALIZED\s+)?VIEW\s+(?:IF\s+NOT\s+EXISTS\s+)?[`"\[]?([A-Za-z0-9_.]+)"#,
        ),
    ],
    imports: vec![rx(r#"(?i)REFERENCES\s+[`"\[]?([A-Za-z0-9_.]+)"#)],
});

/// Start of a Rust inline test module. Defs below it are test helpers
/// (`fn file`, `fn tool`) that must not pollute the cross-file symbol table.
/// Anchored to line start (`(?m)^\s*`) so the pattern appearing inside a
/// doc-comment or string (preceded by `///`, `"`, …) does NOT match and
/// wrongly truncate real code. Requires `mod` after, so a lone per-function
/// test attribute mid-file doesn't truncate either.
static TEST_MOD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*#\[cfg\(test\)\]\s*mod\s").expect("static regex must compile")
});

fn regexes(lang: Lang) -> &'static LangRegex {
    match lang {
        Lang::Rust => &RUST,
        Lang::Python => &PYTHON,
        Lang::JsTs => &JSTS,
        Lang::Sql => &SQL,
    }
}

/// Run every regex over `text`, capturing group 1, sorted and de-duplicated.
fn extract(res: &[Regex], text: &str) -> Vec<String> {
    let mut out: Vec<String> = res
        .iter()
        .flat_map(|re| re.captures_iter(text))
        .filter_map(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Signatures longer than this are truncated with `…` — keeps one pathological
/// declaration from bloating the whole map.
const MAX_SIG_LEN: usize = 160;

/// Full declaration signature starting at byte `start` (the def regex match).
/// A regex can't balance parens, so this is a byte scanner: depth counts
/// `(`/`[` (plus `{` for Python — dict literals in default args), and the
/// terminator is language-specific at depth 0: `:` for Python, `{`/`;` for
/// Rust/JS (plus `=>` for JS arrows). Newline at depth 0 is a universal
/// fallback so a runaway scan never crosses a logical line. Whitespace runs
/// collapse to one space, so multi-line param lists render on one line.
fn signature(lang: Lang, text: &str, start: usize) -> String {
    let bytes = text.as_bytes();
    // `(?m)^\s*` can start the match on a blank line *before* the declaration
    // (\s eats newlines); skip leading whitespace or the \n terminator fires
    // immediately and yields an empty signature.
    let mut start = start;
    while start < bytes.len() && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    let mut depth = 0usize;
    let mut end = bytes.len();
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth = depth.saturating_sub(1),
            b'{' if lang == Lang::Python => depth += 1,
            b'}' if lang == Lang::Python => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                if lang == Lang::JsTs && b == b'=' && bytes.get(i + 1) == Some(&b'>') {
                    end = i + 2; // keep the arrow: `const f = (a, b) =>`
                    break;
                }
                let stop = match lang {
                    Lang::Python => matches!(b, b':' | b'\n'),
                    _ => matches!(b, b'{' | b';' | b'\n'),
                };
                if stop {
                    end = i;
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let sig = text[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if sig.len() > MAX_SIG_LEN {
        let mut cut = MAX_SIG_LEN;
        while !sig.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}…", &sig[..cut])
    } else {
        sig
    }
}

/// Like [`extract`] but pairs each def name with its full [`signature`].
/// Returns `(defs, sigs)` index-aligned, sorted by name, deduped by name.
/// SQL defs (tables/views) have no useful signature — the name is the sig.
fn extract_defs(lang: Lang, res: &[Regex], text: &str) -> (Vec<String>, Vec<String>) {
    let mut pairs: Vec<(String, String)> = res
        .iter()
        .flat_map(|re| re.captures_iter(text))
        .filter_map(|c| {
            let name = c.get(1)?.as_str().trim().to_string();
            let sig = match lang {
                Lang::Sql => name.clone(),
                _ => signature(lang, text, c.get(0)?.start()),
            };
            Some((name, sig))
        })
        .collect();
    pairs.sort_unstable();
    pairs.dedup_by(|a, b| a.0 == b.0);
    pairs.into_iter().unzip()
}

/// Map `f` over `items` on up to `available_parallelism` scoped std threads,
/// preserving input order. Serial when the batch is trivial. The per-item work
/// here is a file read + regex scan — parallel enough to matter on real repos
/// without pulling in rayon. A panicking worker is propagated, not swallowed.
fn par_map<T: Send, R: Send>(items: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len());
    if threads < 2 {
        return items.into_iter().map(f).collect();
    }
    let chunk_len = items.len().div_ceil(threads);
    let mut chunks: Vec<Vec<T>> = Vec::with_capacity(threads);
    let mut iter = items.into_iter();
    loop {
        let chunk: Vec<T> = iter.by_ref().take(chunk_len).collect();
        if chunk.is_empty() {
            break;
        }
        chunks.push(chunk);
    }
    let f = &f;
    std::thread::scope(|scope| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| scope.spawn(move || chunk.into_iter().map(f).collect::<Vec<R>>()))
            .collect();
        handles
            .into_iter()
            .flat_map(|h| match h.join() {
                Ok(v) => v,
                Err(p) => std::panic::resume_unwind(p),
            })
            .collect()
    })
}

/// Read a file for analysis, skipping non-UTF-8/binary (a NUL byte, ripgrep's
/// heuristic) and minified blobs: most of the bytes sit on lines longer than
/// [`MAX_MEAN_LINE`]. A plain mean let a huge single line padded with blanks
/// through; "any long line" dropped whole source files over one long string
/// literal (`src/main.rs` vanished from the index). Returns `None` to skip.
/// Centralises every analysis read so the caps apply uniformly.
pub(crate) fn read_source(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    if content.as_bytes().contains(&0) {
        return None; // binary
    }
    let long: usize = content
        .lines()
        .map(str::len)
        .filter(|&n| n > MAX_MEAN_LINE)
        .sum();
    (long * 2 <= content.len()).then_some(content)
}

/// Whether a regex match at byte offset `start` should be dropped as a
/// non-free-call reference. `\b` already excludes ASCII identifier chars, so
/// this handles what it misses:
/// - method call / chain `x.name`, `foo()\n    .name()` (skips whitespace back),
/// - associated call `Type::name` / `Self::name` (kept: `module::name`, lowercase),
/// - `$name` (JS) / `r#name` (Rust raw) where `$`/`#` aren't ASCII word chars.
fn should_skip_match(bytes: &[u8], start: usize) -> bool {
    if start > 0 && matches!(bytes[start - 1], b'$' | b'#') {
        return true; // `$foo` / `r#foo` — inside a larger identifier
    }
    let mut i = start;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1; // method chains put `.` at the start of the next line
    }
    if i == 0 {
        return false;
    }
    if bytes[i - 1] == b'.' {
        // `.name` — method / field / module attribute. But when the walk-back
        // crossed a newline, a `.` ending a `// comment.` line is prose, not a
        // chain: the next line's `name()` is a free call.
        let crossed = bytes[i..start].contains(&b'\n');
        let line_start = bytes[..i]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |p| p + 1);
        let line = &bytes[line_start..i];
        let comment =
            line.windows(2).any(|w| w == b"//") || line.trim_ascii_start().starts_with(b"#");
        return !(crossed && comment);
    }
    if i >= 2 && bytes[i - 1] == b':' && bytes[i - 2] == b':' {
        // `Qualifier::name`: drop if Qualifier is a type (`Vec::`, `Self::`),
        // keep if it's a lowercase module path (`crate::module::free_fn`).
        let mut j = i - 2;
        while j > 0 && (bytes[j - 1].is_ascii_alphanumeric() || bytes[j - 1] == b'_') {
            j -= 1;
        }
        return bytes.get(j).is_some_and(u8::is_ascii_uppercase);
    }
    false
}

/// How `content` mentions `re`'s symbol in code (comments and string literals
/// ignored when `lang` is known): `Some(true)` at least one free reference,
/// `Some(false)` only method/associated ones ([`should_skip_match`]), `None` no
/// code mention at all.
///
/// `drop_macros` (Rust, symbol has an indexed non-macro definition): `sym!(…)`
/// invokes a macro, a different namespace — crossterm's `execute!` is not a
/// call to the project's `fn execute`. A file that invokes `sym!` also has its
/// `use …sym…` lines discarded, since that import brings in the macro. Macros
/// themselves aren't indexed, so `callers` on a macro name keeps its uses.
fn code_reference(
    re: &Regex,
    content: &str,
    lang: Option<Lang>,
    drop_macros: bool,
) -> Option<bool> {
    let spans = lang
        .map(|l| mentions::spans(l, content))
        .unwrap_or_default();
    let bytes = content.as_bytes();
    let is_macro = |end: usize| bytes.get(end) == Some(&b'!') && bytes.get(end + 1) != Some(&b'=');
    let drop_macros = drop_macros && lang == Some(Lang::Rust);
    let code: Vec<_> = re
        .find_iter(content)
        .filter(|m| mentions::kind_at(&spans, m.start()) == mentions::Mention::Code)
        .collect();
    let imports_macro = drop_macros && code.iter().any(|m| is_macro(m.end()));
    // Inside a `use` statement, possibly a multi-line `use a::{\n  sym,\n}`:
    // the statement runs from the previous `;`, past attribute/comment lines.
    let in_use_stmt = |start: usize| {
        let stmt_start = content[..start].rfind(';').map_or(0, |i| i + 1);
        content[stmt_start..start]
            .lines()
            .map(str::trim_start)
            .find(|l| !(l.is_empty() || l.starts_with('#') || l.starts_with("//")))
            .is_some_and(|l| {
                l.strip_prefix("pub")
                    .map_or(l, |r| r.trim_start_matches("(crate)").trim_start())
                    .starts_with("use ")
            })
    };
    code.into_iter()
        .filter(|m| !(drop_macros && is_macro(m.end())))
        .filter(|m| !(imports_macro && in_use_stmt(m.start())))
        .map(|m| !should_skip_match(bytes, m.start()))
        .reduce(|a, b| a || b)
}

/// Pass 1: extract structure from in-memory source of a known language. Defs
/// inside a Rust inline `#[cfg(test)] mod` are excluded from the symbol table.
pub fn parse_str(lang: Lang, content: &str) -> FileStructure {
    let r = regexes(lang);
    let code = TEST_MOD
        .find(content)
        .map_or(content, |m| &content[..m.start()]);
    let (defs, sigs) = extract_defs(lang, &r.defs, code);
    FileStructure {
        lang: Some(lang),
        defs,
        sigs,
        imports: extract(&r.imports, code),
    }
}

/// One declaration of a file outline: 1-based line number plus its full
/// [`signature`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decl {
    pub line: usize,
    pub sig: String,
}

/// Language of `path` by extension, or `None` when unsupported.
pub fn lang_for_path(path: &Path) -> Option<Lang> {
    path.extension()
        .and_then(|x| x.to_str())
        .and_then(Lang::from_ext)
}

/// Declarations in `content`, in file order, at most one per line.
///
/// Same regexes and signature scanner as [`parse_str`], but keyed by position
/// instead of by name: the caller needs to know *where* to read, so it can ask
/// for that slice. Unlike `parse_str` the test module is not stripped — the
/// point is to describe the whole file.
pub fn outline(lang: Lang, content: &str) -> Vec<Decl> {
    let mut out: Vec<Decl> = regexes(lang)
        .defs
        .iter()
        .flat_map(|re| re.captures_iter(content))
        .filter_map(|c| {
            let m = c.get(0)?;
            let sig = match lang {
                Lang::Sql => c.get(1)?.as_str().trim().to_string(),
                _ => signature(lang, content, m.start()),
            };
            // `(?m)^\s*` can start the match on the preceding blank line;
            // anchor the line number on the first non-space byte, as
            // `signature` does, or the decl reports one line too early.
            let head = content[m.start()..]
                .find(|ch: char| !ch.is_whitespace())
                .map_or(m.start(), |d| m.start() + d);
            (!sig.is_empty()).then(|| Decl {
                line: content[..head].matches('\n').count() + 1,
                sig,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        a.line
            .cmp(&b.line)
            .then_with(|| b.sig.len().cmp(&a.sig.len()))
    });
    out.dedup_by_key(|d| d.line);
    out
}

/// The shared walk: honours `.gitignore`, prunes [`PRUNE_DIRS`], caps file size.
fn walker(root: &Path) -> ignore::WalkParallel {
    WalkBuilder::new(root)
        .hidden(false)
        // Honour .gitignore even outside a git repo (default only applies it
        // inside one), so a not-yet-committed project is still filtered.
        .require_git(false)
        // Skip oversized blobs before they ever reach a read/regex.
        .max_filesize(Some(MAX_FILE_BYTES))
        .threads(std::thread::available_parallelism().map_or(1, |n| n.get()))
        .filter_entry(|e| {
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            let pruned = e
                .file_name()
                .to_str()
                .is_some_and(|n| PRUNE_DIRS.contains(&n));
            !(is_dir && pruned)
        })
        .build_parallel()
}

/// True for files a reference scan must never open, however the walk reached
/// them. `.gitignore` normally hides these, but an uncommitted `.env` is exactly
/// the case where it does not — and a whole-word hit there would print the line,
/// secret and all. The structural passes never had this exposure because they
/// filter to source extensions first.
fn is_secret_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.starts_with(".env")
        || matches!(
            path.extension().and_then(|x| x.to_str()),
            Some("pem" | "key" | "p12" | "pfx")
        )
}

/// Third-party or generated code that is checked in but not the project's own:
/// a path segment `vendor` (relative to `root`, so a checkout that itself lives
/// under a `vendor/` dir is unaffected) or a `*.min.js` / `*.min.css` name —
/// the defaults GitHub Linguist uses to mark files vendored/generated. The
/// minified-line guard in [`read_source`] can't catch these on its own: a
/// bundle like `highlight.min.js` keeps two thirds of its bytes on short lines.
pub fn is_vendored(root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let minified = rel
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".min.js") || n.ends_with(".min.css"));
    minified
        || rel
            .parent()
            .is_some_and(|d| d.iter().any(|c| c == "vendor"))
}

/// Vendored files ([`is_vendored`]) that mention `symbol` whole-word. They are
/// left out of the reference corpus as noise, but a scan that drops them must
/// say so — a caller asking "every use of X" gets the count, not a silent gap.
pub fn vendored_references(root: &Path, symbol: &str) -> Vec<PathBuf> {
    let Ok(re) = Regex::new(&format!(r"\b{}\b", regex::escape(symbol))) else {
        return Vec::new();
    };
    let vendored: Vec<PathBuf> = walk_text(root)
        .into_iter()
        .filter(|p| is_vendored(root, p))
        .collect();
    let mut hits: Vec<PathBuf> = par_map(vendored, |p| {
        std::fs::read_to_string(&p)
            .ok()
            .filter(|c| re.is_match(c))
            .map(|_| p)
    })
    .into_iter()
    .flatten()
    .collect();
    hits.sort_unstable();
    hits
}

/// Every text file under `root`, sorted by path — the corpus for reference
/// scans, as opposed to [`discover`]'s parsed-source corpus. Vendored files
/// ([`is_vendored`]) are excluded; [`vendored_references`] reports them.
///
/// Reference listing needs no parser, so restricting it to the four languages
/// [`Lang`] can parse made the tool answer "no files reference `X`" on a Go or
/// Java repository: a confident wrong answer, worse than an error. It also hid
/// mentions in manifests, docs and CI within supported repositories — the
/// textual completeness that makes `grep` win rename-shaped work. Binary and
/// minified files are still rejected, by [`read_source`] at read time.
pub fn discover_text(root: &Path) -> Vec<PathBuf> {
    walk_text(root)
        .into_iter()
        .filter(|p| !is_vendored(root, p))
        .collect()
}

/// Every non-secret file under `root`, sorted, vendored ones included.
fn walk_text(root: &Path) -> Vec<PathBuf> {
    let (tx, rx) = std::sync::mpsc::channel::<PathBuf>();
    walker(root).run(|| {
        let tx = tx.clone();
        Box::new(move |entry| {
            let Ok(e) = entry else {
                return ignore::WalkState::Continue;
            };
            if e.file_type().is_some_and(|t| t.is_file()) && !is_secret_file(e.path()) {
                let _ = tx.send(e.path().to_path_buf());
            }
            ignore::WalkState::Continue
        })
    });
    drop(tx);
    let mut out: Vec<PathBuf> = rx.into_iter().collect();
    out.sort_unstable();
    out
}

/// Pass 0: walk `root`, returning supported (path, lang) pairs, sorted by path
/// (the parallel walk yields entries in nondeterministic order). Honours
/// `.gitignore` and always prunes [`PRUNE_DIRS`].
pub fn discover(root: &Path) -> Vec<(PathBuf, Lang)> {
    let (tx, rx) = std::sync::mpsc::channel::<(PathBuf, Lang)>();
    let walker = walker(root);
    walker.run(|| {
        let tx = tx.clone();
        Box::new(move |entry| {
            let Ok(e) = entry else {
                return ignore::WalkState::Continue;
            };
            let lang = e
                .file_type()
                .is_some_and(|t| t.is_file())
                .then(|| {
                    e.path()
                        .extension()
                        .and_then(|x| x.to_str())
                        .and_then(Lang::from_ext)
                })
                .flatten();
            if let Some(lang) = lang.filter(|_| !is_vendored(root, e.path())) {
                let _ = tx.send((e.path().to_path_buf(), lang));
            }
            ignore::WalkState::Continue
        })
    });
    drop(tx);
    let mut out: Vec<(PathBuf, Lang)> = rx.into_iter().collect();
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Incremental scan: reuse cached entries whose mtime is unchanged, reparse the
/// rest (including files whose mtime moved backward), and drop files no longer
/// on disk (auto-GC). Content changes that preserve mtime are not detected.
pub fn update(root: &Path, mut old: Index) -> Index {
    let mut new = Index::default();
    let mut to_parse: Vec<(PathBuf, Lang, SystemTime)> = Vec::new();
    for (path, lang) in discover(root) {
        let Ok(mtime) = std::fs::metadata(&path).and_then(|m| m.modified()) else {
            continue;
        };
        let fresh = old.files.get(&path).is_some_and(|c| c.mtime == mtime);
        if fresh {
            if let Some(cached) = old.files.remove(&path) {
                new.files.insert(path, cached);
                continue;
            }
        }
        to_parse.push((path, lang, mtime));
    }
    // Read + regex-parse changed files in parallel; cold scans touch every file.
    let parsed = par_map(to_parse, |(path, lang, mtime)| {
        let data = read_source(&path).map(|c| parse_str(lang, &c))?;
        Some((path, FileCache { mtime, data }))
    });
    new.files.extend(parsed.into_iter().flatten());
    new
}

/// Files (sorted) containing a whole-word match of `symbol` — a textual "who
/// uses X" across every text file in `root` (see [`discover_text`]), not only
/// the parsed languages: a manifest, a doc or a CI workflow mentions a symbol
/// just as meaningfully as a `.rs` file does.
pub fn find_references(root: &Path, symbol: &str) -> Vec<PathBuf> {
    let Ok(re) = Regex::new(&format!(r"\b{}\b", regex::escape(symbol))) else {
        return Vec::new();
    };
    let mut hits: Vec<PathBuf> = par_map(discover_text(root), |p| {
        read_source(&p).filter(|c| re.is_match(c)).map(|_| p)
    })
    .into_iter()
    .flatten()
    .collect();
    hits.sort_unstable();
    hits
}

/// One referencing file with the matching lines themselves.
#[derive(Debug, Clone, Default)]
pub struct RefLines {
    pub path: PathBuf,
    /// 1-based line number and trimmed source line, in file order, capped.
    pub lines: Vec<(usize, String)>,
    /// Matching lines past the cap, counted but not returned.
    pub extra: usize,
    /// Matching lines whose mentions all sit in comments or strings; counted
    /// only under `SIRBONE_MENTIONS` (see [`mentions`]), else 0.
    pub non_code: usize,
}

/// Like [`find_references`], but returns the matching lines, so the caller can
/// answer "where is this, and what does it look like" without a follow-up read.
/// `per_file` caps the lines kept per file; the rest are counted in `extra`.
///
/// The cut is not simply the first `per_file` matches: in an indexed language a
/// line that *declares* `symbol` wins its slot first. Taking matches in file
/// order silently drops the declaration whenever `per_file` earlier mentions
/// precede it — an import, a doc comment, a re-export — which is exactly the
/// line the reader needs and the one a caller cannot recover without opening the
/// file. Lines are returned in file order regardless of how they were chosen.
///
/// `code_only` keeps only mentions in code: no comment, string literal or
/// non-source file. It needs `SIRBONE_MENTIONS`, which also decides whether a
/// kept non-code line carries a `[comment]`/`[string]` tag.
pub fn find_reference_lines(
    root: &Path,
    symbol: &str,
    per_file: usize,
    code_only: bool,
) -> Vec<RefLines> {
    let Ok(re) = Regex::new(&format!(r"\b{}\b", regex::escape(symbol))) else {
        return Vec::new();
    };
    let mode = mentions::mode();
    let mut hits: Vec<RefLines> = par_map(discover_text(root), |path| {
        let content = read_source(&path)?;
        let lang = lang_for_path(&path);
        if code_only && lang.is_none() {
            return None;
        }
        let spans = match (mode, lang) {
            (Some(_), Some(lang)) => mentions::spans(lang, &content),
            _ => Vec::new(),
        };
        let mut matched: Vec<(usize, String)> = Vec::new();
        let mut non_code = 0;
        let mut offset = 0;
        for (i, raw) in content.split_inclusive('\n').enumerate() {
            let line = raw.trim_end_matches(['\n', '\r']);
            let start = offset;
            offset += raw.len();
            // Code wins: a line with one real use is a use, whatever else it says.
            let Some(kind) = re
                .find_iter(line)
                .map(|m| mentions::kind_at(&spans, start + m.start()))
                .min()
            else {
                continue;
            };
            if kind != mentions::Mention::Code {
                non_code += 1;
                if code_only {
                    continue;
                }
            }
            let text = line.trim();
            matched.push((
                i + 1,
                match (mode, kind.tag()) {
                    (Some(mentions::Mode::Tags), Some(tag)) => format!("{tag} {text}"),
                    _ => text.to_string(),
                },
            ));
        }
        if matched.is_empty() {
            return None;
        }
        // Declaration lines to the front (stable, so file order survives within
        // each group), then cut, then back to file order for display.
        if matched.len() > per_file && !crate::ablate::ref_budget_disabled() {
            if let Some(lang) = lang_for_path(&path) {
                let decls: Vec<usize> = outline(lang, &content)
                    .into_iter()
                    .filter(|d| re.is_match(&d.sig))
                    .map(|d| d.line)
                    .collect();
                if !decls.is_empty() {
                    matched.sort_by_key(|(n, _)| !decls.contains(n));
                }
            }
        }
        let extra = matched.len().saturating_sub(per_file);
        matched.truncate(per_file);
        matched.sort_unstable_by_key(|(n, _)| *n);
        Some(RefLines {
            path,
            lines: matched,
            extra,
            non_code,
        })
    })
    .into_iter()
    .flatten()
    .collect();
    hits.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    hits
}

/// Deterministic whole-word occurrence count of `token` across the *parsed*
/// source corpus ([`discover`]), deliberately narrower than
/// [`find_references`]: a grounded numeric claim ("N `unwrap`s") is about code,
/// so counting mentions in docs and lockfiles would inflate it. Used by claim
/// grounding to check numeric
/// assertions ("N `unwrap`s"). Counts every whole-word match — including
/// comments/strings — so it does not distinguish call sites from mentions;
/// treat a mismatch as evidence, not proof.
pub fn count_occurrences(root: &Path, token: &str) -> usize {
    let Ok(re) = Regex::new(&format!(r"\b{}\b", regex::escape(token))) else {
        return 0;
    };
    par_map(discover(root), |(p, _)| {
        read_source(&p).map_or(0, |c| re.find_iter(&c).count())
    })
    .into_iter()
    .sum()
}

/// Files that *declare* `symbol` (exact name in `defs`), from the cached index.
/// Authoritative for the indexed languages: unlike [`find_references`] (any
/// whole-word mention), a hit here is a real declaration — so its absence is
/// strong evidence the symbol genuinely is not defined in the project.
pub fn declarations(index: &Index, symbol: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = index
        .files
        .iter()
        .filter(|(_, c)| c.data.defs.iter().any(|d| d == symbol))
        .map(|(p, _)| p.clone())
        .collect();
    v.sort_unstable();
    v
}

// --- File-level call graph (resolved at query time, not cached) -------------
//
// "Extract local, resolve global": defs are cached per file, but cross-file
// edges depend on every file's defs, so they're recomputed on demand. The
// symbol table is the set of cached `defs`; a reference is any whole-word
// occurrence of a known def name (NOT just `name(` — structs/enums/traits are
// used as `Foo {}` / `Foo::X` / `: Foo`, never `Foo(`). Names defined in more
// than one file resolve by name only (flagged ambiguous to the caller).

/// Map each defined symbol name to the files that declare it.
fn def_table(index: &Index) -> std::collections::HashMap<String, Vec<PathBuf>> {
    let mut table: std::collections::HashMap<String, Vec<PathBuf>> = Default::default();
    for (path, cache) in &index.files {
        for name in &cache.data.defs {
            table.entry(name.clone()).or_default().push(path.clone());
        }
    }
    table
}

/// Where `symbol` is defined, and which *other* files reference it whole-word.
/// `referenced_by` answers "who breaks if I change `symbol`". `name_only_by`
/// holds files whose only code mentions are `.symbol` / `Type::symbol`: the
/// receiver isn't resolved, so they may or may not call this definition — kept
/// visible rather than dropped, or every caller of a method vanishes silently.
/// Comment and string mentions count for neither list.
pub struct Callers {
    pub defined_in: Vec<PathBuf>,
    pub referenced_by: Vec<PathBuf>,
    pub name_only_by: Vec<PathBuf>,
}

pub fn callers(index: &Index, symbol: &str) -> Callers {
    let mut defined_in: Vec<PathBuf> = index
        .files
        .iter()
        .filter(|(_, c)| c.data.defs.iter().any(|d| d == symbol))
        .map(|(p, _)| p.clone())
        .collect();
    defined_in.sort_unstable();

    let Ok(re) = Regex::new(&format!(r"\b{}\b", regex::escape(symbol))) else {
        return Callers {
            defined_in,
            referenced_by: Vec::new(),
            name_only_by: Vec::new(),
        };
    };
    let has_def = !defined_in.is_empty();
    let candidates: Vec<PathBuf> = index
        .files
        .keys()
        .filter(|p| !defined_in.contains(p))
        .cloned()
        .collect();
    let mut hits: Vec<(PathBuf, bool)> = par_map(candidates, |p| {
        let free = code_reference(&re, &read_source(&p)?, lang_for_path(&p), has_def)?;
        Some((p, free))
    })
    .into_iter()
    .flatten()
    .collect();
    hits.sort_unstable();
    let (free, name_only): (Vec<_>, Vec<_>) = hits.into_iter().partition(|(_, f)| *f);
    Callers {
        defined_in,
        referenced_by: free.into_iter().map(|(p, _)| p).collect(),
        name_only_by: name_only.into_iter().map(|(p, _)| p).collect(),
    }
}

/// `callees` links only symbols with a *single* definition site. File-level
/// name matching can't distinguish a method call (`obj.load()`) from a free
/// function (`load()`), so any name defined in more than one file is dropped as
/// unresolvable — precision over recall, since noise (not missing edges) is what
/// makes a dependency list useless. (aider downweights such names; we have no
/// ranking layer, so we drop them.)
const AMBIG_MAX_DEFS: usize = 1;

/// `(referenced_symbol, defining_file)` pairs in *other* files that the
/// definer(s) of `symbol` reference — what the definer depends on. Only symbols
/// with a unique definition site are linked (see [`AMBIG_MAX_DEFS`]).
pub fn callees(index: &Index, symbol: &str) -> Vec<(String, PathBuf)> {
    let table = def_table(index);
    let Some(definers) = table.get(symbol) else {
        return Vec::new();
    };
    // One alternation over every known def name; match positions aren't needed,
    // only which names occur in the definer's source. Longest names first so a
    // short name that prefixes another can't shadow it before backtracking.
    let mut names: Vec<String> = table.keys().map(|n| regex::escape(n)).collect();
    names.sort_by_key(|a| std::cmp::Reverse(a.len()));
    let Ok(alt) = Regex::new(&format!(r"\b({})\b", names.join("|"))) else {
        return Vec::new();
    };

    let mut out: Vec<(String, PathBuf)> = definers
        .iter()
        .filter_map(|definer| read_source(definer).map(|c| (definer, c)))
        .flat_map(|(definer, content)| {
            alt.find_iter(&content)
                .filter(|m| !should_skip_match(content.as_bytes(), m.start()))
                .map(|m| m.as_str().to_string())
                .filter(|name| name != symbol)
                .flat_map(|name| {
                    table
                        .get(&name)
                        .filter(|files| files.len() <= AMBIG_MAX_DEFS)
                        .into_iter()
                        .flatten()
                        .filter(|f| *f != definer)
                        .map(move |f| (name.clone(), f.clone()))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Map of every symbol with a *single* definition site → its defining file.
/// BTreeMap so iteration (and the fingerprint built from it) is deterministic.
fn unique_defs(index: &Index) -> std::collections::BTreeMap<String, PathBuf> {
    let mut counts: HashMap<&str, (usize, &Path)> = HashMap::new();
    for (path, c) in &index.files {
        for name in &c.data.defs {
            counts
                .entry(name)
                .and_modify(|e| e.0 += 1)
                .or_insert((1, path));
        }
    }
    counts
        .into_iter()
        .filter(|(_, (n, _))| *n == 1)
        .map(|(name, (_, path))| (name.to_string(), path.to_path_buf()))
        .collect()
}

/// One alternation regex over every uniquely-defined symbol name.
fn alt_regex(unique: &std::collections::BTreeMap<String, PathBuf>) -> Option<Regex> {
    if unique.is_empty() {
        return None;
    }
    let mut names: Vec<String> = unique.keys().map(|n| regex::escape(n)).collect();
    names.sort_by_key(|a| std::cmp::Reverse(a.len()));
    Regex::new(&format!(r"\b({})\b", names.join("|"))).ok()
}

/// Dependency files of one source file: every uniquely-defined symbol it
/// references freely (no method/assoc calls), minus itself. Sorted, deduped.
fn file_targets(
    path: &Path,
    content: &str,
    alt: &Regex,
    unique: &std::collections::BTreeMap<String, PathBuf>,
) -> Vec<PathBuf> {
    let mut targets: std::collections::BTreeSet<&Path> = Default::default();
    for m in alt.find_iter(content) {
        if should_skip_match(content.as_bytes(), m.start()) {
            continue;
        }
        if let Some(def) = unique.get(m.as_str()) {
            if def != path {
                targets.insert(def);
            }
        }
    }
    targets.into_iter().map(Path::to_path_buf).collect()
}

/// Transitive "who uses X": the upstream flow chart. Files that directly or
/// indirectly depend on a symbol defined in `symbol`'s file(s), as breadth-first
/// levels (each file at its shortest hop count from the definer). Built from the
/// live [`graph_cached`] edges; cycles are handled by a global visited set.
pub struct Chain {
    pub roots: Vec<PathBuf>,
    pub levels: Vec<(usize, PathBuf)>,
}

pub fn usage_chain(index: &Index, edges: &[(PathBuf, PathBuf)], symbol: &str) -> Chain {
    let mut roots: Vec<PathBuf> = index
        .files
        .iter()
        .filter(|(_, c)| c.data.defs.iter().any(|d| d == symbol))
        .map(|(p, _)| p.clone())
        .collect();
    roots.sort_unstable();
    if roots.is_empty() {
        return Chain {
            roots,
            levels: Vec::new(),
        };
    }

    // Reverse adjacency: `rev[B]` = files that depend on B (its direct users).
    let mut rev: std::collections::HashMap<&Path, Vec<&Path>> = Default::default();
    for (a, b) in edges {
        rev.entry(b.as_path()).or_default().push(a.as_path());
    }

    let mut seen: std::collections::HashSet<&Path> = roots.iter().map(PathBuf::as_path).collect();
    let mut levels: Vec<(usize, PathBuf)> = Vec::new();
    let mut frontier: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
    let mut depth = 1;
    while !frontier.is_empty() {
        let mut next: Vec<&Path> = Vec::new();
        for f in &frontier {
            for &user in rev.get(f).into_iter().flatten() {
                if seen.insert(user) {
                    levels.push((depth, user.to_path_buf()));
                    next.push(user);
                }
            }
        }
        frontier = next;
        depth += 1;
    }
    levels.sort();
    Chain { roots, levels }
}

/// Build the `AGENTS.md` project doc from the analysed index + graph: a concise
/// overview (language/symbol counts) and the most-depended-on files (graph
/// in-degree), with placeholders for the user to fill. Deterministic, no LLM.
pub fn init_doc(root: &Path, index: &Index, edges: &[(PathBuf, PathBuf)]) -> String {
    use std::collections::BTreeMap;
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project");

    let mut by_lang: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for c in index.files.values() {
        let lang = match c.data.lang {
            Some(Lang::Rust) => "Rust",
            Some(Lang::Python) => "Python",
            Some(Lang::JsTs) => "JS/TS",
            Some(Lang::Sql) => "SQL",
            None => "other",
        };
        let e = by_lang.entry(lang).or_default();
        e.0 += 1;
        e.1 += c.data.defs.len();
    }
    let langs: String = by_lang
        .iter()
        .map(|(l, (f, s))| format!("{l} ({f} files, {s} symbols)"))
        .collect::<Vec<_>>()
        .join(", ");

    // In-degree = how many files depend on each file → the core modules.
    let mut indeg: BTreeMap<&Path, usize> = BTreeMap::new();
    for (_, b) in edges {
        *indeg.entry(b.as_path()).or_default() += 1;
    }
    let mut ranked: Vec<(&Path, usize)> = indeg.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let key: String = ranked
        .iter()
        .take(10)
        .map(|(p, n)| {
            format!(
                "- `{}` — used by {n} files\n",
                p.strip_prefix(root).unwrap_or(p).display()
            )
        })
        .collect();

    format!(
        "# {name}\n\n\
         > Auto-generated by `sirbone /init` (AGENTS.md open standard). Edit freely — sirbone and other agent harnesses read this file as project instructions.\n\
         > Keep it a short checklist: add a rule only after a real mistake or a hard constraint, and drop it once the model no longer needs it — every line here is read on each turn.\n\n\
         ## Overview\n\
         - {} source files, {} dependency edges.\n\
         - Languages: {langs}\n\n\
         ## Key modules (most depended-on)\n{key}\n\
         ## Spec-driven workflow\n\
         For non-trivial work, write the intent in a `SPEC.md` first (goal, constraints, \
         acceptance criteria), then ask sirbone to \"implement SPEC.md\". You own the spec; \
         sirbone translates it to code — fewer iterations, less drift.\n\n\
         ## Notes (fill in)\n\
         - **Architecture**: <how the pieces fit together>\n\
         - **Build / test**: <commands>\n\
         - **Conventions**: <style, patterns to follow>\n",
        index.files.len(),
        edges.len(),
    )
}

// --- Graph cache: per-file edges, only changed files are re-scanned ---------

/// One source file's resolved dependencies: its mtime when scanned plus the
/// files it references (paths relative to root).
#[derive(Serialize, Deserialize)]
struct FileRefs {
    mtime: SystemTime,
    targets: Vec<PathBuf>,
}

/// Per-file edge cache keyed by the unique-def table's fingerprint. Edits that
/// don't change the def set (the common case: body-only edits) re-scan just the
/// touched files; a def added/removed/moved changes `names_fp` and forces a
/// full rebuild, because the alternation regex itself changed.
#[derive(Serialize, Deserialize, Default)]
struct GraphCache {
    names_fp: u64,
    files: HashMap<PathBuf, FileRefs>,
}

fn graph_cache_path(root: &Path) -> PathBuf {
    crate::project_store::project_dir(root).join("graph.bin")
}

/// Hash of the unique-def table (name → relative defining file), sorted via
/// BTreeMap iteration. Changes exactly when the alternation regex (or a
/// symbol's resolution target) would — that's the full-rebuild key.
/// (DefaultHasher isn't stable across Rust versions → a toolchain bump forces
/// one harmless rebuild, never stale data.)
fn names_fingerprint(root: &Path, unique: &std::collections::BTreeMap<String, PathBuf>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (name, path) in unique {
        name.hash(&mut h);
        path.strip_prefix(root).unwrap_or(path).hash(&mut h);
    }
    h.finish()
}

/// Pure core of [`graph_cached`]: reuse per-file targets whose mtime is
/// unchanged (when the def set still matches), re-scan the rest in parallel,
/// drop files no longer indexed. Returns the refreshed cache plus the edges.
fn rebuild_graph(
    root: &Path,
    index: &Index,
    old: GraphCache,
) -> (GraphCache, Vec<(PathBuf, PathBuf)>) {
    let unique = unique_defs(index);
    let names_fp = names_fingerprint(root, &unique);
    let old_files = if old.names_fp == names_fp {
        old.files
    } else {
        HashMap::new()
    };

    let mut files: HashMap<PathBuf, FileRefs> = HashMap::new();
    let mut to_scan: Vec<(PathBuf, PathBuf, SystemTime)> = Vec::new(); // (abs, rel, mtime)
    for (abs, cache) in &index.files {
        let rel = abs.strip_prefix(root).unwrap_or(abs).to_path_buf();
        match old_files.get(&rel) {
            Some(fr) if fr.mtime == cache.mtime => {
                files.insert(
                    rel,
                    FileRefs {
                        mtime: fr.mtime,
                        targets: fr.targets.clone(),
                    },
                );
            }
            _ => to_scan.push((abs.clone(), rel, cache.mtime)),
        }
    }
    if let Some(alt) = alt_regex(&unique) {
        let scanned = par_map(to_scan, |(abs, rel, mtime)| {
            let targets: Vec<PathBuf> = read_source(&abs)
                .map(|c| file_targets(&abs, &c, &alt, &unique))
                .unwrap_or_default()
                .into_iter()
                .map(|t| t.strip_prefix(root).unwrap_or(&t).to_path_buf())
                .collect();
            (rel, FileRefs { mtime, targets })
        });
        files.extend(scanned);
    }

    let mut edges: Vec<(PathBuf, PathBuf)> = files
        .iter()
        .flat_map(|(src, fr)| {
            fr.targets
                .iter()
                .map(move |t| (root.join(src), root.join(t)))
        })
        .collect();
    edges.sort();
    edges.dedup();
    (GraphCache { names_fp, files }, edges)
}

/// File→file edges for `root`, incrementally maintained: per-file results are
/// cached in `graph.bin`, so a body-only edit re-scans one file instead of the
/// whole repo (the old all-or-nothing fingerprint re-read every file on any
/// edit). This is what makes repeated `graph`/`chain` queries fast and always
/// current.
pub fn graph_cached(root: &Path, index: &Index) -> Vec<(PathBuf, PathBuf)> {
    let path = graph_cache_path(root);
    let old: GraphCache = std::fs::read(&path)
        .ok()
        .and_then(|b| bincode::deserialize(&b).ok())
        .unwrap_or_default();
    let (cache, edges) = rebuild_graph(root, index, old);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(bytes) = bincode::serialize(&cache) {
        let _ = std::fs::write(&path, bytes);
    }
    edges
}

// --- Persistence (reuses the per-project slug, no repo artifacts) -----------

fn cache_path(root: &Path) -> PathBuf {
    crate::project_store::project_dir(root).join("structure.bin")
}

impl Index {
    /// Load the cached index for `root`, or an empty one if absent/corrupt.
    /// Paths are stored relative to `root`; restored to absolute for use.
    pub fn load(root: &Path) -> Index {
        let files: std::collections::HashMap<PathBuf, FileCache> = std::fs::read(cache_path(root))
            .ok()
            .and_then(|b| bincode::deserialize(&b).ok())
            .unwrap_or_default();
        Index {
            files: files.into_iter().map(|(p, c)| (root.join(p), c)).collect(),
        }
    }

    /// Persist as bincode under `~/.sirbone/projects/<slug>/`, with paths stored
    /// **relative to `root`** so the absolute prefix isn't repeated per file.
    pub fn save(&self, root: &Path) -> Result<()> {
        let path = cache_path(root);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create cache dir {}", dir.display()))?;
        }
        let rel: std::collections::HashMap<&Path, &FileCache> = self
            .files
            .iter()
            .map(|(p, c)| (p.strip_prefix(root).unwrap_or(p.as_path()), c))
            .collect();
        let bytes = bincode::serialize(&rel).context("cannot serialize structure index")?;
        std::fs::write(&path, bytes).context("cannot write structure cache")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_regex_catches_pub_and_async_items() {
        let src = r#"
            pub fn public_fn() {}
            pub async fn async_fn() {}
            pub(crate) fn crate_fn() {}
            fn private_fn() {}
            pub struct MyStruct;
            pub enum MyEnum {}
            pub trait MyTrait {}
            use std::collections::HashMap;
            use crate::foo::Bar;
        "#;
        let s = parse_str(Lang::Rust, src);
        for want in [
            "public_fn",
            "async_fn",
            "crate_fn",
            "private_fn",
            "MyStruct",
            "MyEnum",
            "MyTrait",
        ] {
            assert!(
                s.defs.contains(&want.to_string()),
                "missing def {want}: {:?}",
                s.defs
            );
        }
        assert!(s.imports.iter().any(|i| i.contains("HashMap")));
    }

    #[test]
    fn python_and_sql_extraction() {
        let py = "import os\nfrom a.b import c\nclass Foo:\n    async def bar(self): pass\n";
        let s = parse_str(Lang::Python, py);
        assert!(s.defs.contains(&"Foo".to_string()));
        assert!(s.defs.contains(&"bar".to_string()));
        assert!(s.imports.contains(&"os".to_string()));

        let sql = "CREATE TABLE users (id INT);\nCREATE VIEW active AS SELECT * FROM users;\nFOREIGN KEY (uid) REFERENCES users(id);";
        let s = parse_str(Lang::Sql, sql);
        assert!(s.defs.contains(&"users".to_string()));
        assert!(s.defs.contains(&"active".to_string()));
        assert!(s.imports.contains(&"users".to_string()));
    }

    #[test]
    fn discover_prunes_node_modules_and_respects_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::write(root.join("ignored.rs"), "fn nope() {}").unwrap();
        // huge dependency dir with no .gitignore entry -> hardcoded prune
        let nm = root.join("node_modules").join("pkg");
        std::fs::create_dir_all(&nm).unwrap();
        std::fs::write(nm.join("dep.js"), "function x() {}").unwrap();

        let found: Vec<String> = discover(root)
            .into_iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(found.contains(&"main.rs".to_string()));
        assert!(
            !found.contains(&"dep.js".to_string()),
            "node_modules not pruned: {found:?}"
        );
        assert!(
            !found.contains(&"ignored.rs".to_string()),
            ".gitignore not honoured: {found:?}"
        );
    }

    #[test]
    fn update_reuses_unchanged_and_drops_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = root.join("a.rs");
        std::fs::write(&a, "fn first() {}").unwrap();

        let idx = update(root, Index::default());
        assert_eq!(idx.files.len(), 1);
        assert!(idx.files[&a].data.defs.contains(&"first".to_string()));

        // Unchanged file -> entry reused (same mtime).
        let idx2 = update(root, idx);
        assert!(idx2.files[&a].data.defs.contains(&"first".to_string()));

        // Delete the file -> dropped from the new index.
        std::fs::remove_file(&a).unwrap();
        let idx3 = update(root, idx2);
        assert!(
            idx3.files.is_empty(),
            "deleted file not GC'd: {:?}",
            idx3.files
        );
    }

    fn write_source_at(path: &Path, source: &str, seconds: u64) {
        let mtime = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        std::fs::write(path, source).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(mtime))
            .unwrap();
        assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn update_reparses_when_mtime_moves_backward() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let path = root.join("a.rs");
        write_source_at(&path, "fn original() {}", 1_700_000_060);
        let index = update(root, Index::default());
        // A persisted cache must also refresh after restoring an older file.
        let bytes = bincode::serialize(&index).unwrap();
        let index = bincode::deserialize(&bytes).unwrap();

        write_source_at(&path, "fn replacement() {}", 1_700_000_000);
        let index = update(root, index);
        assert_eq!(index.files[&path].data.defs, ["replacement"]);
        assert_eq!(
            index.files[&path].mtime,
            std::fs::metadata(&path).unwrap().modified().unwrap()
        );
    }

    #[test]
    fn find_references_whole_word_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("def.rs"), "fn App() {}").unwrap();
        std::fs::write(root.join("user.rs"), "fn x() { App(); }").unwrap();
        std::fs::write(root.join("nomatch.rs"), "fn y() { Apple(); }").unwrap();

        let refs: Vec<String> = find_references(root, "App")
            .into_iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(refs.contains(&"user.rs".to_string()));
        assert!(refs.contains(&"def.rs".to_string()));
        assert!(
            !refs.contains(&"nomatch.rs".to_string()),
            "Apple matched App: {refs:?}"
        );
    }

    #[test]
    fn find_references_scans_beyond_parsed_languages() {
        // The parsed-source whitelist (rs/py/js/ts/sql) is an indexing concern.
        // A reference scan that inherits it answers "no references" on a Go repo
        // and silently drops manifests, docs and CI — so it must not.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("main.go"), "func Widget() {}").unwrap();
        std::fs::write(root.join("README.md"), "call `Widget` first").unwrap();
        std::fs::write(root.join("ci.yml"), "run: Widget --check").unwrap();
        std::fs::write(root.join("lib.rs"), "fn other() {}").unwrap();

        let refs = names(&find_references(root, "Widget"));
        for f in ["main.go", "README.md", "ci.yml"] {
            assert!(refs.contains(&f.to_string()), "{f} missed: {refs:?}");
        }
        assert!(!refs.contains(&"lib.rs".to_string()), "{refs:?}");

        let lines = find_reference_lines(root, "Widget", 3, false);
        assert_eq!(
            names(&lines.iter().map(|r| r.path.clone()).collect::<Vec<_>>()).len(),
            3
        );
    }

    #[test]
    fn reference_scan_never_opens_secret_files() {
        // `.gitignore` normally hides a `.env`, but an uncommitted one is exactly
        // where it does not — and a whole-word hit would print the line, secret
        // and all. `count_occurrences` stays on the parsed corpus, so a doc
        // mention must not inflate a grounded numeric claim either.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".env"), "TOKEN=sk-secret-TOKEN").unwrap();
        std::fs::write(root.join("app.rs"), "let TOKEN = 1;").unwrap();
        std::fs::write(root.join("notes.md"), "TOKEN is read from env").unwrap();

        let refs = names(&find_references(root, "TOKEN"));
        assert!(
            !refs.contains(&".env".to_string()),
            "secret scanned: {refs:?}"
        );
        assert!(refs.contains(&"notes.md".to_string()), "{refs:?}");
        assert_eq!(count_occurrences(root, "TOKEN"), 1, "doc mention counted");
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn callers_finds_type_usage_without_parens() {
        // a.rs defines Foo (a struct, never used as `Foo(`) and fn alpha calling beta.
        // b.rs defines beta and uses Foo as a return type → the key case the
        // `word(` heuristic would miss.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("a.rs"),
            "pub struct Foo {}\npub fn alpha() { beta(); }",
        )
        .unwrap();
        std::fs::write(root.join("b.rs"), "pub fn beta() -> Foo { Foo {} }").unwrap();
        let index = update(root, Index::default());

        let c = callers(&index, "Foo");
        assert_eq!(names(&c.defined_in), ["a.rs"]);
        assert_eq!(
            names(&c.referenced_by),
            ["b.rs"],
            "type usage `-> Foo` not found"
        );

        let c = callers(&index, "beta");
        assert_eq!(names(&c.defined_in), ["b.rs"]);
        assert_eq!(names(&c.referenced_by), ["a.rs"], "call `beta()` not found");
    }

    #[test]
    fn callees_resolves_cross_file_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub struct Foo {}").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn beta() -> Foo { beta(); Foo {} }").unwrap();
        let index = update(root, Index::default());

        // beta is defined in b.rs; it references Foo (a.rs) and itself (skipped).
        let deps = callees(&index, "beta");
        let rendered: Vec<(String, String)> = deps
            .into_iter()
            .map(|(s, p)| (s, p.file_name().unwrap().to_string_lossy().into_owned()))
            .collect();
        assert_eq!(rendered, [("Foo".to_string(), "a.rs".to_string())]);
    }

    #[test]
    fn graph_rebuild_is_incremental_and_correct() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub struct Foo {}").unwrap();
        let b = root.join("b.rs");
        std::fs::write(&b, "pub fn beta() {}").unwrap();

        let idx = update(root, Index::default());
        let (cache, edges) = rebuild_graph(root, &idx, GraphCache::default());
        assert!(edges.is_empty(), "no references yet: {edges:?}");

        // Body-only edit (def set unchanged → names_fp stable → only b.rs is
        // re-scanned): the new Foo reference must still surface as an edge.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&b, "pub fn beta() -> Foo { Foo {} }").unwrap();
        let idx = update(root, idx);
        let (cache, edges) = rebuild_graph(root, &idx, cache);
        assert_eq!(edges, [(b.clone(), root.join("a.rs"))]);

        // Def-set change (new file/symbol → names_fp changes → full rebuild).
        std::fs::write(root.join("c.rs"), "pub fn gamma() { beta(); }").unwrap();
        let idx = update(root, idx);
        let (cache, edges) = rebuild_graph(root, &idx, cache);
        assert!(
            edges.contains(&(root.join("c.rs"), b.clone())),
            "new edge missing: {edges:?}"
        );

        // Deleted file → its cache entry and edges are dropped.
        std::fs::remove_file(root.join("c.rs")).unwrap();
        let idx = update(root, idx);
        let (_, edges) = rebuild_graph(root, &idx, cache);
        assert_eq!(
            edges,
            [(b.clone(), root.join("a.rs"))],
            "stale edge survived deletion"
        );
    }

    #[test]
    fn graph_refreshes_when_mtime_moves_backward() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = root.join("a.rs");
        let b = root.join("b.rs");
        let caller = root.join("caller.rs");
        std::fs::write(&a, "pub fn alpha() {}").unwrap();
        std::fs::write(&b, "pub fn beta() {}").unwrap();
        write_source_at(&caller, "pub fn caller() { alpha(); }", 1_700_000_060);
        let index = update(root, Index::default());
        let (cache, edges) = rebuild_graph(root, &index, GraphCache::default());
        assert_eq!(edges, [(caller.clone(), a)]);
        let fingerprint = cache.names_fp;
        let bytes = bincode::serialize(&cache).unwrap();
        let cache = bincode::deserialize(&bytes).unwrap();

        // Keep all definitions identical so full name-table invalidation cannot
        // hide a stale per-file edge cache.
        write_source_at(&caller, "pub fn caller() { beta(); }", 1_700_000_000);
        let index = update(root, index);
        let (cache, edges) = rebuild_graph(root, &index, cache);
        assert_eq!(cache.names_fp, fingerprint);
        assert_eq!(edges, [(caller, b)]);
    }

    #[test]
    fn signatures_capture_params_and_return_types() {
        let s = parse_str(
            Lang::Rust,
            "pub fn auth(user: &str, n: [u8; 4]) -> Result<(), E> {\n}",
        );
        assert_eq!(
            s.sigs,
            ["pub fn auth(user: &str, n: [u8; 4]) -> Result<(), E>"]
        );
        let s = parse_str(Lang::Rust, "pub struct Foo;\n");
        assert_eq!(s.sigs, ["pub struct Foo"]);
        // multi-line param list collapses to one line, stops at `{`
        let s = parse_str(
            Lang::Rust,
            "fn multi(\n    a: u32,\n    b: u32,\n) -> u32 {\n",
        );
        assert_eq!(s.sigs, ["fn multi( a: u32, b: u32, ) -> u32"]);
        // Python: `:` inside parens/brackets/braces must not terminate
        let s = parse_str(
            Lang::Python,
            "def f(x: int = 1, m={'a': 1}) -> dict[str, int]:\n    pass\n",
        );
        assert_eq!(s.sigs, ["def f(x: int = 1, m={'a': 1}) -> dict[str, int]"]);
        // JS arrow keeps the arrow, drops the body
        let s = parse_str(Lang::JsTs, "export const go = async (a, b) => a + b\n");
        assert_eq!(s.sigs, ["export const go = async (a, b) =>"]);
        let s = parse_str(Lang::JsTs, "function fetchAll(urls) {\n  return 1;\n}");
        assert_eq!(s.sigs, ["function fetchAll(urls)"]);
        // blank line before the decl: `^\s*` starts the match there — the sig
        // must not come out empty (regression)
        let s = parse_str(Lang::Rust, "}\n\npub fn after_blank(x: u32) {}");
        assert_eq!(s.sigs, ["pub fn after_blank(x: u32)"]);
    }

    #[test]
    fn sigs_stay_aligned_with_defs() {
        let s = parse_str(Lang::Rust, "pub fn zeta() {}\npub fn alpha(x: u32) {}");
        assert_eq!(s.defs, ["alpha", "zeta"]);
        assert_eq!(s.sigs, ["pub fn alpha(x: u32)", "pub fn zeta()"]);
        // SQL has no useful signature — name doubles as sig, alignment holds
        let s = parse_str(Lang::Sql, "CREATE TABLE users (id INT);");
        assert_eq!(s.defs, s.sigs);
    }

    #[test]
    fn long_signature_truncated() {
        let src = format!("fn long({}) {{}}", "a: u64, ".repeat(40));
        let s = parse_str(Lang::Rust, &src);
        assert_eq!(s.defs, ["long"]);
        assert!(s.sigs[0].len() <= MAX_SIG_LEN + '…'.len_utf8());
        assert!(s.sigs[0].ends_with('…'), "no ellipsis: {}", s.sigs[0]);
    }

    #[test]
    fn init_doc_has_overview_and_key_modules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub struct Foo {}").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn bridge() -> Foo { Foo {} }").unwrap();
        let index = update(root, Index::default());
        let md = init_doc(root, &index, &graph_cached(root, &index));
        assert!(md.contains("## Overview"));
        assert!(md.contains("Rust (2 files"));
        assert!(
            md.contains("a.rs"),
            "key module a.rs (used by b.rs) missing: {md}"
        );
    }

    #[test]
    fn usage_chain_is_transitive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub struct Foo {}").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn bridge() -> Foo { Foo {} }").unwrap();
        std::fs::write(root.join("c.rs"), "pub fn top() { bridge(); }").unwrap();
        let index = update(root, Index::default());

        let ch = usage_chain(&index, &graph_cached(root, &index), "Foo");
        assert_eq!(names(&ch.roots), ["a.rs"]);
        let levels: Vec<(usize, String)> = ch.levels.iter().map(|(d, p)| (*d, file(p))).collect();
        assert!(
            levels.contains(&(1, "b.rs".into())),
            "direct user missing: {levels:?}"
        );
        assert!(
            levels.contains(&(2, "c.rs".into())),
            "transitive user missing: {levels:?}"
        );
    }

    #[test]
    fn graph_links_unique_defs_cross_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub struct Foo {}").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn beta() -> Foo { Foo {} }").unwrap();
        std::fs::write(root.join("c.rs"), "pub fn gamma() { beta(); }").unwrap();
        let index = update(root, Index::default());

        let edges: Vec<(String, String)> = graph_cached(root, &index)
            .into_iter()
            .map(|(a, b)| (file(&a), file(&b)))
            .collect();
        // b uses Foo (a); c calls beta (b). No self-edges.
        assert!(edges.contains(&("b.rs".into(), "a.rs".into())));
        assert!(edges.contains(&("c.rs".into(), "b.rs".into())));
        assert!(!edges.iter().any(|(a, b)| a == b));
    }

    fn file(p: &Path) -> String {
        p.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn disambiguation_drops_method_and_assoc_calls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub fn alpha() {}").unwrap();
        // method call on a chain (newline before `.`) + associated `Foo::alpha`
        std::fs::write(
            root.join("b.rs"),
            "pub fn beta() {\n    obj\n        .alpha();\n    Foo::alpha();\n}",
        )
        .unwrap();
        // genuine free call
        std::fs::write(root.join("c.rs"), "pub fn gamma() { alpha(); }").unwrap();
        let index = update(root, Index::default());

        let c = callers(&index, "alpha");
        assert_eq!(names(&c.defined_in), ["a.rs"]);
        assert_eq!(
            names(&c.referenced_by),
            ["c.rs"],
            "method/assoc calls must not count: {:?}",
            names(&c.referenced_by)
        );
        assert_eq!(names(&c.name_only_by), ["b.rs"], "but must stay visible");
    }

    #[test]
    fn callers_skips_foreign_rust_macro_and_its_import() {
        // `fn execute` in the project; c.rs uses crossterm's `execute!` macro
        // (import + invocation) — not a caller. d.rs really calls `execute()`.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub fn execute() {}").unwrap();
        std::fs::write(
            root.join("c.rs"),
            "#![allow(x)]\nuse crossterm::{\n    cursor,\n    execute,\n};\npub fn draw() { execute!(out, x); }",
        )
        .unwrap();
        std::fs::write(
            root.join("d.rs"),
            "pub fn run() { if a != b { execute(); } }",
        )
        .unwrap();
        let index = update(root, Index::default());

        let c = callers(&index, "execute");
        assert_eq!(names(&c.referenced_by), ["d.rs"]);
        assert!(c.name_only_by.is_empty(), "{:?}", names(&c.name_only_by));
    }

    #[test]
    fn vendored_files_leave_corpus_but_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("media/vendor")).unwrap();
        std::fs::write(root.join("a.rs"), "pub fn widget() {}").unwrap();
        std::fs::write(root.join("media/vendor/lib.js"), "function widget() {}").unwrap();
        std::fs::write(root.join("hl.min.js"), "var widget=1;").unwrap();
        std::fs::write(root.join("vendored_notes.md"), "widget").unwrap();

        assert_eq!(
            names(&find_references(root, "widget")),
            ["a.rs", "vendored_notes.md"]
        );
        assert!(discover(root).iter().all(|(p, _)| !is_vendored(root, p)));
        assert_eq!(
            names(&vendored_references(root, "widget")),
            ["hl.min.js", "lib.js"]
        );
        // A checkout that itself sits under a `vendor/` dir is not vendored.
        assert!(!is_vendored(
            &root.join("media/vendor"),
            &root.join("media/vendor/lib.js")
        ));
    }

    #[test]
    fn callers_keeps_method_callers_and_ignores_comments() {
        // Regression (2026-11-25, `start_plan`): a method defined in two files,
        // called only as `x.method()` elsewhere, plus a comment mention. Before,
        // every real caller was dropped and the comment was the sole "caller".
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.rs"), "pub fn start_plan() {}").unwrap();
        std::fs::write(root.join("b.rs"), "pub fn start_plan() {}").unwrap();
        std::fs::write(root.join("c.rs"), "pub fn go() { tools.start_plan(); }").unwrap();
        std::fs::write(
            root.join("d.rs"),
            "// `start_plan` above\npub fn note() { let s = \"start_plan\"; }",
        )
        .unwrap();
        let index = update(root, Index::default());

        let c = callers(&index, "start_plan");
        assert_eq!(names(&c.defined_in), ["a.rs", "b.rs"]);
        assert!(c.referenced_by.is_empty(), "{:?}", names(&c.referenced_by));
        assert_eq!(
            names(&c.name_only_by),
            ["c.rs"],
            "comment/string counted or caller lost"
        );
    }

    #[test]
    fn module_path_call_is_kept() {
        // `crate::a::alpha()` — lowercase module qualifier → a real edge, kept.
        let bytes = b"crate::a::alpha()";
        let start = bytes.len() - "alpha()".len();
        assert!(
            !should_skip_match(bytes, start),
            "module-path free call wrongly dropped"
        );
        // `Foo::alpha()` — type qualifier → dropped.
        let bytes = b"Foo::alpha()";
        assert!(should_skip_match(bytes, bytes.len() - "alpha()".len()));
        // `$alpha` (JS) — sub-identifier → dropped.
        assert!(should_skip_match(b"$alpha", 1));
    }

    #[test]
    fn comment_ending_in_dot_is_not_a_method_chain() {
        // Regression (ts_diff 2026-11-25): the whitespace walk-back crossed the
        // newline and read a comment's final `.` as `.alpha` → caller dropped.
        let bytes = b"fn g() {\n    // done.\n    alpha();\n}";
        let start = bytes.windows(5).position(|w| w == b"alpha").unwrap();
        assert!(!should_skip_match(bytes, start), "free call dropped");
        // A real chain on the next line is still a method call.
        let bytes = b"obj\n    .alpha()";
        assert!(should_skip_match(bytes, bytes.len() - "alpha()".len()));
        // Same-line `.` stays a method call even with `//` later in the file.
        assert!(should_skip_match(b"x.alpha() // ok.", 2));
    }

    #[test]
    fn test_module_defs_excluded() {
        let src = "pub fn real() {}\n\n#[cfg(test)]\nmod tests {\n    fn helper() {}\n    fn file() {}\n}";
        let s = parse_str(Lang::Rust, src);
        assert!(s.defs.contains(&"real".to_string()));
        assert!(
            !s.defs.contains(&"helper".to_string()),
            "test-module def leaked: {:?}",
            s.defs
        );
        assert!(!s.defs.contains(&"file".to_string()));
        // a lone `#[cfg(test)] fn` must NOT truncate real code after it
        let src2 = "#[cfg(test)]\nfn only_test() {}\npub fn after() {}";
        assert!(parse_str(Lang::Rust, src2)
            .defs
            .contains(&"after".to_string()));
        // the pattern inside a doc-comment/string must NOT truncate (regression:
        // line-start anchor) — `real_after` is declared below such a mention.
        let src3 = "/// see #[cfg(test)] mod tests for examples\npub fn real_after() {}";
        assert!(
            parse_str(Lang::Rust, src3)
                .defs
                .contains(&"real_after".to_string()),
            "doc-comment mention truncated real code"
        );
    }

    #[test]
    fn caps_skip_minified_and_binary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("ok.rs"), "pub fn real() {}").unwrap();
        // one 300-char line → mean line > 255 → minified → skipped
        std::fs::write(root.join("min.js"), format!("var x={};", "a".repeat(300))).unwrap();
        // NUL byte → binary → skipped
        std::fs::write(root.join("blob.py"), "def f():\0\n    pass").unwrap();
        let index = update(root, Index::default());

        let kept: Vec<String> = index.files.keys().map(|p| file(p)).collect();
        assert!(kept.contains(&"ok.rs".to_string()));
        assert!(
            !kept.contains(&"min.js".to_string()),
            "minified not skipped: {kept:?}"
        );
        assert!(
            !kept.contains(&"blob.py".to_string()),
            "binary not skipped: {kept:?}"
        );
    }

    /// One long string literal in an ordinary source file must not drop the
    /// whole file: `src/main.rs` (one 1258-byte line, mean 42) vanished from the
    /// index and from grep's routed view. A long line padded out with blank
    /// lines is still a blob.
    #[test]
    fn one_long_line_keeps_source_but_padded_blob_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let body: String = (0..50).map(|i| format!("pub fn f{i}() {{}}\n")).collect();
        let long = format!("const S: &str = \"{}\";\n", "x".repeat(1200));
        std::fs::write(root.join("main.rs"), format!("{body}{long}{body}")).unwrap();
        let padded = format!("var x={};{}", "a".repeat(5000), "\n".repeat(200));
        std::fs::write(root.join("padded.js"), padded).unwrap();
        assert!(read_source(&root.join("main.rs")).is_some());
        assert!(read_source(&root.join("padded.js")).is_none());
        let index = update(root, Index::default());
        assert!(!declarations(&index, "f7").is_empty());
    }
}
