//! Layered JSON config: global `~/.sirbone/config.json` overlaid with the
//! per-project `~/.sirbone/projects/<slug>/config.json` (same shape as global).
//!
//! Section semantics: object sections (`permissions`, `oracle`, `cli`) are
//! **deep-merged** — the global section provides defaults and the project file
//! overrides individual keys, so a project that sets only one key no longer
//! silently drops the rest. For `permissions`, the `allow`/`soft_deny` arrays
//! are **unioned** (a project never silently loses a curated global deny rule);
//! other arrays (e.g. `environment`) are replaced by the project's value.
//! Allowlist sections (`skills.enabled`, `mcp.enabled`) are read from the
//! project file only — a project opts in to nothing by default.
//!
//! Both files are optional; a missing or malformed file contributes nothing and
//! is never an error.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value};

/// Global config path (`~/.sirbone/config.json`), if a home dir is resolvable.
pub fn global_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".sirbone/config.json"))
}

/// Global env path (`~/.sirbone/.env`), if a home dir is resolvable. Loaded at
/// startup with lower precedence than the process environment and the project's
/// `.env`, so a single global file configures credentials once for every
/// directory. Uses `dirs::home_dir()` (HOME on unix, USERPROFILE on Windows) so
/// `sirbone login` works on native Windows shells, matching `project_store`.
pub fn global_env_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".sirbone/.env"))
}

/// ChatGPT/Codex OAuth credentials (`~/.sirbone/codex-auth.json`). Kept out of
/// `.env` because `write_env()` regenerates that file from scratch on every
/// login and would clobber the token.
pub fn codex_auth_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".sirbone/codex-auth.json"))
}

/// The bundled `.env` template, embedded so the installed binary can seed it
/// without the repo checkout present (see `ensure_global_env`).
pub const ENV_TEMPLATE: &str = include_str!("../.env.example");

/// Outcome of seeding the global env file, for the caller to render.
pub struct LoginInfo {
    pub path: PathBuf,
    pub created: bool,
}

/// Ensure `~/.sirbone/.env` exists, seeded from [`ENV_TEMPLATE`] (perms `0600` on
/// unix). Never overwrites an existing file — that would clobber the user's key.
pub fn ensure_global_env() -> std::io::Result<LoginInfo> {
    let path = global_env_path()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "HOME is not set"))?;
    ensure_env_at(path)
}

/// Path-explicit core of [`ensure_global_env`] (no `HOME` lookup, so it's testable).
fn ensure_env_at(path: PathBuf) -> std::io::Result<LoginInfo> {
    if path.exists() {
        return Ok(LoginInfo {
            path,
            created: false,
        });
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, ENV_TEMPLATE)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(LoginInfo {
        path,
        created: true,
    })
}

/// Per-project config path (`~/.sirbone/projects/<slug>/config.json`) for the
/// working directory. State lives under the home sirbone dir, not in the repo.
pub fn project_path() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    Some(project_path_for(&cwd))
}

/// Per-project config path for an explicit working directory.
pub fn project_path_for(cwd: &Path) -> PathBuf {
    crate::project_store::project_dir(cwd).join("config.json")
}

/// Atomically update the project config rooted at `cwd`, preserving unrelated keys.
pub fn update_project_config(
    cwd: &Path,
    update: impl FnOnce(&mut Map<String, Value>) -> std::io::Result<()>,
) -> std::io::Result<PathBuf> {
    let path = project_path_for(cwd);
    // Loading configuration is intentionally tolerant, but a mutating wizard
    // must never replace an unreadable/malformed file with a fresh document.
    let mut root = if path.exists() {
        let bytes = std::fs::read(&path)?;
        serde_json::from_slice(&bytes).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("cannot update malformed config {}: {error}", path.display()),
            )
        })?
    } else {
        Value::Object(Map::new())
    };
    let object = root
        .as_object_mut()
        .ok_or_else(|| std::io::Error::other("config root is not an object"))?;
    update(object)?;
    write_json_atomic(&path, &root)?;
    Ok(path)
}

pub(crate) fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), stamp));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(serde_json::to_string_pretty(value)?.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn read(path: Option<PathBuf>) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path?).ok()?).ok()
}

/// A top-level object section, deep-merging global + project (see module docs).
pub fn section(key: &str) -> Option<Value> {
    merge_section(
        key,
        read(global_path())
            .as_ref()
            .and_then(|v| v.get(key).cloned()),
        read(project_path())
            .as_ref()
            .and_then(|v| v.get(key).cloned()),
    )
}

/// Token spend cap (`spend_cap` section, Feature C). `Some(max_tokens)` only when
/// `enabled` is true and `max_tokens > 0`; otherwise `None` (disabled — the
/// default, since not every provider bills per token). `window` is currently
/// always per-session (daily persistence deferred).
pub fn spend_cap() -> Option<u64> {
    let s = section("spend_cap")?;
    if !s.get("enabled").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    s.get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|&m| m > 0)
}

/// Whether a finished background job wakes the agent with a new turn
/// (`jobs.auto_wake`, default `true`; set `false` to only show the ✓/✗ block).
pub fn jobs_auto_wake() -> bool {
    auto_wake_from(section("jobs").as_ref())
}

fn auto_wake_from(jobs: Option<&Value>) -> bool {
    jobs.and_then(|s| s.get("auto_wake")?.as_bool())
        .unwrap_or(true)
}

/// Whether to offer a next-prompt suggestion after each run (`suggestions.enabled`,
/// default `false`: it is one extra LLM call per run).
pub fn prompt_suggestions() -> bool {
    section("suggestions")
        .and_then(|s| s.get("enabled")?.as_bool())
        .unwrap_or(false)
}

/// REPL color theme name (`cli.theme` string: `dark`/`light`/`none`), with the
/// project file's `cli` section replacing the global one. `SIRBONE_THEME` and
/// `NO_COLOR` take precedence over this (see `render::ColorTheme::load`).
pub fn cli_theme() -> Option<String> {
    section("cli")?.get("theme")?.as_str().map(str::to_string)
}

/// Filter the provider's `/models` list down to the models actually usable.
/// Two layers, both optional:
/// 1. Built-in plan allowlists for endpoints that serve a subscription with a
///    subset of the catalog — z.ai's GLM Coding Plan lists every API model but
///    only serves GLM-5.4 / GLM-5.3 / GLM-5.3-Flash(/FlashX); off-plan picks are
///    silently remapped server-side, so hiding them prevents misleading choices.
/// 2. `models.allow` / `models.drop` string arrays in config (global merged with
///    project, substring match, case-insensitive): `allow` keeps only matching
///    ids, `drop` removes matching ids (applied after `allow`).
///
/// Unmatched endpoint + no config = list returned untouched.
pub fn filter_models(base_url: &str, models: Vec<String>) -> Vec<String> {
    let base = base_url.to_ascii_lowercase();
    // Known subscription endpoints whose /models over-shares the API catalog.
    const PLAN_ALLOWLISTS: &[(&str, &[&str])] = &[
        (
            "api.z.ai",
            &["glm-5.4", "glm-5.3", "glm-5.3-flash", "glm-5.3-flashx"],
        ),
    ];
    let plan_allowed: Option<&[&str]> = PLAN_ALLOWLISTS
        .iter()
        .find(|(prefix, _)| base.contains(prefix))
        .map(|(_, allow)| *allow);
    let cfg = section("models");
    let allow: Vec<String> = cfg
        .as_ref()
        .and_then(|s| s.get("allow"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let drop: Vec<String> = cfg
        .as_ref()
        .and_then(|s| s.get("drop"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let matches = |id: &str, patterns: &[String]| {
        patterns
            .iter()
            .any(|p| id.to_ascii_lowercase().contains(&p.to_ascii_lowercase()))
    };
    models
        .into_iter()
        .filter(|id| {
            plan_allowed
                .map(|allow| allow.iter().any(|a| id.eq_ignore_ascii_case(a)))
                .unwrap_or(true)
        })
        .filter(|id| allow.is_empty() || matches(id, &allow))
        .filter(|id| !matches(id, &drop))
        .collect()
}

/// Skill names enabled for the **current project** (`skills.enabled` array in
/// `~/.sirbone/projects/<slug>/config.json`). Allowlist semantics: a project
/// with no config enables nothing — every skill is off until opted in here, so
/// global enables are intentionally ignored. Read at startup by `scan_skills`.
pub fn skills_enabled() -> Vec<String> {
    string_array(read(project_path()).as_ref(), "skills", "enabled")
}

/// Persist the project's `skills.enabled` allowlist. See [`set_project_array`].
pub fn set_skills_enabled(names: &[String]) -> std::io::Result<()> {
    set_project_array("skills", "enabled", names)
}

/// Append a glob to the **per-project** `permissions.allow` list (dedup),
/// preserving every other permission key. Backs the interactive "allow always"
/// choice: the rule persists across sessions like Claude Code's
/// `settings.local.json`. Reads only the project-level array so a global rule is
/// never duplicated into the project file.
pub fn add_project_allow(glob: &str) -> std::io::Result<()> {
    let mut allow = string_array(read(project_path()).as_ref(), "permissions", "allow");
    if !allow.iter().any(|g| g == glob) {
        allow.push(glob.to_string());
    }
    set_project_array("permissions", "allow", &allow)
}

/// MCP server names enabled for the **current project** (`mcp.enabled` array).
/// Same allowlist semantics as [`skills_enabled`]: nothing runs until opted in.
pub fn mcp_enabled() -> Vec<String> {
    string_array(read(project_path()).as_ref(), "mcp", "enabled")
}

/// Persist the project's `mcp.enabled` allowlist. See [`set_project_array`].
pub fn set_mcp_enabled(names: &[String]) -> std::io::Result<()> {
    set_project_array("mcp", "enabled", names)
}

/// Drop keys made obsolete by the catalog/allowlist migration from the global
/// `config.json`: `mcpServers` (definitions now live in `~/.sirbone/mcp.json`)
/// and the dead `skills.disabled` (superseded by per-project `skills.enabled`).
/// Only writes when something was actually removed. Call **after** the MCP
/// catalog migration has safely copied the servers out.
pub fn strip_obsolete_global_keys() {
    let Some(path) = global_path() else { return };
    let Some(mut root) = read(Some(path.clone())) else {
        return;
    };
    let Some(obj) = root.as_object_mut() else {
        return;
    };
    let mut changed = obj.remove("mcpServers").is_some();
    if let Some(Value::Object(skills)) = obj.get_mut("skills") {
        changed |= skills.remove("disabled").is_some();
        if skills.is_empty() {
            obj.remove("skills"); // drop an emptied section to keep the file tidy
        }
    }
    if changed {
        if let Ok(text) = serde_json::to_string_pretty(&root) {
            let _ = std::fs::write(&path, text);
        }
    }
}

/// Pull `root[section][key]` as a string array, else empty. (pure)
fn string_array(root: Option<&Value>, section: &str, key: &str) -> Vec<String> {
    root.and_then(|v| v.get(section))
        .and_then(|v| v.get(key))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Write `<section>.<key> = names` into the **per-project** config file,
/// preserving every other key. Creates the file/dir if absent. Errors propagate
/// so a write failure can be surfaced. Project-scoped because enablement is a
/// per-project choice (a project starts with everything off).
fn set_project_array(section: &str, key: &str, names: &[String]) -> std::io::Result<()> {
    let cwd = std::env::current_dir()?;
    update_project_config(&cwd, |obj| {
        let sect = obj
            .entry(section)
            .or_insert_with(|| Value::Object(Map::new()));
        let sm = sect
            .as_object_mut()
            .ok_or_else(|| std::io::Error::other(format!("config `{section}` is not an object")))?;
        sm.insert(key.into(), Value::from(names));
        Ok(())
    })
    .map(|_| ())
}

/// Merge a global and project section value. Pure.
fn merge_section(_key: &str, global: Option<Value>, project: Option<Value>) -> Option<Value> {
    match (global, project) {
        (None, None) => None,
        (None, Some(p)) | (Some(p), None) => Some(p),
        (Some(g), Some(p)) => Some(merge_objects(g, p)),
    }
}

/// Deep-merge two object values: `overlay` (project) overrides `base` (global)
/// key-by-key; `permissions.allow`/`soft_deny` arrays are unioned so a project
/// can't drop a global rule. Non-objects: overlay wins.
fn merge_objects(mut base: Value, overlay: Value) -> Value {
    let Some(overlay_map) = overlay.as_object().cloned() else {
        return overlay;
    };
    let Some(base_map) = base.as_object_mut() else {
        return Value::Object(overlay_map);
    };
    for (k, ov) in overlay_map {
        let union_arrays = matches!(k.as_str(), "allow" | "soft_deny");
        match (base_map.remove(&k), &ov) {
            (Some(Value::Array(mut g)), Value::Array(p)) if union_arrays => {
                for v in p {
                    if !g.contains(v) {
                        g.push(v.clone());
                    }
                }
                base_map.insert(k, Value::Array(g));
            }
            _ => {
                base_map.insert(k, ov);
            }
        }
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jobs_auto_wake_defaults_on_and_honours_opt_out() {
        assert!(auto_wake_from(None));
        assert!(auto_wake_from(Some(&json!({}))));
        assert!(auto_wake_from(Some(&json!({"auto_wake": true}))));
        assert!(!auto_wake_from(Some(&json!({"auto_wake": false}))));
        // Non-bool junk falls back to the default rather than disabling it.
        assert!(auto_wake_from(Some(&json!({"auto_wake": "no"}))));
    }

    #[test]
    fn atomic_writer_replaces_a_complete_json_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{\"old\":true}\n").unwrap();

        write_json_atomic(&path, &json!({"new": {"value": 3}})).unwrap();

        let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored, json!({"new": {"value": 3}}));
        assert!(
            std::fs::read_dir(dir.path()).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("tmp")),
            "temporary sibling must be removed after rename"
        );
    }

    #[test]
    fn ensure_env_at_seeds_then_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sirbone/.env");

        // First call seeds the file from the template.
        let first = ensure_env_at(path.clone()).unwrap();
        assert!(first.created);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ENV_TEMPLATE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "global env must be private (0600)");
        }

        // Second call must leave the user's edits untouched (no clobber).
        std::fs::write(&path, "ANTHROPIC_AUTH_TOKEN=sk-secret\n").unwrap();
        let second = ensure_env_at(path.clone()).unwrap();
        assert!(!second.created);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "ANTHROPIC_AUTH_TOKEN=sk-secret\n"
        );
    }

    #[test]
    fn filter_models_applies_plan_allowlist_and_config_layers() {
        let catalog = vec![
            "glm-4.5".into(),
            "glm-4.6".into(),
            "glm-5.3".into(),
            "glm-5.3-flash".into(),
            "glm-5.4".into(),
        ];
        // z.ai endpoint: built-in allowlist keeps only the plan models (a Coding
        // Plan key silently remaps off-plan ids on both /api/coding and /api paths).
        let filtered = filter_models("https://api.z.ai/api/coding/paas/v4", catalog.clone());
        assert_eq!(filtered, vec!["glm-5.3", "glm-5.3-flash", "glm-5.4"]);
        // Standard z.ai path is filtered too: the plan key remaps there as well.
        assert_eq!(
            filter_models("https://api.z.ai/api/paas/v4", catalog.clone()),
            vec!["glm-5.3", "glm-5.3-flash", "glm-5.4"]
        );
        // Unknown endpoint without config: untouched.
        assert_eq!(
            filter_models("https://api.groq.com/openai/v1", vec!["llama-3".into()]),
            vec!["llama-3"]
        );
    }

    #[test]
    fn section_merges_global_with_project_overrides() {
        let global = json!({ "test_command": "cargo test" });
        let project = json!({ "test_command": "pytest" });
        // Project key overrides the global one.
        assert_eq!(
            merge_section("oracle", Some(global.clone()), Some(project)).unwrap()["test_command"],
            "pytest"
        );
        // Falls back to global when the project omits the section.
        assert_eq!(
            merge_section("oracle", Some(global), None).unwrap()["test_command"],
            "cargo test"
        );
        // Neither defines it → None.
        assert!(merge_section("oracle", None, None).is_none());
        // Deep merge: a project key doesn't drop an unrelated global key.
        let merged = merge_section(
            "oracle",
            Some(json!({ "test_command": "cargo test" })),
            Some(json!({ "max_attempts": 5 })),
        )
        .unwrap();
        assert_eq!(merged["test_command"], "cargo test");
        assert_eq!(merged["max_attempts"], 5);
    }

    #[test]
    fn permissions_allow_soft_deny_are_unioned() {
        // A project must not silently drop a curated global allow/soft_deny rule.
        let global = json!({ "allow": ["Bash(ls*)"], "soft_deny": ["Bash(rm -rf*)"], "environment": ["g.env"] });
        let project = json!({ "allow": ["Bash(cat*)"], "soft_deny": ["Bash(dd*)"], "environment": ["p.env"] });
        let m = merge_section("permissions", Some(global), Some(project)).unwrap();
        let allow = m["allow"].as_array().unwrap();
        assert!(allow.contains(&json!("Bash(ls*)")));
        assert!(allow.contains(&json!("Bash(cat*)")));
        let deny = m["soft_deny"].as_array().unwrap();
        assert!(deny.contains(&json!("Bash(rm -rf*)")));
        assert!(deny.contains(&json!("Bash(dd*)")));
        // environment is NOT a union key — the project's value replaces global.
        assert_eq!(m["environment"].as_array().unwrap(), &vec![json!("p.env")]);
    }

    #[test]
    fn string_array_reads_section_key_else_empty() {
        let v = json!({ "skills": { "enabled": ["tdd", "diagnose"] } });
        assert_eq!(
            string_array(Some(&v), "skills", "enabled"),
            vec!["tdd", "diagnose"]
        );
        // Missing key, wrong type, missing section, and absent root all yield empty.
        assert!(string_array(Some(&json!({ "skills": {} })), "skills", "enabled").is_empty());
        assert!(string_array(
            Some(&json!({ "skills": { "enabled": "tdd" } })),
            "skills",
            "enabled"
        )
        .is_empty());
        assert!(string_array(Some(&json!({})), "skills", "enabled").is_empty());
        assert!(string_array(None, "skills", "enabled").is_empty());
    }
}
