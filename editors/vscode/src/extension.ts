import * as vscode from "vscode";
import * as cp from "child_process";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";

// Mirrors sirbone's project_slug (src/project_store.rs): every non-alphanumeric
// char of the absolute cwd becomes '-'.
function projectSlug(dir: string): string {
  return dir.replace(/[^a-zA-Z0-9]/g, "-");
}

function newSessionPath(cwd: string): string {
  const dir = path.join(os.homedir(), ".sirbone", "projects", projectSlug(cwd), "sessions");
  fs.mkdirSync(dir, { recursive: true });
  return path.join(dir, `${crypto.randomUUID()}.jsonl`);
}

export function activate(context: vscode.ExtensionContext) {
  const provider = new ChatViewProvider(context.extensionUri);
  context.subscriptions.push(
    vscode.window.registerWebviewViewProvider("sirbone.chatView", provider, {
      webviewOptions: { retainContextWhenHidden: true },
    }),
    // Reveal the sidebar view.
    vscode.commands.registerCommand("sirbone.openChat", () =>
      vscode.commands.executeCommand("sirbone.chatView.focus")
    ),
    // Header "+" button → start a fresh session.
    vscode.commands.registerCommand("sirbone.newChat", () => provider.reset()),
    // Header gear → this extension's settings.
    vscode.commands.registerCommand("sirbone.openSettings", () =>
      vscode.commands.executeCommand("workbench.action.openSettings", "@ext:sirbone.sirbone-vscode")
    ),
    // Credential onboarding.
    vscode.commands.registerCommand("sirbone.signIn", () => signIn().then(() => provider.refreshMeta())),
    vscode.commands.registerCommand("sirbone.setThinkingLevel", () => setThinkingLevel().then(() => provider.refreshMeta())),
    vscode.commands.registerCommand("sirbone.setModel", () => setModel().then(() => provider.refreshMeta())),
    vscode.commands.registerCommand("sirbone.setPermissionMode", () => setPermissionMode().then(() => provider.refreshMeta())),
    provider.jobs
  );
  provider.jobs.start();
  // Settings (model included) apply to the very next turn with no restart —
  // sessions re-read the config per spawn. This listener keeps the status bar
  // honest the moment a setting changes.
  vscode.workspace.onDidChangeConfiguration((e) => {
    if (e.affectsConfiguration("sirbone")) provider.refreshMeta();
  });
}

// The 5-hour quota window sirbone persists in ~/.sirbone/quota_window.json.
function readQuota(): { leftMs: number; pct: number } | undefined {
  try {
    const p = path.join(os.homedir(), ".sirbone", "quota_window.json");
    const w = JSON.parse(fs.readFileSync(p, "utf8"));
    const ms = (s: string) => Date.parse(String(s).replace(/(\.\d{3})\d+/, "$1"));
    const start = ms(w.start), end = ms(w.end), now = Date.now();
    if (!end || now >= end) return undefined; // no open window
    const total = end - start;
    // `used_pct` is the provider's own figure (GLM on z.ai); elsewhere fall back
    // to the share of the window elapsed.
    const elapsed = total > 0 ? Math.round((1 - (end - now) / total) * 100) : 0;
    return { leftMs: end - now, pct: typeof w.used_pct === "number" ? w.used_pct : elapsed };
  } catch {
    return undefined;
  }
}

const nonce = () =>
  Array.from({ length: 24 }, () => "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"[Math.floor(Math.random() * 62)]).join("");

function isExecutable(p: string): boolean {
  try {
    fs.accessSync(p, process.platform === "win32" ? fs.constants.F_OK : fs.constants.X_OK);
    return fs.statSync(p).isFile();
  } catch {
    return false;
  }
}

// VS Code launched from the desktop often inherits a smaller PATH than an
// interactive shell. Resolve the configured command without invoking a shell,
// expand `~`, then try Cargo's standard user-level install location when the
// default command is used.
function resolveBinary(cwd: string): string {
  const configured = vscode.workspace.getConfiguration("sirbone").get<string>("binaryPath", "sirbone").trim() || "sirbone";
  const expanded = configured === "~"
    ? os.homedir()
    : configured.startsWith(`~${path.sep}`)
      ? path.join(os.homedir(), configured.slice(2))
      : configured;

  if (path.isAbsolute(expanded) || expanded.includes(path.sep)) return expanded;

  const executable = process.platform === "win32" && !expanded.endsWith(".exe") ? `${expanded}.exe` : expanded;
  for (const dir of (process.env.PATH ?? "").split(path.delimiter).filter(Boolean)) {
    const candidate = path.join(dir, executable);
    if (isExecutable(candidate)) return candidate;
  }

  if (configured === "sirbone") {
    const localName = process.platform === "win32" ? "sirbone.exe" : "sirbone";
    const cargoInstall = path.join(os.homedir(), ".cargo", "bin", localName);
    if (isExecutable(cargoInstall)) return cargoInstall;
  }

  return expanded;
}

// Onboarding wizard: token first (masked), then provider from a curated list,
// then the base URL (prefilled with the provider's endpoint), then the model —
// NOT a free-text input but a dropdown built from a live `sirbone login
// --login-list-models` call (token via stdin, nothing written yet). The final
// `sirbone login` hand-off keeps the core owning the secure 0600 write of
// ~/.sirbone/.env (one code path).
const PROVIDER_PRESETS: {
  label: string;
  description: string;
  value: "anthropic" | "openai";
  base: string;
}[] = [
  { label: "Anthropic (Claude)", description: "caching + extended thinking", value: "anthropic", base: "" },
  { label: "z.ai / GLM", description: "Anthropic-compatible — caching + thinking", value: "anthropic", base: "https://api.z.ai/api/anthropic" },
  { label: "OpenAI", description: "GPT models", value: "openai", base: "" },
  { label: "OpenRouter", description: "one key, most models", value: "openai", base: "https://openrouter.ai/api/v1" },
  { label: "Groq", description: "fast, free tier", value: "openai", base: "https://api.groq.com/openai/v1" },
  { label: "Google AI Studio (Gemini)", description: "free tier, no card", value: "openai", base: "https://generativelanguage.googleapis.com/v1beta/openai/" },
  { label: "Ollama (local)", description: "locally hosted models", value: "openai", base: "http://localhost:11434/v1" },
];

// Run the sirbone binary with the token piped via stdin (never argv). Resolves
// with exit code and combined output; rejects on spawn error.
function runSirboneWithToken(
  bin: string,
  cwd: string,
  args: string[],
  token: string
): Promise<{ code: number | null; out: string }> {
  return new Promise((resolve, reject) => {
    const child = cp.spawn(bin, args, { cwd, env: process.env });
    let out = "";
    child.stdout.on("data", (d) => (out += d.toString()));
    child.stderr.on("data", (d) => (out += d.toString()));
    child.on("error", (e) => reject(new Error(e.message)));
    child.on("close", (code) => resolve({ code, out }));
    child.stdin.write(token);
    child.stdin.end();
  });
}

async function signIn() {
  const cwd = vscode.workspace.workspaceFolders?.[0].uri.fsPath ?? process.cwd();
  const bin = resolveBinary(cwd);

  // 1. Token — paste once, masked; reused for the model listing and the write.
  const key = await vscode.window.showInputBox({
    prompt: "API key / token (stored in ~/.sirbone/.env, chmod 600)",
    password: true,
    ignoreFocusOut: true,
  });
  if (!key) return;

  // 2. Provider — curated list of the popular inference providers.
  const provider = await vscode.window.showQuickPick(
    PROVIDER_PRESETS.map((p) => ({ label: p.label, description: p.description, value: p })),
    { placeHolder: "Select your provider", ignoreFocusOut: true }
  );
  if (!provider) return;
  const { value: providerValue, base: presetBase } = provider.value;

  // 3. Base URL — prefilled with the preset endpoint; blank = official default.
  const baseUrl = await vscode.window.showInputBox({
    prompt: "Base URL (blank = provider's official endpoint)",
    value: presetBase,
    ignoreFocusOut: true,
  });
  if (baseUrl === undefined) return;

  // 4. Model — dropdown from the live model list (token on stdin, no write).
  let model: string | undefined;
  try {
    const listArgs = ["login", "--login-provider", providerValue, "--login-list-models"];
    if (baseUrl.trim()) listArgs.push("--login-base-url", baseUrl.trim());
    const { code, out } = await runSirboneWithToken(bin, cwd, listArgs, key);
    const models = code === 0
      ? out.split("\n").map((l) => l.trim()).filter(Boolean)
      : [];
    if (models.length > 0) {
      const picked = await vscode.window.showQuickPick(
        models.map((m) => ({ label: m })),
        { placeHolder: `Select a model (${models.length} available)`, ignoreFocusOut: true }
      );
      model = picked?.label;
    } else if (code !== 0) {
      // Endpoint unreachable or no /models — fall back to free text, but say why.
      const retry = await vscode.window.showWarningMessage(
        `Sir Bone: could not list models (${out.trim().split("\n").pop() || "no output"}).`,
        "Enter model manually"
      );
      if (retry !== "Enter model manually") return;
    }
  } catch (e) {
    vscode.window.showErrorMessage(`Sir Bone: model listing failed: ${(e as Error).message}`);
    return;
  }
  if (!model) {
    model = await vscode.window.showInputBox({
      prompt: "Model id",
      value: providerValue === "anthropic" ? "claude-opus-4-7" : "gpt-4o-mini",
      ignoreFocusOut: true,
    });
    if (model === undefined) return;
  }

  const args = ["login", "--login-provider", providerValue];
  if (baseUrl.trim()) args.push("--login-base-url", baseUrl.trim());
  if (model.trim()) args.push("--login-model", model.trim());
  try {
    const { code, out } = await runSirboneWithToken(bin, cwd, args, key);
    if (code === 0) vscode.window.showInformationMessage("Sir Bone: credentials saved to ~/.sirbone/.env — you can chat now.");
    else vscode.window.showErrorMessage(`Sir Bone sign-in failed: ${out.trim() || "exit " + code}`);
  } catch (e) {
    vscode.window.showErrorMessage(`Sir Bone sign-in failed: ${(e as Error).message}`);
  }
}

// Thinking-level quick switch: one QuickPick, maps the user-facing level to the
// budget the clients already understand (GLM → effort label, Claude → tokens).
// Applies to the very next turn (buildEnv re-reads the setting per spawn).
const THINKING_LEVELS: { label: string; description: string; budget: number }[] = [
  { label: "Off", description: "no extended thinking (GLM sends minimal)", budget: 0 },
  { label: "Low", description: "light reasoning (8000 tokens)", budget: 8000 },
  { label: "Medium", description: "balanced reasoning (16000 tokens)", budget: 16000 },
  { label: "Max", description: "deepest reasoning (32000 tokens)", budget: 32000 },
];

async function setThinkingLevel() {
  const cfg = vscode.workspace.getConfiguration("sirbone");
  const current = cfg.get<number>("thinkingBudget", 0);
  const active = THINKING_LEVELS.find((l) => l.budget === current)?.label ?? `current: ${current}`;
  const picked = await vscode.window.showQuickPick(
    THINKING_LEVELS.map((l) => ({ label: l.label, description: l.description, value: l })),
    { placeHolder: `Thinking level (current: ${active})`, ignoreFocusOut: true }
  );
  if (!picked) return;
  const target = vscode.workspace.workspaceFolders
    ? vscode.ConfigurationTarget.Workspace
    : vscode.ConfigurationTarget.Global;
  await cfg.update("thinkingBudget", picked.value.budget, target);
  vscode.window.showInformationMessage(`Sir Bone: thinking set to ${picked.label} (next turn).`);
}

// Same axis as `--permission-mode`: what the agent may do without asking.
const PERMISSION_MODES: { label: string; description: string }[] = [
  { label: "workspace", description: "edits in the workspace run; outside writes and deletes ask" },
  { label: "full-access", description: "no questions for what the snapshot can undo; push / ignored-file deletes still ask" },
  { label: "read-only", description: "inspect and report only, no writes" },
];

async function setPermissionMode() {
  const cfg = vscode.workspace.getConfiguration("sirbone");
  const current = cfg.get<string>("permissionMode", "workspace");
  const picked = await vscode.window.showQuickPick(
    PERMISSION_MODES.map((m) => ({ ...m, picked: m.label === current })),
    { placeHolder: `Permission mode (current: ${current})`, ignoreFocusOut: true }
  );
  if (!picked) return;
  const target = vscode.workspace.workspaceFolders
    ? vscode.ConfigurationTarget.Workspace
    : vscode.ConfigurationTarget.Global;
  await cfg.update("permissionMode", picked.label, target);
  vscode.window.showInformationMessage(`Sir Bone: permission mode ${picked.label} (next turn).`);
}

async function setModel() {
  const cwd = vscode.workspace.workspaceFolders?.[0].uri.fsPath ?? process.cwd();
  const cfg = vscode.workspace.getConfiguration("sirbone");
  const env = buildEnv(cfg, cfg.get<number>("contextWindow", 200000));
  const extra = cfg.get<string[]>("extraArgs", []);
  try {
    let models = await vscode.window.withProgress({ location: vscode.ProgressLocation.Notification, title: "Sir Bone: loading models" }, () =>
      new Promise<string[]>((resolve, reject) => {
        const child = cp.spawn(resolveBinary(cwd), ["--list-models", ...extra], { cwd, env, stdio: ["ignore", "pipe", "pipe"] });
        let out = "", err = "";
        child.stdout.on("data", (d) => { out += d.toString(); });
        child.stderr.on("data", (d) => { err += d.toString(); });
        child.on("error", reject);
        child.on("close", (code) => code === 0 ? resolve(out.split(/\r?\n/).map((s) => s.trim()).filter(Boolean)) : reject(new Error(err.trim() || `exit ${code}`)));
      }));
    // Client-side layer on top of sirbone's own filtering (plan allowlists +
    // config models.allow/drop): `sirbone.models.allow` / `sirbone.models.drop`,
    // substring match, case-insensitive; `allow` empty = keep everything.
    const allow = cfg.get<string[]>("models.allow", []).map((s) => s.toLowerCase());
    const drop = cfg.get<string[]>("models.drop", []).map((s) => s.toLowerCase());
    models = models.filter((m) => {
      const id = m.toLowerCase();
      return (!allow.length || allow.some((a) => id.includes(a))) && !drop.some((d) => id.includes(d));
    });
    if (!models.length) throw new Error("The provider returned no models (or every model was filtered out — check sirbone.models.allow/drop).");
    const picked = await vscode.window.showQuickPick(models, { placeHolder: "Select a model for the active provider", ignoreFocusOut: true });
    if (!picked) return;
    await cfg.update("model", picked, vscode.workspace.workspaceFolders ? vscode.ConfigurationTarget.Workspace : vscode.ConfigurationTarget.Global);
  } catch (e) {
    vscode.window.showErrorMessage(`Sir Bone: could not list models: ${(e as Error).message}`);
  }
}

// Provider + model from `sirbone doctor` (no API call, ~1s). `env` must be the
// same effective environment the chat sessions get (buildEnv): the VS Code
// process itself may carry a stale exported SIRBONE_MODEL that dotenvy would
// never override, which made the status bar lie after a settings change.
function readDoctor(bin: string, cwd: string, env: NodeJS.ProcessEnv, cb: (m: { provider?: string; model?: string; thinking?: string }) => void) {
  let out = "";
  const child = cp.spawn(bin, ["doctor"], { cwd, env });
  child.stdout.on("data", (d) => (out += d.toString()));
  child.on("error", () => cb({}));
  child.on("close", () => {
    const provider = out.match(/provider:\s*(\S+)/)?.[1];
    const model = out.match(/\bmodel:\s*(\S+)/)?.[1];
    const thinking = out.match(/thinking:\s*(.+)/)?.[1]?.trim();
    cb({ provider, model, thinking });
  });
}

// ── Session history (per project) ──────────────────────────────────────────
function sessionsDir(cwd: string): string {
  return path.join(os.homedir(), ".sirbone", "projects", projectSlug(cwd), "sessions");
}

interface SessionInfo {
  title: string; ts: number; hasMessageTime: boolean; turns: number;
  durationMs: number | null; inputTokens: number | null; outputTokens: number | null;
}

function sessionInfo(p: string, fallbackTs: number): SessionInfo {
  let title = "Untitled", ts = fallbackTs, hasMessageTime = false;
  let hasTitle = false;
  let turns = 0, firstTs: number | null = null, lastTs: number | null = null;
  let inputTokens = 0, outputTokens = 0, usageRecords = 0, completeOutput = true;
  try {
    for (const l of fs.readFileSync(p, "utf8").split("\n")) {
      if (!l) continue;
      let r: any;
      try { r = JSON.parse(l); } catch { continue; }
      if (r.type === "run_usage" && typeof r.input_tokens === "number") {
        usageRecords++; inputTokens += r.input_tokens;
        if (typeof r.output_tokens === "number") outputTokens += r.output_tokens;
        else completeOutput = false;
      }
      if (r.type === "message" && (r.role === "user" || r.role === "assistant") && typeof r.ts === "string") {
        const messageTs = Date.parse(r.ts);
        if (Number.isFinite(messageTs)) {
          ts = messageTs; hasMessageTime = true;
          if (firstTs === null) firstTs = messageTs;
          lastTs = messageTs;
        }
      }
      if (r.type === "message" && r.role === "user" && Array.isArray(r.content)) {
        let humanText = "";
        for (const b of r.content) {
          if (b.type !== "text") continue;
          const event = userTextEvents(String(b.text ?? "")).find((e) => e.type === "user" && e.text.trim());
          if (event?.type === "user") { humanText = event.text; break; }
        }
        if (!r.injected && (humanText || r.content.some((b: any) => b.type === "image"))) turns++;
        if (!hasTitle && humanText) {
          title = humanText.replace(/\s+/g, " ").trim().slice(0, 60);
          hasTitle = true;
        }
      }
    }
  } catch { /* ignore */ }
  return { title, ts, hasMessageTime, turns,
    durationMs: firstTs !== null && lastTs !== null && lastTs >= firstTs ? lastTs - firstTs : null,
    inputTokens: usageRecords ? inputTokens : null, outputTokens: usageRecords && completeOutput ? outputTokens : null };
}

function listSessions(cwd: string): (SessionInfo & { id: string })[] {
  let files: string[] = [];
  try { files = fs.readdirSync(sessionsDir(cwd)).filter((f) => f.endsWith(".jsonl")); } catch { return []; }
  const out: (SessionInfo & { id: string })[] = [];
  for (const f of files) {
    const p = path.join(sessionsDir(cwd), f);
    try {
      const st = fs.statSync(p);
      if (st.size === 0) continue;
      out.push({ id: f, ...sessionInfo(p, st.mtimeMs) });
    } catch { /* skip */ }
  }
  return out.sort((a, b) => b.ts - a.ts);
}

// Installed skills (global + project), mirroring sirbone's scan (src/skills.rs) for the / menu.
// YAML block scalar body after `description: >-` / `|`: folded joins lines with spaces
// (blank line → \n), literal keeps \n; ends at the first less-indented line.
function blockScalar(lines: string[], folded: boolean): [string, number] {
  let bi = -1, n = 0;
  const body: string[] = [];
  for (const l of lines) {
    if (!l.trim()) { n++; body.push(""); continue; }
    const ind = l.length - l.trimStart().length;
    if (bi < 0) bi = ind; else if (ind < bi) break;
    body.push(l.slice(bi)); n++;
  }
  while (body.length && !body[body.length - 1]) body.pop();
  if (!folded) return [body.join("\n"), n];
  return [body.map((l, i) => (l ? (i && body[i - 1] ? " " : "") + l : "\n")).join(""), n];
}

function parseSkillMeta(mdPath: string): { name: string; desc: string } | null {
  try {
    const text = fs.readFileSync(mdPath, "utf8");
    if (!text.startsWith("---")) return null;
    const rest = text.slice(3), end = rest.indexOf("---");
    if (end < 0) return null;
    const lines = rest.slice(0, end).split(/\r?\n/);
    const unq = (v: string) => v.replace(/^["']+|["']+$/g, "");
    let name: string | undefined, desc = "";
    for (let i = 0; i < lines.length; i++) {
      const t = lines[i].trim();
      if (t.startsWith("name:")) name = unq(t.slice(5).trim());
      else if (t.startsWith("description:")) {
        const v = t.slice(12).trim();
        if (v[0] === ">" || v[0] === "|") { const [b, n] = blockScalar(lines.slice(i + 1), v[0] === ">"); desc = b; i += n; }
        else desc = unq(v);
      }
    }
    return { name: name ?? path.basename(path.dirname(mdPath)), desc };
  } catch { return null; }
}

// Skill roots in backend precedence order (later wins name collisions): compat before
// native, project after global. `root` names the winning root for the Settings sections.
type SkillRoot = "global" | "global-compat" | "project" | "project-compat";
type Skill = { name: string; desc: string; root: SkillRoot; mtimeDays?: number };

function scanSkillDir(dir: string, root: SkillRoot, out: Map<string, Skill>) {
  let entries: fs.Dirent[] = [];
  try { entries = fs.readdirSync(dir, { withFileTypes: true }); } catch { return; }
  for (const e of entries) {
    if (!e.isDirectory()) continue;
    for (const f of ["SKILL.md", "skill.md"]) {
      const p = path.join(dir, e.name, f);
      if (fs.existsSync(p)) {
        const m = parseSkillMeta(p);
        if (m) {
          const mtimeDays = Math.max(0, Math.floor((Date.now() - fs.statSync(p).mtimeMs) / 864e5));
          out.set(m.name, { ...m, root, mtimeDays });
        }
        break;
      }
    }
  }
}

function enabledSkills(cwd: string): Set<string> {
  try {
    const cfg = JSON.parse(fs.readFileSync(path.join(os.homedir(), ".sirbone", "projects", projectSlug(cwd), "config.json"), "utf8"));
    return new Set<string>(cfg?.skills?.enabled ?? []);
  } catch { return new Set(); }
}

function listSkills(cwd: string): (Skill & { enabled: boolean })[] {
  const out = new Map<string, Skill>();
  scanSkillDir(path.join(os.homedir(), ".agents", "skills"), "global-compat", out);
  scanSkillDir(path.join(os.homedir(), ".sirbone", "skills"), "global", out);
  scanSkillDir(path.join(cwd, ".agents", "skills"), "project-compat", out);
  scanSkillDir(path.join(cwd, ".sirbone", "skills"), "project", out);
  const en = enabledSkills(cwd);
  return [...out.values()].map((s) => ({ ...s, enabled: en.has(s.name) })).sort((a, b) => a.name.localeCompare(b.name));
}

// ── Project config: enable/disable skills & MCP servers (settings panel) ─────
function projectConfigPath(cwd: string): string {
  return path.join(os.homedir(), ".sirbone", "projects", projectSlug(cwd), "config.json");
}
function readProjectConfig(cwd: string): any {
  try { return JSON.parse(fs.readFileSync(projectConfigPath(cwd), "utf8")); } catch { return {}; }
}
function writeProjectArray(cwd: string, section: string, names: string[]) {
  const cfg = readProjectConfig(cwd);
  cfg[section] = { ...(cfg[section] || {}), enabled: names };
  fs.mkdirSync(path.dirname(projectConfigPath(cwd)), { recursive: true });
  fs.writeFileSync(projectConfigPath(cwd), JSON.stringify(cfg, null, 2));
}
function toggleEnabled(cwd: string, section: "skills" | "mcp", name: string, on: boolean) {
  const cur = new Set<string>(readProjectConfig(cwd)?.[section]?.enabled ?? []);
  if (on) cur.add(name); else cur.delete(name);
  writeProjectArray(cwd, section, [...cur]);
}
function listMcp(cwd: string): { name: string; cmd: string; enabled: boolean }[] {
  const defs = new Map<string, { command: string; args: string[] }>();
  const read = (f: string) => {
    try {
      const j = JSON.parse(fs.readFileSync(f, "utf8"));
      for (const [k, v] of Object.entries<any>(j?.mcpServers ?? {})) defs.set(k, { command: v.command ?? "", args: v.args ?? [] });
    } catch { /* ignore */ }
  };
  read(path.join(os.homedir(), ".sirbone", "mcp.json"));
  read(path.join(cwd, ".mcp.json"));
  const en = new Set<string>(readProjectConfig(cwd)?.mcp?.enabled ?? []);
  return [...defs.entries()]
    .map(([name, v]) => ({ name, cmd: [v.command, ...v.args].filter(Boolean).join(" "), enabled: en.has(name) }))
    .sort((a, b) => a.name.localeCompare(b.name));
}

// Project files tracked by git (naturally respects .gitignore) for @-mentions.
function listFiles(cwd: string): string[] {
  try {
    return cp
      .execFileSync("git", ["ls-files"], { cwd, maxBuffer: 16 * 1024 * 1024 })
      .toString()
      .split("\n")
      .filter(Boolean)
      .slice(0, 8000);
  } catch {
    return [];
  }
}

// A persisted subagent step (session `subagent_steps` entry) as the live
// `subagent` stream events it stood for.
function stepEvents(parent: string, st: any): any[] {
  if (!st.id && (st.name === "error" || st.name === "notice"))
    return [{ type: "substep", parent, ev: { type: st.name, text: st.result ?? "" } }];
  const out: any[] = [{ type: "substep", parent, ev: { type: "tool_start", id: st.id, name: st.name, input: st.input } }];
  if (st.is_error != null)
    out.push({ type: "substep", parent, ev: { type: "tool_end", id: st.id, is_error: !!st.is_error, content: st.result ?? "" } });
  return out;
}

// Auto-wake text is stored in the session's prompt, possibly after queued user text.
const jobNoticeHeader = /^\[background job #(\d+) finished · exit (-?\d+|\?) · ([^\]\n]+)\] ([\s\S]*?)\nLog: ([^\n]+)\nLast lines:(?:\n|$)/;
// command/origin: shown as the notice title; origin = the launching subagent's description (live only).
type JobNotice = { type: "job"; id: string; exit: string; duration: string; log: string; detail: string; command?: string; origin?: string };
const backgroundJobLog = (output: string) => /^started background job #\d+ \(log: ([^\n]+?)\)\./.exec(output)?.[1];
type UserTextEvent = { type: "user"; text: string } | JobNotice;
function userTextEvents(text: string): UserTextEvent[] {
  const events: UserTextEvent[] = [];
  for (const part of text.split(/\n\n(?=\[background job #\d+ finished · exit )/)) {
    const m = jobNoticeHeader.exec(part);
    if (m) {
      events.push({ type: "job", id: m[1], exit: m[2], duration: m[3], log: m[5], command: m[4], detail: m[4] + "\nLog: " + m[5] + "\n\n" + part.slice(m[0].length) });
    } else {
      const previous = events.at(-1);
      if (previous?.type === "user") previous.text += "\n\n" + part;
      else if (previous?.type === "job") previous.detail += "\n\n" + part;
      else events.push({ type: "user", text: part });
    }
  }
  return events;
}

// Ordered render events for replaying a saved session (includes user messages).
function sessionEvents(p: string): any[] {
  const evts: any[] = [];
  let lines: string[] = [];
  try { lines = fs.readFileSync(p, "utf8").split("\n"); } catch { return evts; }
  const records: any[] = [];
  for (const l of lines) {
    if (!l) continue;
    try { records.push(JSON.parse(l)); } catch { continue; }
  }
  // Child steps are written when their `agent` call ends, before the call's own
  // message: index them first, then replay each under its agent.
  const steps = new Map<string, any[]>();
  for (const r of records)
    if (r.type === "subagent_steps" && Array.isArray(r.steps)) steps.set(r.parent, r.steps);
  for (const r of records) {
    if (r.type !== "message" || !Array.isArray(r.content)) continue;
    for (const b of r.content) {
      if (b.type === "text" && r.role === "user") evts.push(...userTextEvents(String(b.text ?? "")));
      else if (b.type === "text") evts.push({ type: "assistant", text: b.text });
      else if (b.type === "thinking") evts.push({ type: "thinking", text: b.thinking ?? b.text ?? "" });
      else if (b.type === "tool_use") {
        evts.push({ type: "tool", id: b.id, name: b.name, input: b.input, ts: r.ts });
        for (const st of steps.get(b.id) ?? []) evts.push(...stepEvents(b.id, st));
      }
      else if (b.type === "tool_result") {
        const content = typeof b.content === "string" ? b.content : JSON.stringify(b.content);
        evts.push({ type: "toolresult", id: b.tool_use_id, isError: !!b.is_error, content, jobLog: backgroundJobLog(content), ts: r.ts });
      }
    }
  }
  return evts;
}

// Map the extension settings that mirror sirbone's TUI toggles onto the child env.
function buildEnv(cfg: vscode.WorkspaceConfiguration, ctxWindow: number): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = { ...process.env, SIRBONE_CONTEXT_WINDOW: String(ctxWindow) };
  const model = cfg.get<string>("model", "").trim();
  // Set → wins over everything (including a stale exported SIRBONE_MODEL in the
  // VS Code process env). Unset → strip the inherited var so sirbone falls back
  // to its .env files instead of being pinned to whatever VS Code was launched with.
  if (model) env.SIRBONE_MODEL = model;
  else delete env.SIRBONE_MODEL;
  const tb = cfg.get<number>("thinkingBudget", 0);
  if (tb > 0) env.SIRBONE_THINKING_BUDGET = String(tb);
  else delete env.SIRBONE_THINKING_BUDGET;
  const ms = cfg.get<number>("maxSteps", 0);
  if (ms > 0) env.SIRBONE_MAX_STEPS = String(ms);
  if (cfg.get<boolean>("planMode", false)) env.SIRBONE_PLAN = "1";
  const subModel = cfg.get<string>("subagentModel", "").trim();
  if (subModel) env.SIRBONE_SUBAGENT_MODEL = subModel;
  else delete env.SIRBONE_SUBAGENT_MODEL;
  const maxReq = cfg.get<number | null>("maxConcurrentRequests", null);
  if (typeof maxReq === "number" && maxReq >= 0) env.SIRBONE_MAX_CONCURRENT_REQUESTS = String(Math.floor(maxReq));
  else delete env.SIRBONE_MAX_CONCURRENT_REQUESTS;
  if (!cfg.get<boolean>("subagents", true)) env.SIRBONE_NO_SUBAGENTS = "1";
  env.SIRBONE_PERMISSION_MODE = cfg.get<string>("permissionMode", "workspace");
  if (!cfg.get<boolean>("grounding", true)) env.SIRBONE_NO_GROUNDING = "1";
  if (!cfg.get<boolean>("localize", true)) env.SIRBONE_NO_LOCALIZE = "1";
  if (!cfg.get<boolean>("groundContext", true)) env.SIRBONE_NO_GROUND_CONTEXT = "1";
  if (!cfg.get<boolean>("compaction", true)) env.SIRBONE_NO_COMPACT = "1";
  if (!cfg.get<boolean>("snapshots", true)) env.SIRBONE_NO_SNAPSHOT = "1";
  if (!cfg.get<boolean>("historia", true)) env.SIRBONE_NO_HISTORIA = "1";
  if (cfg.get<boolean>("ace", false)) env.SIRBONE_ACE = "1";
  if (cfg.get<boolean>("hygiene", false)) env.SIRBONE_HYGIENE = "1";
  if (cfg.get<boolean>("yagni", false)) env.SIRBONE_YAGNI = "1";
  return env;
}


// ── Background jobs ──
// `bash` with background:true outlives the per-turn child, so nobody would watch
// it. The monitor polls `sirbone jobs --json` (read-only scan of ~/.sirbone/jobs),
// shows running jobs in a status bar item, notifies when a job THIS extension's
// chat started finishes, and (sirbone.jobs.autoWake) feeds the result back to
// that chat as the next user turn.
interface JobInfo {
  id: number; command: string | null; log: string; state: "running" | "done";
  exit: number | null; started_unix: number | null; ended_unix: number | null; elapsed_secs: number;
}

const fmtDur = (s: number) => {
  s = Math.max(0, Math.round(s));
  return s >= 3600 ? `${Math.floor(s / 3600)}h${Math.floor((s % 3600) / 60)}m` : s >= 60 ? `${Math.floor(s / 60)}m${s % 60}s` : `${s}s`;
};
const jobElapsed = (j: JobInfo) =>
  j.state === "running" && j.started_unix ? Date.now() / 1000 - j.started_unix
    : j.started_unix && j.ended_unix ? j.ended_unix - j.started_unix : j.elapsed_secs;

function tailLines(file: string, n: number): string {
  try {
    const fd = fs.openSync(file, "r");
    try {
      const size = fs.fstatSync(fd).size, len = Math.min(size, 64 * 1024);
      const b = Buffer.alloc(len);
      fs.readSync(fd, b, 0, len, size - len);
      return b.toString("utf8").replace(/\s+$/, "").split("\n").slice(-n).join("\n");
    } finally { fs.closeSync(fd); }
  } catch { return ""; }
}

class JobMonitor implements vscode.Disposable {
  private readonly item = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 50);
  // log path → chat session that launched it (jobs from the TUI/other sessions are not tracked).
  private tracked = new Map<string, { session: string; at: number; command?: string; origin?: string }>();
  private running: JobInfo[] = [];
  private timer: NodeJS.Timeout | undefined;
  private disposed = false;
  private readonly cmd = vscode.commands.registerCommand("sirbone.jobs.show", () => this.show());

  constructor(
    private readonly wake: (session: string, event: JobNotice, text: string) => void,
    private readonly onRunning: () => void,
  ) {
    this.item.command = "sirbone.jobs.show";
  }

  start() { void this.tick(); }

  track(log: string, session: string, command?: string, origin?: string) {
    this.tracked.set(log, { session, at: Date.now(), command, origin });
    clearTimeout(this.timer);
    void this.tick();
  }

  // Running jobs launched by one chat session. The status bar item above stays
  // machine-wide (`sirbone jobs` lists every project's jobs); the chat's send
  // ring must not light up for, say, another project's long-lived server.
  runningFor(session: string | undefined): JobInfo[] {
    return session ? this.running.filter((j) => this.tracked.get(j.log)?.session === session) : [];
  }

  dispose() {
    this.disposed = true;
    clearTimeout(this.timer);
    this.item.dispose();
    this.cmd.dispose();
  }

  private list(): Promise<JobInfo[]> {
    const cwd = vscode.workspace.workspaceFolders?.[0].uri.fsPath ?? process.cwd();
    const cfg = vscode.workspace.getConfiguration("sirbone");
    const env = buildEnv(cfg, cfg.get<number>("contextWindow", 200000));
    return new Promise((resolve) => {
      // An older binary without `jobs` just fails: no jobs, no noise.
      cp.execFile(resolveBinary(cwd), ["jobs", "--json", "--since-secs", "86400"], { cwd, env, timeout: 5000, maxBuffer: 4 << 20 }, (err, out) => {
        if (err) return resolve([]);
        try { const a = JSON.parse(out); resolve(Array.isArray(a) ? a : []); } catch { resolve([]); }
      });
    });
  }

  // One poll at a time: the next is armed only after this one finishes.
  private async tick() {
    if (this.disposed) return;
    const jobs = await this.list();
    if (this.disposed) return;
    this.running = jobs.filter((j) => j.state === "running");
    this.render();
    for (const j of jobs) {
      const t = this.tracked.get(j.log);
      if (j.state !== "done" || !t) continue;
      this.tracked.delete(j.log); // exactly once
      this.finished({ ...j, command: j.command ?? t.command ?? null }, t.session, t.origin);
    }
    for (const [log, t] of this.tracked) if (Date.now() - t.at > 86400_000) this.tracked.delete(log);
    clearTimeout(this.timer);
    this.timer = setTimeout(() => void this.tick(), this.tracked.size > 0 || this.running.length > 0 ? 2000 : 30000);
  }

  private finished(j: JobInfo, session: string, origin?: string) {
    const ok = j.exit === 0;
    // Title = the command (what the job was), then which agent started it.
    const cmd = (j.command ?? "?").split("\n")[0].trim();
    const title = cmd.length > 60 ? cmd.slice(0, 59) + "…" : cmd;
    const where = `job #${j.id}${origin ? ` · subagent «${origin}»` : ""} · ${fmtDur(jobElapsed(j))}`;
    const msg = ok ? `✓ ${title} — ${where}` : `✗ ${title} — exit ${j.exit ?? "?"} · ${where}`;
    void (ok ? vscode.window.showInformationMessage(msg, "Open log") : vscode.window.showWarningMessage(msg, "Open log"))
      .then((c) => { if (c === "Open log") this.open(j.log); });
    const duration = fmtDur(jobElapsed(j));
    const exit = String(j.exit ?? "?");
    const tail = tailLines(j.log, 20);
    const commandAndLog = `${j.command ?? "?"}\nLog: ${j.log}`;
    const text = `[background job #${j.id} finished · exit ${exit} · ${duration}] ${commandAndLog}\nLast lines:\n${tail}`;
    this.wake(session, { type: "job", id: String(j.id), exit, duration, log: j.log, command: j.command ?? undefined, origin, detail: commandAndLog + "\n\n" + tail }, text);
  }

  private render() {
    const r = this.running;
    this.onRunning();
    if (!r.length) return this.item.hide();
    if (r.length === 1) {
      const c = (r[0].command ?? "?").replace(/\s+/g, " ");
      this.item.text = `$(sync~spin) #${r[0].id} ${c.length > 24 ? c.slice(0, 23) + "…" : c} ${fmtDur(jobElapsed(r[0]))}`;
    } else {
      this.item.text = `$(sync~spin) ${r.length} jobs ${fmtDur(Math.max(...r.map(jobElapsed)))}`;
    }
    this.item.tooltip = r.map((j) => `#${j.id} ${j.command ?? "?"}`).join("\n");
    this.item.show();
  }

  private open(log: string) {
    void vscode.workspace.openTextDocument(vscode.Uri.file(log)).then((d) => vscode.window.showTextDocument(d, { preview: true }), () => {});
  }

  private async show() {
    if (this.running.length === 1) return this.open(this.running[0].log);
    const pick = await vscode.window.showQuickPick(
      this.running.map((j) => ({ label: `#${j.id} ${j.command ?? "?"}`, description: fmtDur(jobElapsed(j)), log: j.log })),
      { placeHolder: "Open job log" }
    );
    if (pick) this.open(pick.log);
  }
}
// Chat lives as a webview view in the Sir Bone container.
class ChatViewProvider implements vscode.WebviewViewProvider {
  private view?: vscode.WebviewView;
  private sessionPath: string | undefined;
  private busy = false;
  private activeChild: cp.ChildProcess | null = null;
  // A child past its `result`, still computing the next-prompt suggestion.
  // Killed as soon as the user moves on, so it never competes with a new run.
  private lingering: cp.ChildProcess | null = null;
  // Temp files for images pasted into the composer, flushed into the next turn.
  private pendingImages: string[] = [];
  // Label counter for those images; restarts once a turn takes them.
  private imageSeq = 0;
  readonly jobs = new JobMonitor(
    (session, event, text) => this.wake(session, event, text),
    () => this.postJobs(),
  );

  // Drives the jobs ring on the send button: only this chat's jobs.
  private postJobs() {
    const running = this.jobs.runningFor(this.sessionPath);
    this.view?.webview.postMessage({ type: "jobs", running: running.length, tip: running.map((j) => `#${j.id} ${j.command ?? "?"}`).join("\n") });
  }

  constructor(private readonly extensionUri: vscode.Uri) {}

  reset() {
    if (this.busy) { void vscode.window.showInformationMessage("Wait for the current response before starting a new chat."); return; }
    this.sessionPath = undefined;
    this.view?.webview.postMessage({ type: "cleared" });
    this.postJobs();
  }

  // Report completion immediately. The model receives job output with the next
  // turn when auto-wake is enabled.
  private wakes: string[] = [];
  private wake(session: string, event: JobNotice, text: string) {
    if (session !== this.sessionPath) return;
    this.view?.webview.postMessage(event);
    if (!vscode.workspace.getConfiguration("sirbone").get<boolean>("jobs.autoWake", true)) return;
    this.wakes.push(text);
    if (!this.busy) this.flushWakes();
  }
  private flushWakes() {
    this.view?.webview.postMessage({ type: "idle", wakes: this.wakes.splice(0) });
  }

  // Push live provider/model (from `sirbone doctor`) + quota to the status bar.
  refreshMeta() {
    const v = this.view;
    if (!v) return;
    const cwd = vscode.workspace.workspaceFolders?.[0].uri.fsPath ?? process.cwd();
    const bin = resolveBinary(cwd);
    v.webview.postMessage({ type: "status", quota: readQuota() });
    v.webview.postMessage({ type: "permMode", mode: vscode.workspace.getConfiguration("sirbone").get<string>("permissionMode", "workspace") });
    readDoctor(bin, cwd, buildEnv(vscode.workspace.getConfiguration("sirbone"), vscode.workspace.getConfiguration("sirbone").get<number>("contextWindow", 200000)), (m) => v.webview.postMessage({ type: "meta", ...m }));
  }

  private uri(view: vscode.WebviewView, ...p: string[]) {
    return view.webview.asWebviewUri(vscode.Uri.joinPath(this.extensionUri, ...p)).toString();
  }

  resolveWebviewView(view: vscode.WebviewView) {
    this.view = view;
    view.webview.options = {
      enableScripts: true,
      localResourceRoots: [this.extensionUri],
    };
    const assets = {
      icon: this.uri(view, "images", "icon.svg"),
      marked: this.uri(view, "media", "vendor", "marked.umd.js"),
      purify: this.uri(view, "media", "vendor", "purify.min.js"),
      hljs: this.uri(view, "media", "vendor", "highlight.min.js"),
      mermaid: this.uri(view, "media", "vendor", "mermaid.min.js"),
      hljsDark: this.uri(view, "media", "vendor", "hljs-dark.css"),
      hljsLight: this.uri(view, "media", "vendor", "hljs-light.css"),
    };
    view.webview.html = getHtml(view.webview, assets, nonce());
    const cwd = vscode.workspace.workspaceFolders?.[0].uri.fsPath ?? process.cwd();
    const refreshMeta = () => this.refreshMeta();

    view.webview.onDidReceiveMessage((msg) => {
      if (msg?.type === "ask" || msg?.type === "open" || msg?.type === "reset") {
        try { this.lingering?.kill(); } catch { /* already gone */ }
        this.lingering = null;
      }
      if (msg?.type === "ready") { refreshMeta(); return; }
      if (msg?.type === "settings")
        return void vscode.commands.executeCommand("workbench.action.openSettings", "@ext:sirbone.sirbone-vscode");
      if (msg?.type === "signIn") { signIn().then(refreshMeta); return; }
      if (msg?.type === "setModel") { vscode.commands.executeCommand("sirbone.setModel"); return; }
      if (msg?.type === "setPermMode") { vscode.commands.executeCommand("sirbone.setPermissionMode"); return; }
      if (msg?.type === "setThinking") {
        vscode.commands.executeCommand("sirbone.setThinkingLevel").then(refreshMeta);
        return;
      }
      if (msg?.type === "history")
        return void view.webview.postMessage({ type: "sessions", list: listSessions(cwd) });
      if (msg?.type === "deleteSession") {
        const id = String(msg.id ?? "");
        if (id !== path.basename(id) || !id.endsWith(".jsonl")) return;
        const p = path.join(sessionsDir(cwd), id);
        if (this.busy) { void vscode.window.showInformationMessage("Wait for the current response before deleting a chat."); return; }
        void (async () => {
          const choice = await vscode.window.showWarningMessage("Delete this chat?", { modal: true, detail: sessionInfo(p, 0).title }, "Delete");
          if (choice !== "Delete") return;
          if (this.busy) { void vscode.window.showInformationMessage("Wait for the current response before deleting a chat."); return; }
          try {
            await vscode.workspace.fs.delete(vscode.Uri.file(p), { useTrash: true });
            if (this.sessionPath === p) this.reset();
            void view.webview.postMessage({ type: "sessions", list: listSessions(cwd) });
          } catch (e) {
            void vscode.window.showErrorMessage(`Could not delete chat: ${e instanceof Error ? e.message : String(e)}`);
          }
        })();
        return;
      }
      if (msg?.type === "files")
        return void view.webview.postMessage({ type: "files", list: listFiles(cwd) });
      if (msg?.type === "skills")
        return void view.webview.postMessage({ type: "skills", list: listSkills(cwd) });
      if (msg?.type === "config") {
        refreshMeta();
        return void view.webview.postMessage({ type: "config", skills: listSkills(cwd), mcp: listMcp(cwd) });
      }
      if (msg?.type === "toggleSkill" || msg?.type === "toggleMcp") {
        toggleEnabled(cwd, msg.type === "toggleSkill" ? "skills" : "mcp", String(msg.name), !!msg.on);
        return void view.webview.postMessage({ type: "config", skills: listSkills(cwd), mcp: listMcp(cwd) });
      }
      if (msg?.type === "open") {
        if (this.busy) { void vscode.window.showInformationMessage("Wait for the current response before switching chats."); return; }
        const p = path.join(sessionsDir(cwd), path.basename(String(msg.id)));
        this.sessionPath = p;
        view.webview.postMessage({ type: "load", title: sessionInfo(p, 0).title, events: sessionEvents(p) });
        return void this.postJobs();
      }
      if (msg?.type === "reset") return this.reset();
      // Route a prompt answer back to the running child's stdin control channel.
      if (msg?.type === "promptReply") {
        const line = JSON.stringify({ type: "reply", id: msg.id, index: msg.index, text: msg.text, answers: msg.answers }) + "\n";
        try { this.activeChild?.stdin?.write(line); } catch { /* child gone */ }
        return;
      }
      // Pasted image: spill it to a temp file and hand sirbone the path. `--image`
      // re-homes it into the session's attachment store, so the extension does
      // not duplicate that bookkeeping.
      if (msg?.type === "attach") {
        try {
          const dir = fs.mkdtempSync(path.join(os.tmpdir(), "sirbone-paste-"));
          const file = path.join(dir, String(msg.name ?? "image.png"));
          fs.writeFileSync(file, Buffer.from(String(msg.data ?? ""), "base64"));
          this.pendingImages.push(file);
          view.webview.postMessage({ type: "attached", label: `image_${++this.imageSeq}`, id: file });
        } catch (e: any) {
          view.webview.postMessage({ type: "attachError", text: `attach failed: ${e.message}` });
        }
        return;
      }
      // Pill × in the composer: the user changed their mind about a pasted image.
      if (msg?.type === "detach") {
        const i = this.pendingImages.indexOf(String(msg.id));
        if (i >= 0) fs.rm(path.dirname(this.pendingImages.splice(i, 1)[0]), { recursive: true, force: true }, () => {});
        return;
      }
      // Mid-run input: a steer rides the child's stdin control channel; stop is
      // SIGINT, which sirbone's ctrl_c handler turns into a clean cancel.
      if (msg?.type === "steer") {
        const line = JSON.stringify({ type: "steer", text: String(msg.text ?? ""), interrupt: !!msg.interrupt }) + "\n";
        try { this.activeChild?.stdin?.write(line); } catch { /* child gone */ }
        return;
      }
      if (msg?.type === "stop") {
        try { this.activeChild?.kill("SIGINT"); } catch { /* child gone */ }
        return;
      }
      if (msg?.type !== "ask" || this.busy) return;
      const text = String(msg.text ?? "").trim();
      if (!text) return;
      this.busy = true;
      if (!this.sessionPath) this.sessionPath = newSessionPath(cwd);
      const images = msg.automatic ? [] : this.pendingImages.splice(0);
      if (!this.pendingImages.length) this.imageSeq = 0;
      const sessionPath = this.sessionPath;
      this.activeChild = runTurn(view.webview, cwd, this.sessionPath, text, images, (log, command, origin) => this.jobs.track(log, sessionPath, command, origin), () => {
        this.busy = false;
        // Released at `result`: the child may still be suggesting the next prompt.
        if (this.activeChild && this.activeChild.exitCode === null && this.activeChild.signalCode === null) this.lingering = this.activeChild;
        this.activeChild = null;
        this.flushWakes();
      });
    });
  }
}

interface Assets {
  icon: string; marked: string; purify: string; hljs: string;
  mermaid: string; hljsDark: string; hljsLight: string;
}

// Drive one turn via `--output-format stream-json`: sirbone emits one NDJSON event
// per line on stdout as it happens, so the webview renders live (typewriter text,
// tools as they start/finish). sirbone still writes the session file for history.
function runTurn(
  webview: vscode.Webview,
  cwd: string,
  sessionPath: string,
  prompt: string,
  images: string[],
  onJob: (log: string, command?: string, origin?: string) => void,
  done: () => void
) {
  const cfg = vscode.workspace.getConfiguration("sirbone");
  const bin = resolveBinary(cwd);
  const extra = cfg.get<string[]>("extraArgs", []);
  const ctxWindow = cfg.get<number>("contextWindow", 200000);
  const env = buildEnv(cfg, ctxWindow);
  const pct = (used: number) => (ctxWindow > 0 && used ? Math.min(100, Math.round((used / ctxWindow) * 100)) : null);

  // `--input-format stream-json` opens the control channel: sirbone emits
  // {type:"ask",id,prompt} when it needs a decision and reads our
  // {type:"reply",id,index?,text?} from stdin. Lets the user answer permission
  // gates and `ask_user` questions from the webview instead of auto-denying.
  const imageArgs = images.flatMap((p) => ["--image", p]);
  const child = cp.spawn(bin, ["-p", "--output-format", "stream-json", "--input-format", "stream-json", "--session", sessionPath, ...imageArgs, ...extra, prompt], { cwd, env });

  let sawResult = false;
  let cancelled = false;
  // `done` fires once: at `result` (the turn is over; the child may linger to
  // suggest a next prompt) or at exit, whichever comes first.
  let finished = false;
  const finish = () => { if (!finished) { finished = true; done(); } };
  // bash call id (a child's keyed "parent/id") → command; agent call id → description.
  const bashCmds = new Map<string, string | undefined>();
  const agentLabels = new Map<string, string>();
  let buf = "";
  let err = "";
  const handle = (line: string) => {
    const t = line.trim();
    if (!t) return;
    let e: any;
    try { e = JSON.parse(t); } catch { return; }
    switch (e.type) {
      case "text": webview.postMessage({ type: "stream_text", text: e.text }); break;
      case "thinking": webview.postMessage({ type: "stream_thinking", text: e.text }); break;
      case "tool_start": if (e.name === "agent") agentLabels.set(e.id, String(e.input?.description || "subagent"));
        if (e.name === "bash") bashCmds.set(e.id, typeof e.input?.command === "string" ? e.input.command : undefined); webview.postMessage({ type: "tool", id: e.id, name: e.name, input: e.input, ts: new Date().toISOString() }); break;
      case "tool_end": {
        const jobLog = bashCmds.has(e.id) ? backgroundJobLog(String(e.content ?? "")) : undefined;
        webview.postMessage({ type: "toolresult", id: e.id, isError: !!e.is_error, content: e.content, jobLog, ts: new Date().toISOString() });
        if (jobLog) onJob(jobLog, bashCmds.get(e.id));
        bashCmds.delete(e.id);
        break;
      }
      // A child step of an `agent` call, shown in the agent map.
      case "subagent": {
        // A subagent's background job is tracked like the main agent's, with
        // the subagent as its origin.
        const ev = e.event ?? {}, key = `${e.parent}/${ev.id}`;
        if (ev.type === "tool_start" && ev.name === "bash") bashCmds.set(key, typeof ev.input?.command === "string" ? ev.input.command : undefined);
        if (ev.type === "tool_end" && bashCmds.has(key)) {
          const jobLog = backgroundJobLog(String(ev.content ?? ""));
          if (jobLog) onJob(jobLog, bashCmds.get(key), agentLabels.get(e.parent));
          bashCmds.delete(key);
        }
        webview.postMessage({ type: "substep", parent: e.parent, ev });
        break;
      }
      // An LLM request held back: queued behind the concurrency cap or backing off after a 429.
      case "throttle": webview.postMessage({ type: "throttle", kind: e.kind, limit: e.limit, attempt: e.attempt, max: e.max, secs: e.secs, reason: e.reason, text: e.text }); break;
      case "ctx": { const p = pct(Number(e.used)); if (p != null) webview.postMessage({ type: "stream_ctx", ctxPct: p }); break; }
      case "ask": webview.postMessage({ type: "prompt", id: e.id, prompt: e.prompt }); break;
      case "error": webview.postMessage({ type: "error", text: e.text }); break;
      case "steered": webview.postMessage({ type: "steered", text: e.text, interrupted: !!e.interrupted }); break;
      case "cancelled": cancelled = true; webview.postMessage({ type: "cancelled" }); break;
      case "result": {
        sawResult = true;
        webview.postMessage({ type: "done", usage: e.usage, ctxPct: pct(Number(e.usage?.peak_context ?? 0)), quota: readQuota() });
        finish();
        break;
      }
      // Opt-in (`suggestions.enabled`): the user's likely next prompt, as ghost text.
      case "prompt_suggestion": if (!cancelled && e.suggestion) webview.postMessage({ type: "suggestion", text: String(e.suggestion) }); break;
    }
  };

  child.stdout.on("data", (d) => {
    buf += d.toString();
    let nl: number;
    while ((nl = buf.indexOf("\n")) >= 0) {
      handle(buf.slice(0, nl));
      buf = buf.slice(nl + 1);
    }
  });
  // stderr is kept for the exit diagnosis, but `warning:` lines are surfaced as
  // they arrive — otherwise a run that succeeds (e.g. an image sent to a model
  // not known to read images) would swallow the only signal the user had.
  let errLine = "";
  child.stderr.on("data", (d) => {
    const chunk = d.toString();
    err += chunk;
    errLine += chunk;
    let nl: number;
    while ((nl = errLine.indexOf("\n")) >= 0) {
      const line = errLine.slice(0, nl).trim();
      errLine = errLine.slice(nl + 1);
      const w = /^warning:\s*(.*)$/i.exec(line);
      if (w) webview.postMessage({ type: "notice", text: w[1] });
    }
  });

  let spawnFailed = false;
  child.on("error", (e: NodeJS.ErrnoException) => {
    spawnFailed = true;
    const text = e.code === "ENOENT"
      ? `Sir Bone executable not found: ${bin}. Set sirbone.binaryPath to the installed binary.`
      : `Unable to start Sir Bone (${bin}): ${e.message}`;
    webview.postMessage({ type: "error", text });
    finish();
  });
  child.on("close", (code) => {
    // The pasted images were copied into the session store by `--image`; the
    // temp spill directories are ours to remove.
    for (const p of images) {
      if (path.basename(path.dirname(p)).startsWith("sirbone-paste-")) {
        fs.rm(path.dirname(p), { recursive: true, force: true }, () => {});
      }
    }
    if (spawnFailed) return;
    if (buf.trim()) handle(buf);
    if (!sawResult) {
      const text = err.trim() || `sirbone exited with code ${code}`;
      webview.postMessage({ type: "error", text });
      if (/no API key/i.test(text)) {
        vscode.window.showErrorMessage("Sir Bone: no API key configured.", "Sign in").then((s) => { if (s === "Sign in") signIn(); });
      }
    }
    finish();
  });
  return child;
}

function getHtml(webview: vscode.Webview, a: Assets, cspNonce: string): string {
  // Claude Code / Codex-style chat: markdown (marked) + mermaid + highlight.js
  // rendered from local bundles under a nonce CSP; Lucide icons in the status bar;
  // TUI-like collapsible tool boxes. JS is scoped to the postMessage bridge and the
  // render helpers; layout/animation/state stays in CSS (@keyframes, :has()).
  return /* html */ `<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8" />
<meta http-equiv="Content-Security-Policy"
  content="default-src 'none'; img-src ${webview.cspSource} data:; font-src ${webview.cspSource}; style-src ${webview.cspSource} 'unsafe-inline'; script-src 'nonce-${cspNonce}' 'unsafe-eval';" />
<link id="hljs-dark" rel="stylesheet" href="${a.hljsDark}" />
<link id="hljs-light" rel="stylesheet" href="${a.hljsLight}" disabled />
<style>
  :root {
    --fg: var(--vscode-foreground);
    --muted: var(--vscode-descriptionForeground);
    --border: var(--vscode-widget-border, var(--vscode-panel-border));
    --accent: var(--vscode-textLink-foreground);
    --field: var(--vscode-input-background);
    --code-bg: var(--vscode-textCodeBlock-background, rgba(127,127,127,.09));
    --ok: var(--vscode-charts-green, #3fb950);
    --warn: var(--vscode-charts-yellow, #d29922);
    --wait: var(--vscode-charts-orange, #d18616);
    --danger: var(--vscode-errorForeground);
    --radius: 14px;
  }
  * { box-sizing: border-box; }
  body { font-family: var(--vscode-font-family); font-size: 13px; color: var(--fg);
         margin: 0; height: 100vh; display: flex; flex-direction: column; position: relative; }
  #log { flex: 1; min-height: 0; overflow-y: auto; padding: 16px 14px;
         display: flex; flex-direction: column; gap: 12px; overscroll-behavior: contain; }
  #end { overflow-anchor: auto; height: 1px; }

  /* Top bar (title + history/settings/new), like Codex/Claude Code */
  #topbar { display: flex; align-items: center; gap: 8px; padding: 8px 10px;
            border-bottom: 1px solid var(--border); }
  #title { font-weight: 600; font-size: 13px; white-space: nowrap; overflow: hidden;
           text-overflow: ellipsis; flex: 1; }
  .tb-actions { display: flex; gap: 2px; flex: none; }
  .tb-btn { background: none; border: none; color: var(--muted); cursor: pointer;
            padding: 4px; border-radius: 5px; display: grid; place-items: center; }
  .tb-btn:hover { background: var(--code-bg); color: var(--fg); }
  .tb-btn .ic { width: 15px; height: 15px; }

  /* History overlay */
  #history { position: absolute; inset: 0; background: var(--vscode-editor-background, var(--field));
             display: flex; flex-direction: column; z-index: 5; }
  #history[hidden] { display: none; }
  .hist-head { display: flex; align-items: center; justify-content: space-between;
               padding: 10px 12px; border-bottom: 1px solid var(--border); font-weight: 600; font-size: 12px; color: var(--muted); }
  #hist-list { flex: 1; overflow-y: auto; padding: 6px; }
  .hist-item { display: flex; align-items: center; gap: 8px; padding: 9px 10px; border-radius: 8px; cursor: pointer; }
  .hist-item:hover { background: var(--code-bg); }
  .hist-content { flex: 1; min-width: 0; }
  .hist-title { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .hist-time { flex: none; color: var(--muted); font-size: 11px; }
  .hist-metrics { color: var(--muted); font-size: 11px; margin-top: 3px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .hist-delete { flex: none; padding: 3px; color: var(--muted); background: none; border: 0; cursor: pointer; border-radius: 4px; }
  .hist-delete:hover, .hist-delete:focus-visible { color: var(--fg); background: var(--field); }
  .hist-delete svg { display: block; width: 15px; height: 15px; }
  .hist-empty { color: var(--muted); text-align: center; padding: 24px; font-size: 12px; }

  /* Settings panel */
  #settings-panel { position: absolute; inset: 0; background: var(--vscode-editor-background, var(--field));
                    display: flex; flex-direction: column; z-index: 5; }
  #settings-panel[hidden] { display: none; }
  #set-body { flex: 1; overflow-y: auto; padding: 6px 12px 16px; }
  .set-sec { padding: 12px 0; border-bottom: 1px solid var(--border); }
  .set-sec:last-child { border-bottom: none; }
  .set-sec-h { font-weight: 600; font-size: 12px; margin-bottom: 4px; }
  .set-hint { font-weight: 400; font-size: 10px; color: var(--muted); margin-left: 6px; }
  .set-note { font-size: 11px; color: var(--muted); margin-bottom: 8px; line-height: 1.4; }
  .set-link { background: none; border: 1px solid var(--border); border-radius: 6px; color: var(--accent);
              cursor: pointer; font: inherit; font-size: 12px; padding: 5px 10px; }
  .set-link:hover { background: var(--code-bg); }
  .set-list { display: flex; flex-direction: column; gap: 2px; }
  .set-row { display: flex; align-items: flex-start; gap: 10px; padding: 8px; border-radius: 8px; cursor: pointer; }
  .set-row:hover { background: var(--code-bg); }
  .set-box { flex: none; width: 16px; height: 16px; margin-top: 1px; border-radius: 4px;
             border: 1.5px solid color-mix(in srgb, var(--fg) 45%, transparent);
             background: var(--vscode-checkbox-background, var(--field));
             display: grid; place-items: center; font-size: 12px; line-height: 1; }
  .set-row:hover .set-box { border-color: var(--fg); }
  .set-row.on .set-box { background: var(--accent); border-color: var(--accent); color: var(--vscode-button-foreground, #fff); }
  .set-main { display: flex; flex-direction: column; gap: 3px; min-width: 0; }
  .set-name { font-weight: 600; font-family: var(--vscode-editor-font-family); font-size: 12px; }
  .set-desc { color: var(--muted); font-size: 11px; line-height: 1.45; white-space: normal; word-break: break-word; }
  .set-empty { color: var(--muted); font-size: 11px; padding: 6px 8px; }
  .set-group { color: var(--muted); font-size: 10px; font-weight: 600; padding: 10px 8px 2px; }
  .set-group:first-child { padding-top: 2px; }
  /* ── Skill palette (proposta B: trigger + command palette) ── */
  #skill-palette-host { font-size: 12px; }
  .sp-trigger { display: flex; align-items: center; gap: 8px; width: 100%; min-height: 30px;
                background: var(--field); border: 1px solid var(--border); border-radius: 4px;
                padding: 6px 9px; text-align: left; cursor: pointer; }
  .sp-trigger:hover { border-color: var(--muted); }
  .sp-trigger svg { width: 13px; height: 13px; flex: none; stroke: var(--muted); }
  .sp-trigger .sp-t { flex: 1; color: var(--muted); font-size: 12px; text-align: left; }
  .sp-trigger .sp-c { color: var(--muted); font-size: 10px; }
  .sp-palette { background: var(--code-bg); border: 1px solid var(--border); border-radius: 6px; margin-top: 6px; }
  .sp-palette[hidden] { display: none; }
  .sp-head { padding: 8px 10px 6px; border-bottom: 1px solid var(--border); }
  .sp-searchrow { display: flex; align-items: center; gap: 6px; background: var(--field);
                  border: 1px solid var(--border); border-radius: 4px; padding: 4px 8px; }
  .sp-searchrow:focus-within { border-color: var(--accent); }
  .sp-searchrow input { flex: 1; border: 0; outline: none; background: transparent; color: var(--fg);
                        font: inherit; font-size: 12px; padding: 2px 0; }
  .sp-clear { flex: none; border: 0; background: transparent; color: var(--muted); cursor: pointer; padding: 0 2px; font: inherit; }
  .sp-clear:hover { color: var(--fg); }
  .sp-clear[disabled] { opacity: .4; cursor: default; }
  .sp-caption { display: flex; align-items: center; justify-content: space-between; color: var(--muted);
                font-size: 10px; margin-top: 6px; }
  .sp-close { border: 0; background: transparent; color: var(--accent); cursor: pointer; font: inherit; font-size: 10px; padding: 0; }
  .sp-results { max-height: 300px; overflow-y: auto; scrollbar-width: thin; scrollbar-color: var(--border) transparent; }
  .sp-skill { display: flex; align-items: center; gap: 8px; width: 100%; padding: 8px 10px; background: transparent;
              border: 0; border-top: 1px solid color-mix(in srgb, var(--border) 45%, transparent);
              text-align: left; cursor: pointer; color: var(--fg); font: inherit; }
  .sp-skill:hover, .sp-skill.sel { background: var(--field); }
  .sp-skill.sel { box-shadow: inset 2px 0 var(--accent); }
  .sp-main { flex: 1; min-width: 0; }
  .sp-namerow { display: flex; align-items: baseline; justify-content: space-between; gap: 8px; }
  .sp-name { font-weight: 600; font-family: var(--vscode-editor-font-family); font-size: 12px; }
  .sp-name mark, .sp-desc mark { background: color-mix(in srgb, var(--accent) 30%, transparent); color: inherit; padding: 0 1px; border-radius: 2px; }
  .sp-age { flex: none; font-size: 10px; color: var(--muted); font-family: monospace; margin-left: 7px; }
  .sp-age.fresh { color: var(--accent); }
  .sp-path { flex: none; font-size: 10px; color: var(--muted); font-family: monospace;
             white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 45%; }
  .sp-desc { color: var(--muted); font-size: 11px; line-height: 1.4; margin-top: 2px;
             display: -webkit-box; -webkit-line-clamp: 1; -webkit-box-orient: vertical; overflow: hidden; }
  .sp-skill:hover .sp-desc { -webkit-line-clamp: unset; }
  .sp-switch { flex: none; position: relative; width: 24px; height: 13px; border: 1px solid var(--muted);
               border-radius: 10px; background: var(--field); }
  .sp-switch::after { content: ''; position: absolute; top: 2px; left: 2px; width: 7px; height: 7px;
                      border-radius: 50%; background: var(--muted); transition: transform 120ms ease; }
  .sp-skill[aria-checked="true"] .sp-switch { border-color: var(--accent); background: var(--accent); }
  .sp-skill[aria-checked="true"] .sp-switch::after { transform: translateX(11px); background: var(--code-bg); }
  .sp-empty { color: var(--muted); font-size: 11px; padding: 10px; }

  #empty { margin: auto; text-align: center; max-width: 320px; overflow-anchor: none;
           display: flex; flex-direction: column; align-items: center; gap: 14px; color: var(--muted); }
  #log:has(.row) #empty { display: none; }
  #empty img { width: 60px; height: 60px; opacity: .9; animation: float 4s ease-in-out infinite; }
  #empty h1 { margin: 0; font-size: 15px; font-weight: 600; color: var(--fg); }
  #empty p { margin: 0; line-height: 1.5; }
  @keyframes float { 0%,100% { transform: translateY(0); } 50% { transform: translateY(-5px); } }
  .chips { display: flex; flex-wrap: wrap; gap: 8px; justify-content: center; margin-top: 2px; }
  .chip { border: 1px solid var(--border); border-radius: 999px; padding: 5px 12px; cursor: pointer;
          color: var(--fg); background: transparent; font: inherit; font-size: 12px;
          transition: background .15s, border-color .15s; }
  .chip:hover { background: var(--code-bg); border-color: var(--accent); }

  .row { overflow-anchor: none; animation: pop .18s ease-out; }
  @keyframes pop { from { opacity: 0; transform: translateY(6px); } to { opacity: 1; transform: none; } }
  @media (prefers-reduced-motion: reduce) { .row, #empty img { animation: none; } }
  .user { align-self: flex-end; max-width: 88%; background: var(--field); border: 1px solid var(--border);
          border-radius: var(--radius) var(--radius) 4px var(--radius); padding: 9px 12px;
          white-space: pre-wrap; word-break: break-word; }
  .thinking { align-self: stretch; color: var(--muted); font-style: italic; font-size: 12px;
              border-left: 2px solid var(--border); padding: 1px 0 1px 10px; white-space: pre-wrap; word-break: break-word; }
  /* Streaming (typewriter): raw text with a blinking caret until the block finalizes. */
  .row.streaming { white-space: pre-wrap; word-break: break-word; }
  .row.streaming::after { content: '▋'; margin-left: 1px; color: var(--muted); animation: blink 1s steps(2, start) infinite; }
  @keyframes blink { 50% { opacity: 0; } }
  @media (prefers-reduced-motion: reduce) { .row.streaming::after { animation: none; } }
  .err { align-self: stretch; color: var(--danger); font-size: 12px; }
  .err::before { content: '⚠ '; }
  .notice { align-self: stretch; color: var(--warn); font-size: 12px; }
  .notice::before { content: '⚠ '; }
  .notice.steer { color: var(--muted); }
  /* A steer typed mid-run, not yet delivered to the agent. */
  .user.pending { opacity: .55; border-style: dashed; }
  .notice.steer::before { content: ''; }

  /* Markdown (assistant) */
  .assistant { align-self: stretch; line-height: 1.6; word-break: break-word; }
  /* Copy button per code block (like Claude Code / Codex panels) */
  .assistant .codeblock { position: relative; }
  .copy-code { position: absolute; top: 6px; right: 6px; background: none; border: 1px solid var(--border);
               border-radius: 5px; color: var(--muted); cursor: pointer; padding: 3px;
               display: none; place-items: center; z-index: 1; }
  .assistant .codeblock:hover .copy-code, .copy-code:focus-visible { display: grid; }
  .copy-code:hover { color: var(--fg); background: var(--code-bg); }
  .copy-code svg { width: 14px; height: 14px; display: block; }
  .copy-code.ok { color: var(--ok); border-color: var(--ok); }
  /* Per-message action bar, bottom-left (copy whole message) */
  .msg-actions { display: flex; gap: 2px; margin-top: 2px; }
  .msg-actions .copy-msg { background: none; border: none; color: var(--muted); cursor: pointer;
                           padding: 3px 5px; border-radius: 5px; display: grid; place-items: center; }
  .msg-actions .copy-msg:hover { background: var(--code-bg); color: var(--fg); }
  .msg-actions .copy-msg svg { width: 14px; height: 14px; display: block; }
  .msg-actions .copy-msg.ok { color: var(--ok); }
  .assistant > :first-child { margin-top: 0; }
  .assistant > :last-child { margin-bottom: 0; }
  .assistant p { margin: 6px 0; }
  .assistant h1,.assistant h2,.assistant h3,.assistant h4 { margin: 12px 0 6px; line-height: 1.3; }
  .assistant h1 { font-size: 1.3em; } .assistant h2 { font-size: 1.15em; } .assistant h3 { font-size: 1.05em; }
  .assistant ul,.assistant ol { margin: 6px 0; padding-left: 20px; }
  .assistant li { margin: 2px 0; }
  .assistant code { font-family: var(--vscode-editor-font-family); font-size: .92em; background: var(--code-bg); padding: 1px 5px; border-radius: 4px; }
  .assistant pre { background: var(--code-bg); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; overflow-x: auto; margin: 8px 0; }
  .assistant pre code { background: none; padding: 0; font-size: .9em; }
  .assistant table { border-collapse: collapse; margin: 8px 0; display: block; overflow-x: auto; }
  .assistant th,.assistant td { border: 1px solid var(--border); padding: 4px 8px; text-align: left; }
  .assistant th { background: var(--code-bg); }
  .assistant a { color: var(--accent); }
  .assistant blockquote { border-left: 3px solid var(--border); margin: 6px 0; padding: 2px 10px; color: var(--muted); }
  .mermaid { margin: 8px 0; text-align: center; }
  .mmfail { border: 1px solid var(--warn); border-radius: 8px; padding: 8px 10px; background: var(--code-bg); overflow-x: auto; margin: 8px 0; }
  .mmfail::before { content: '⚠ diagram error — source below'; display: block; color: var(--warn); font-size: 11px; margin-bottom: 6px; }
  .mmfail code { font-family: var(--vscode-editor-font-family); font-size: .9em; white-space: pre; }

  /* Tool box (TUI / Claude Code style): bold larger name + labeled IN/OUT rows */
  .tool { align-self: stretch; margin: 2px 0; cursor: pointer; }
  .t-head { display: flex; align-items: center; gap: 8px; margin-bottom: 6px; }
  .t-head .ic { color: var(--accent); width: 15px; height: 15px; }
  .t-name { font-weight: 700; font-size: 13.5px; color: var(--fg); font-family: var(--vscode-editor-font-family); }
  .t-meta { color: var(--muted); font-size: 11px; }
  .t-io { border: 1px solid var(--border); border-radius: 10px; overflow: hidden;
          font-family: var(--vscode-editor-font-family); font-size: 12px; background: var(--code-bg); }
  .t-line { display: flex; gap: 10px; padding: 8px 11px; align-items: baseline; }
  .tool .t-line { padding: 4px 11px; }
  .t-inline { background: color-mix(in srgb, var(--fg) 4%, transparent); }
  .t-outline { border-top: 1px solid var(--border); }
  .t-io:has(.t-out:empty) .t-outline { display: none; }
  .t-lbl { flex: none; width: 30px; text-align: center; color: var(--muted); font-size: 9px; font-weight: 700;
           letter-spacing: .5px; border: 1px solid var(--border); border-radius: 5px; padding: 1px 0; background: var(--field); }
  .t-in { color: var(--fg); white-space: pre-wrap; word-break: break-all; flex: 1; min-width: 0; }
  .t-out { color: var(--muted); flex: 1; min-width: 0; }
  /* Clipped (default): IN and OUT are one line each with ellipsis on the right;
     the full text stays in the title tooltip and behind a click. */
  .tool:not(.expanded) .t-in,
  .tool:not(.expanded) .t-out { display: block; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .tool.expanded .t-line:not(.job-summary) { flex-direction: column; align-items: stretch; }
  .tool.expanded .t-in { white-space: pre-wrap; word-break: break-all; }
  .tool.expanded { cursor: default; }
  /* Chevron in the head marks the clipped/expanded state. */
  .t-chev { flex: none; color: var(--muted); font-size: 10px; }
  .tool:not(.expanded) .t-chev::after { content: '▸'; }
  .tool.expanded .t-chev::after { content: '▾'; }
  .tool.err .t-io { border-color: var(--danger); }
  .tool.err .t-outline .t-lbl { color: var(--danger); border-color: var(--danger); }
  .tool.err .t-out { color: var(--danger); }
  /* Steps inside each expandable agent branch. */
  .t-step { color: var(--muted); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .t-step .smark { display: inline-block; width: 14px; }
  .t-step.ok .smark { color: var(--accent, var(--fg)); }
  .t-step.err, .t-step.err .smark { color: var(--danger); }
  .t-outbody { white-space: pre-wrap; word-break: break-word; max-height: 240px; overflow: auto; }

  .activity-panel { max-height: min(36vh, 360px); overflow: auto; padding: 8px 10px;
                    margin-bottom: 8px; border: 1px solid var(--border); border-radius: 8px;
                    background: var(--vscode-editorWidget-background, var(--code-bg)); }
  .activity-panel h2 { margin: 0 0 6px; font-size: 12px; font-weight: 600; }
  .activity-toggle { min-height: 24px; padding: 0 5px; border-radius: 4px; }
  .activity-toggle[hidden] { display: none; }
  .activity-toggle[aria-expanded="true"] { background: var(--code-bg); color: var(--fg); }
  .activity-toggle:focus-visible, .activity-panel summary:focus-visible {
    outline: 1px solid var(--vscode-focusBorder, var(--accent)); outline-offset: 2px;
  }
  .activity-status { font-size: 11px; color: var(--muted); }
  .plan-list, .agent-branches { list-style: none; padding: 0; margin: 0; }
  .plan-item { display: flex; gap: 6px; padding: 3px 0; overflow-wrap: anywhere; }
  .plan-item .tmark { flex: none; width: 1em; }
  .plan-item.completed { color: var(--muted); }
  .plan-item.completed .tmark { color: var(--ok); }
  .plan-item.in_progress .tmark, .agent-state.running { color: var(--accent); }
  /* Live plan: pinned above the input while the run works through it. The head
     (progress + current step) always shows; the chevron folds the step list. */
  .plan-dock { margin-bottom: 8px; border: 1px solid var(--border); border-radius: 8px;
               background: var(--vscode-editorWidget-background, var(--code-bg)); }
  .plan-dock[hidden] { display: none; }
  #plan-head { display: flex; align-items: center; gap: 8px; width: 100%; padding: 6px 10px; border: 0;
               background: none; color: var(--fg); font: inherit; font-size: 12px; text-align: left; cursor: pointer; }
  #plan-head:focus-visible { outline: 1px solid var(--vscode-focusBorder, var(--accent)); outline-offset: -2px; }
  #plan-head .ic { flex: none; color: var(--accent); }
  .pl-title { flex: none; font-weight: 600; }
  .pl-count { flex: none; color: var(--muted); font-variant-numeric: tabular-nums; }
  .pl-bar { flex: none; width: 64px; height: 4px; border-radius: 2px; overflow: hidden;
            background: color-mix(in srgb, var(--fg) 15%, transparent); }
  .pl-fill { display: block; height: 100%; width: 0; background: var(--accent); transition: width .3s; }
  .plan-card .pl-fill { background: var(--ok); }
  .pl-cur { flex: 1; min-width: 0; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; color: var(--muted); }
  .pl-chev { flex: none; color: var(--muted); font-size: 10px; }
  .plan-dock .plan-list { max-height: min(30vh, 280px); overflow: auto; padding: 0 10px 8px; }
  .plan-dock.collapsed .plan-list { display: none; }
  /* Finished plan: a tool-style card in the chat, steps behind the chevron. */
  .plan-card .t-inline { display: flex; align-items: center; gap: 8px; }
  .plan-card:not(.expanded) .t-outline { display: none; }
  .plan-card .t-out { white-space: normal; }
  @media (prefers-reduced-motion: reduce) { .pl-fill { transition: none; } }
  .agent-state.completed { color: var(--ok); }
  /* A background job started by a subagent, listed under its branch. */
  .agent-jobs .t-step { white-space: normal; overflow-wrap: anywhere; }
  .job-step .smark { color: var(--muted); }
  .job-step.running .smark { color: var(--wait); animation: ringpulse 1.2s ease-in-out infinite; }
  .job-step.ok .smark { color: var(--ok); }
  .job-step.err, .job-step.err .smark { color: var(--danger); }
  @media (prefers-reduced-motion: reduce) { .job-step.running .smark { animation: none; } }
  .agent-state.failed, .job-output.failed summary { color: var(--danger); }
  .agent-root { font-size: 12px; font-weight: 600; }
  .agent-branches { border-left: 1px solid var(--border); margin: 4px 0 2px 6px; }
  .agent-branches li { position: relative; padding: 3px 0 3px 14px; min-width: 0; }
  .agent-branches li::before { content: ""; position: absolute; left: 0; top: 12px; width: 10px; border-top: 1px solid var(--border); }
  .activity-panel summary { cursor: pointer; overflow-wrap: anywhere; }
  .agent-state { margin-left: 6px; }
  .agent-detail { margin: 5px 0; color: var(--muted); overflow-wrap: anywhere; }
  .agent-detail .t-step { white-space: normal; }
  .agent-detail pre, .job-output pre { white-space: pre-wrap; overflow-wrap: anywhere; max-height: 160px;
                                     overflow: auto; margin: 6px 0 0; font-size: 11px; }
  .job-output { color: var(--muted); }
  .job-output > summary { cursor: pointer; overflow-wrap: anywhere; padding: 4px 11px; }
  .job-output > summary::after { content: '▸'; flex: none; }
  .job-output[open] > summary::after { content: '▾'; }
  .job-output > summary:focus-visible { outline: 1px solid var(--vscode-focusBorder, var(--accent)); outline-offset: -2px; }
  .job-output > pre { padding: 0 11px 8px; }

  /* Composer */
  #busy { display: none; }
  #bar { padding: 10px 12px 12px; border-top: 1px solid var(--border); }
  #composer-wrap { position: relative; }
  #suggest { position: absolute; bottom: 100%; left: 0; right: 0; margin-bottom: 6px;
             background: var(--vscode-editor-background, var(--field)); border: 1px solid var(--border);
             border-radius: 10px; max-height: 240px; overflow-y: auto; box-shadow: 0 6px 20px rgba(0,0,0,.35); z-index: 6; }
  #suggest[hidden] { display: none; }
  .sg-item { padding: 7px 12px; cursor: pointer; display: flex; gap: 8px; align-items: baseline; }
  .sg-item.sel { background: var(--code-bg); }
  .sg-cmd { font-weight: 600; color: var(--fg); flex: none; }
  .sg-tag { flex: none; font-size: 9px; font-weight: 700; letter-spacing: .3px; color: var(--accent);
            border: 1px solid var(--accent); border-radius: 5px; padding: 0 4px; opacity: .9; }
  .sg-tag.off { color: var(--muted); border-color: var(--border); }
  .sg-desc { color: var(--muted); font-size: 11px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .sg-path { font-family: var(--vscode-editor-font-family); font-size: 12px; color: var(--fg);
             overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  #composer { display: flex; align-items: flex-end; gap: 8px; background: var(--field);
              border: 1px solid var(--border); border-radius: var(--radius); padding: 8px 8px 8px 12px;
              transition: border-color .15s; }
  #composer:focus-within { border-color: var(--accent); }
  #pills { display: flex; flex-wrap: wrap; gap: 6px; margin-bottom: 6px; }
  .pill { font-size: 11px; padding: 2px 8px; border-radius: 10px;
          background: var(--field); border: 1px solid var(--border); color: var(--muted);
          display: inline-flex; align-items: center; gap: 4px; }
  .pill-x { border: none; background: transparent; color: inherit; cursor: pointer;
            padding: 0 2px; font-size: 13px; line-height: 1; }
  .pill-x:hover { color: var(--vscode-errorForeground); }
  #inp { flex: 1; resize: none; background: transparent; color: var(--vscode-input-foreground);
         border: none; outline: none; font: inherit; font-size: 13px; line-height: 1.5;
         max-height: 140px; padding: 4px 0; }
  #inp::placeholder { color: var(--muted); }
  #send { position: relative; flex: none; width: 30px; height: 30px; border-radius: 50%; border: none; cursor: pointer;
          background: var(--vscode-button-background); color: var(--vscode-button-foreground);
          display: grid; place-items: center; transition: opacity .15s; }
  #send:hover { opacity: .88; }
  #send svg { width: 16px; height: 16px; }
  #send .stop { display: none; }
  /* Mid-run the button is a stop (an X). */
  body:has(#busy:checked) #send .arrow { display: none; }
  body:has(#busy:checked) #send .stop { display: block; }
  /* State ring around the button, one state at a time (syncRing picks it):
     wait (queue/429: orange, pulses) > plan (one segment per step, done ones
     filled, the current one pulses) > work (accent arc spinning) > fail (last
     run stopped or errored: red, steady until the next message) > jobs (this
     chat's background jobs: soft white, steady) > none. */
  #send::after, #send::before { content: ''; position: absolute; inset: -5px; border-radius: 50%;
                                pointer-events: none; }
  #send::after { border: 3px solid transparent; }
  body[data-ring="wait"] #send::after { border-color: var(--wait); animation: ringpulse 1s ease-in-out infinite; }
  body[data-ring="work"] #send::after { border-color: var(--accent); border-top-color: transparent;
                                        animation: spin .8s linear infinite; }
  body[data-ring="fail"] #send::after { border-color: var(--danger); }
  body[data-ring="jobs"] #send::after { border-color: color-mix(in srgb, var(--wait) 55%, var(--fg));
                                        animation: ringfade 1.6s cubic-bezier(0.37, 0, 0.63, 1) infinite; }
  /* jobs pulse: true sinusoid opacity 1→0→1, invisible at the trough (no gray base ring). */
  @keyframes ringfade { 0% { opacity: 1; animation-timing-function: cubic-bezier(0.37, 0, 0.63, 1); }
                        50% { opacity: 0; animation-timing-function: cubic-bezier(0.37, 0, 0.63, 1); }
                        100% { opacity: 1; } }
  body[data-ring="plan"] #send::after, body[data-ring="plan"] #send::before {
    border: none;
    -webkit-mask: radial-gradient(farthest-side, transparent calc(100% - 3px), #000 calc(100% - 3px));
    mask: radial-gradient(farthest-side, transparent calc(100% - 3px), #000 calc(100% - 3px)); }
  body[data-ring="plan"] #send::after { background: var(--ring-steps); }
  body[data-ring="plan"] #send::before { background: var(--ring-cur); animation: ringpulse 1.2s ease-in-out infinite; }
  @keyframes ringpulse { 50% { opacity: .3; } }
  @media (prefers-reduced-motion: reduce) { #send::after, #send::before { animation: none !important; } }
  /* One-line strip above the input: the message queued for after the run. */
  #queued { display: flex; align-items: center; gap: 6px; margin: 0 2px 6px; padding: 3px 8px;
            font-size: 11px; color: var(--muted); background: var(--field);
            border: 1px solid var(--border); border-radius: 6px; }
  #queued[hidden] { display: none; }
  #queued .q-label { flex: none; color: var(--accent); }
  #queued .q-text { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  #queued button { flex: none; border: 0; background: transparent; color: var(--muted); cursor: pointer; padding: 0 2px; font: inherit; }
  #queued button:hover { color: var(--vscode-foreground); }
  @keyframes spin { to { transform: rotate(360deg); } }

  /* Status bar + hint */
  .ic { width: 13px; height: 13px; flex: none; }
  #statusbar { display: flex; align-items: center; gap: 10px; flex-wrap: wrap;
               font-size: 11px; color: var(--muted); padding: 0 4px 8px; }
  .sb { display: inline-flex; align-items: center; gap: 4px; }
  .model-action { cursor: pointer; color: inherit; font: inherit; border: 0; background: transparent; padding: 0; }
  .model-action:hover { color: var(--accent); }
  #perm-mode.full-access { color: var(--danger); font-weight: 600; }
  #perm-mode.read-only { color: var(--accent); }
  .ctxbar { width: 40px; height: 4px; border-radius: 2px; background: var(--code-bg); overflow: hidden; }
  #ctxfill { display: block; height: 100%; width: 0%; background: var(--ok); transition: width .3s, background .3s; }
  #statusbar #stat { margin-left: auto; }
  /* Waiting LED: an LLM request queued or backing off after a rate limit. */
  #led { color: var(--wait); }
  #led[hidden] { display: none; }
  #hint { display: flex; gap: 12px; flex-wrap: wrap; font-size: 11px; color: var(--muted); padding: 6px 4px 0; }
  kbd { font-family: var(--vscode-editor-font-family); font-size: 10px; background: var(--code-bg);
        border: 1px solid var(--border); border-radius: 4px; padding: 0 4px; }
  .prompt-back { position: fixed; inset: 0; background: rgba(0,0,0,.5); display: flex;
        align-items: center; justify-content: center; z-index: 50; }
  .prompt-box { background: var(--vscode-editorWidget-background, var(--code-bg)); border: 1px solid var(--border);
        border-radius: 12px; padding: 16px; width: min(92%, 520px); max-height: 90vh; overflow: auto;
        display: flex; flex-direction: column; gap: 10px; box-shadow: 0 12px 40px rgba(0,0,0,.45); outline: none; }
  .prompt-box.perm { border-color: color-mix(in srgb, var(--danger) 60%, var(--border)); }
  .prompt-head { display: flex; }
  .prompt-badge { font-size: 10px; text-transform: uppercase; letter-spacing: .06em; color: var(--accent);
        border: 1px solid color-mix(in srgb, var(--accent) 45%, transparent); border-radius: 999px; padding: 1px 8px; }
  .prompt-box.perm .prompt-badge { color: var(--danger); border-color: color-mix(in srgb, var(--danger) 45%, transparent); }
  .prompt-title { font-size: 14px; font-weight: 600; line-height: 1.35; }
  .prompt-sub { font-size: 12px; opacity: .8; white-space: pre-wrap; }
  .prompt-detail { margin: 0; padding: 8px 10px; background: var(--code-bg); border-radius: 8px; font-size: 12px;
        border-left: 3px solid var(--danger); font-family: var(--vscode-editor-font-family);
        white-space: pre-wrap; word-break: break-word; max-height: 160px; overflow: auto; }
  .prompt-cards { display: flex; flex-direction: column; gap: 8px; }
  .pcard { display: flex; gap: 10px; align-items: flex-start; padding: 10px 12px; border: 1px solid var(--border);
        border-radius: 10px; cursor: pointer; background: transparent; transition: border-color .12s, background .12s; }
  .pcard:hover { border-color: color-mix(in srgb, var(--accent) 60%, var(--border)); }
  .pcard:focus, .pcard:focus-within { border-color: var(--accent); outline: none;
        background: color-mix(in srgb, var(--accent) 8%, transparent); }
  .pcard-num { flex: none; width: 18px; height: 18px; border-radius: 5px; display: grid; place-items: center;
        font-size: 10px; border: 1px solid var(--border); opacity: .75; margin-top: 1px; }
  .pcard:focus .pcard-num { border-color: var(--accent); color: var(--accent); opacity: 1; }
  .pcard-main { display: flex; flex-direction: column; gap: 3px; min-width: 0; flex: 1; }
  .pcard-label { font-size: 13px; font-weight: 600; }
  .pcard-desc { font-size: 12px; opacity: .72; line-height: 1.4; }
  .pcard-glob { margin-top: 4px; }
  .prompt-other { display: flex; gap: 8px; align-items: center; }
  .prompt-in { flex: 1; min-width: 0; padding: 7px 10px; border: 1px solid var(--border); border-radius: 8px;
        background: var(--code-bg); color: var(--fg); font-family: var(--vscode-editor-font-family); font-size: 12px; }
  .prompt-in:focus { border-color: var(--accent); outline: none; }
  .prompt-btn { padding: 7px 14px; border: 1px solid var(--border); border-radius: 8px; cursor: pointer; font-size: 12px;
        background: var(--vscode-button-secondaryBackground, transparent); color: var(--vscode-button-secondaryForeground, var(--fg)); }
  .prompt-btn:hover, .prompt-btn:focus { border-color: var(--accent); outline: none; }
  .prompt-hint { font-size: 11px; opacity: .55; }
</style>
</head>
<body>
  <svg width="0" height="0" style="position:absolute" aria-hidden="true"><defs>
    <symbol id="i-server" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="20" height="8" x="2" y="2" rx="2"/><rect width="20" height="8" x="2" y="14" rx="2"/><line x1="6" x2="6.01" y1="6" y2="6"/><line x1="6" x2="6.01" y1="18" y2="18"/></symbol>
    <symbol id="i-cpu" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="16" height="16" x="4" y="4" rx="2"/><rect width="6" height="6" x="9" y="9" rx="1"/><path d="M15 2v2"/><path d="M15 20v2"/><path d="M2 15h2"/><path d="M2 9h2"/><path d="M20 15h2"/><path d="M20 9h2"/><path d="M9 2v2"/><path d="M9 20v2"/></symbol>
    <symbol id="i-gauge" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m12 14 4-4"/><path d="M3.34 19a10 10 0 1 1 17.32 0"/></symbol>
    <symbol id="i-clock" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><polyline points="12 6 12 12 16 14"/></symbol>
    <symbol id="i-wrench" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"/></symbol>
    <symbol id="i-plus" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="M12 5v14"/></symbol>
    <symbol id="i-gear" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/></symbol>
    <symbol id="i-close" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M18 6 6 18"/><path d="m6 6 12 12"/></symbol>
    <symbol id="i-trash" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18M8 6V4h8v2m3 0-1 14H6L5 6m5 4v6m4-6v6"/></symbol>
    <symbol id="i-copy" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/></symbol>
    <symbol id="i-check" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6 9 17l-5-5"/></symbol>
    <symbol id="i-plan" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="m3 6 2 2 4-4m3 3h9M3 13l2 2 4-4m3 3h9m-9 7h9"/><circle cx="6" cy="21" r="1"/></symbol>
    <symbol id="i-agents" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="2" width="6" height="5" rx="1"/><rect x="2" y="17" width="6" height="5" rx="1"/><rect x="16" y="17" width="6" height="5" rx="1"/><path d="M12 7v5m-7 5v-5h14v5"/></symbol>
    <symbol id="i-shield" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></symbol>
  </defs></svg>

  <input type="checkbox" id="busy" />

  <div id="topbar">
    <span id="title" title="Current chat">New chat</span>
    <span class="tb-actions">
      <button id="btn-history" class="tb-btn" title="Chat history"><svg class="ic"><use href="#i-clock"/></svg></button>
      <button id="btn-settings" class="tb-btn" title="Settings"><svg class="ic"><use href="#i-gear"/></svg></button>
      <button id="btn-new" class="tb-btn" title="New chat"><svg class="ic"><use href="#i-plus"/></svg></button>
    </span>
  </div>

  <div id="history" hidden>
    <div class="hist-head"><span>Chats — this project</span><button id="hist-close" class="tb-btn" title="Close"><svg class="ic"><use href="#i-close"/></svg></button></div>
    <div id="hist-list"></div>
  </div>

  <div id="settings-panel" hidden>
    <div class="hist-head"><span>Settings — this project</span><button id="set-close" class="tb-btn" title="Close"><svg class="ic"><use href="#i-close"/></svg></button></div>
    <div id="set-body">
      <div class="set-sec">
        <div class="set-sec-h">Account</div>
        <div class="set-note">Provider, key and model are stored globally in ~/.sirbone/.env (chmod 600) and shared with the CLI and TUI — this is the quick way to switch, e.g. from GLM to Groq.</div>
        <div class="set-note" id="cur-account">Active: —</div>
        <button id="btn-signin" class="set-link">＋ Sign in / switch provider</button>
      </div>
      <div class="set-sec">
        <div class="set-sec-h">Options</div>
        <div class="set-note">Model, thinking budget, grounding and the other scalar options live in VS Code settings.</div>
        <button id="open-vs-settings" class="set-link">Open VS Code settings →</button>
      </div>
      <div class="set-sec">
        <div class="set-sec-h">Skills <span class="set-hint">applies next run</span></div>
        <div class="set-note">Toggle which installed skills the agent may load in this project.</div>
        <div id="skill-palette-host"></div>
      </div>
      <div class="set-sec">
        <div class="set-sec-h">MCP servers <span class="set-hint">applies next run</span></div>
        <div class="set-note">Toggle which MCP servers (from ~/.sirbone/mcp.json) start for this project.</div>
        <div id="set-mcp" class="set-list"></div>
      </div>
    </div>
  </div>

  <div id="log">
    <div id="empty">
      <img src="${a.icon}" alt="Sir Bone" />
      <h1>Sir Bone</h1>
      <p>Drive the sirbone agent on this workspace — ask about the code, request edits, run commands.</p>
      <div class="chips">
        <button class="chip" data-p="Explain the structure of this project">Explain project</button>
        <button class="chip" data-p="Find and fix a bug in the code">Find a bug</button>
        <button class="chip" data-p="Write tests for the main module">Write tests</button>
      </div>
    </div>
    <div id="end"></div>
  </div>

  <div id="bar">
    <section id="plan-dock" class="plan-dock" aria-label="Plan" hidden>
      <button type="button" id="plan-head" aria-controls="plan-items" aria-expanded="true">
        <svg class="ic" aria-hidden="true"><use href="#i-plan"/></svg><span class="pl-title">Plan</span>
        <span class="pl-count" id="plan-count" role="status"></span>
        <span class="pl-bar" aria-hidden="true"><span class="pl-fill" id="plan-fill"></span></span>
        <span class="pl-cur" id="plan-cur"></span><span class="pl-chev" id="plan-chev" aria-hidden="true">▾</span>
      </button>
      <ul id="plan-items" class="plan-list" role="list"></ul>
    </section>
    <section id="agents-panel" class="activity-panel" aria-labelledby="agents-title" tabindex="-1" hidden>
      <h2 id="agents-title">Agent map</h2>
      <div class="agent-root">Main agent</div>
      <ul id="agent-branches" class="agent-branches" role="list"></ul>
    </section>
    <div id="statusbar">
      <span class="sb" title="Provider"><svg class="ic"><use href="#i-server"/></svg><span id="provider">—</span></span>
      <span class="sb"><svg class="ic"><use href="#i-cpu"/></svg><button class="model-action" id="model" title="Choose model">—</button> <button class="model-action" id="thinking-level" title="Choose thinking level">(off)</button></span>
      <span class="sb" title="Context usage (peak vs window)"><svg class="ic"><use href="#i-gauge"/></svg><span class="ctxbar"><span id="ctxfill"></span></span><span id="ctxpct">—</span></span>
      <span class="sb" title="Permission mode — click to change"><svg class="ic"><use href="#i-shield"/></svg><button class="model-action" id="perm-mode">workspace</button></span>
      <span class="sb" title="5-hour quota window"><svg class="ic"><use href="#i-clock"/></svg><span id="quota">—</span></span>
      <button type="button" class="sb model-action activity-toggle" id="agents-toggle" aria-controls="agents-panel" aria-expanded="false" hidden><svg class="ic" aria-hidden="true"><use href="#i-agents"/></svg><span id="agent-count" role="status"></span></button>
      <span class="sb" id="led" role="status" hidden><span id="led-text"></span></span>
      <span id="stat"></span>
    </div>
    <div id="composer-wrap">
      <div id="suggest" hidden></div>
      <div id="pills" hidden></div>
      <div id="queued" hidden><span class="q-label">Queued</span><span class="q-text" id="q-text"></span><button id="q-drop" title="Drop queued message">✕</button></div>
      <div id="composer">
        <textarea id="inp" rows="1" placeholder="Ask sirbone…   ( / commands · @ files · paste image )"></textarea>
        <button id="send" title="Send (Enter) · while running: stop, or interrupt with the draft">
          <svg class="arrow" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 19V5"/><path d="M5 12l7-7 7 7"/></svg>
          <svg class="stop" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round"><path d="M8 8l8 8"/><path d="M16 8l-8 8"/></svg>
        </button>
      </div>
    </div>
    <div id="hint">
      <span><kbd>/</kbd> commands</span>
      <span><kbd>@</kbd> files</span>
      <span><kbd>Enter</kbd> send · steer while running</span>
      <span><kbd>Esc</kbd> stop</span>
      <span><kbd>Alt+↵</kbd> queue</span>
      <span><kbd>Shift+↵</kbd> newline</span>
    </div>
  </div>

  <template id="t-user"><div class="row user"></div></template>
  <template id="t-assistant"><div class="row assistant"></div></template>
  <template id="t-thinking"><div class="row thinking"></div></template>
  <template id="t-err"><div class="row err"></div></template>
  <template id="t-notice"><div class="row notice"></div></template>
  <template id="t-tool"><div class="row tool">
    <div class="t-head"><svg class="ic"><use href="#i-wrench"/></svg><span class="t-name"></span><span class="t-meta"></span><span class="t-chev"></span></div>
    <div class="t-io">
      <div class="t-line t-inline"><span class="t-lbl">IN</span><span class="t-in"></span></div>
      <div class="t-line t-outline"><span class="t-lbl">OUT</span><span class="t-out"></span></div>
    </div>
  </div></template>

<script nonce="${cspNonce}" src="${a.marked}"></script>
<script nonce="${cspNonce}" src="${a.purify}"></script>
<script nonce="${cspNonce}" src="${a.hljs}"></script>
<script nonce="${cspNonce}" src="${a.mermaid}"></script>
<script nonce="${cspNonce}">
  const vscode = acquireVsCodeApi();
  const $ = (id) => document.getElementById(id);
  const log = $('log'), end = $('end'), busy = $('busy'), inp = $('inp'), stat = $('stat'), send = $('send');
  // Chatbot-style auto-scroll: stay pinned to the newest text while streaming,
  // but stop following if the user scrolls up (resume when they return to bottom).
  let autoScroll = true;
  log.addEventListener('scroll', () => { autoScroll = (log.scrollHeight - log.scrollTop - log.clientHeight) < 80; });
  const stick = () => { if (autoScroll) log.scrollTop = log.scrollHeight; };
  const ctxfill = $('ctxfill'), ctxpct = $('ctxpct'), quotaEl = $('quota'), providerEl = $('provider'), modelEl = $('model');
  const clone = (kind) => $('t-' + kind).content.firstElementChild.cloneNode(true);
  const fmt = (n) => n >= 1000 ? (n / 1000).toFixed(n >= 10000 ? 0 : 1) + 'k' : String(n);
  // Local wall clock (system zone + DST): live events carry UTC ISO strings,
  // replayed ones the stored offset — slicing the text showed UTC for the former.
  const hhmm = (ts) => { const d = new Date(ts || ''); return isNaN(d.getTime()) ? '' : String(d.getHours()).padStart(2, '0') + ':' + String(d.getMinutes()).padStart(2, '0'); };

  const light = document.body.classList.contains('vscode-light');
  $('hljs-light').disabled = !light;
  $('hljs-dark').disabled = light;
  marked.setOptions({ gfm: true, breaks: false });
  try { mermaid.initialize({ startOnLoad: false, securityLevel: 'loose', theme: light ? 'default' : 'dark' }); } catch (e) {}
  // Render each diagram on its own; a malformed one (e.g. the model omitted the
  // 'flowchart'/'graph' keyword) falls back to its source instead of mermaid's bomb.
  let mmSeq = 0;
  const renderMermaid = async (nodes) => {
    for (const node of nodes) {
      const src = node.textContent;
      const id = 'mm-' + (mmSeq++);
      try {
        const { svg } = await mermaid.render(id, src);
        node.innerHTML = svg;
      } catch (e) {
        // On error mermaid leaves an orphaned element (the "bomb") attached to
        // document.body — remove it, then show the source in-place instead.
        document.getElementById(id)?.remove();
        document.getElementById('d' + id)?.remove();
        const pre = document.createElement('pre'); pre.className = 'mmfail';
        const code = document.createElement('code'); code.textContent = src;
        pre.appendChild(code); node.replaceWith(pre);
      }
    }
  };

  const setCtx = (pct) => {
    ctxpct.textContent = pct + '%';
    ctxfill.style.width = pct + '%';
    ctxfill.style.background = pct >= 88 ? 'var(--danger)' : pct >= 70 ? 'var(--warn)' : 'var(--ok)';
  };
  const human = (ms) => { const m = Math.max(0, Math.round(ms / 60000)); const h = Math.floor(m / 60); return h > 0 ? h + 'h ' + (m % 60) + 'm' : m + 'm'; };
  const setQuota = (q) => { quotaEl.textContent = q ? (human(q.leftMs) + ' left · ' + q.pct + '%') : 'idle'; };

  const add = (kind, text, extra) => { const el = clone(kind); if (extra) el.classList.add(extra); el.textContent = text; end.before(el); stick(); };

  const renderMarkdownInto = (el, text) => {
    el.dataset.raw = text || '';
    el.innerHTML = DOMPurify.sanitize(marked.parse(text || ''));
    el.querySelectorAll('code.language-mermaid').forEach((code) => {
      const pre = document.createElement('pre'); pre.className = 'mermaid'; pre.textContent = code.textContent;
      (code.closest('pre') || code).replaceWith(pre);
    });
    el.querySelectorAll('pre code').forEach((c) => { if (!c.closest('.mermaid')) { try { hljs.highlightElement(c); } catch (e) {} } });
    const nodes = el.querySelectorAll('.mermaid');
    if (nodes.length) renderMermaid(nodes);
    attachCodeCopy(el);
    attachMessageCopy(el);
  };
  const addAssistant = (text) => { const el = clone('assistant'); renderMarkdownInto(el, text); end.before(el); stick(); };

  // ── Copy affordances (Claude Code / Codex style) ──
  // Clipboard API is not available inside the webview; fall back to a
  // hidden-textarea execCommand copy, which works under the nonce CSP.
  const copyText = (text) => {
    const ta = document.createElement('textarea');
    ta.value = text; ta.style.position = 'fixed'; ta.style.opacity = '0';
    document.body.appendChild(ta); ta.select();
    let ok = false;
    try { ok = document.execCommand('copy'); } catch (e) { ok = false; }
    ta.remove();
    return ok;
  };
  const flash = (btn) => {
    btn.classList.add('ok');
    const use = btn.querySelector('use');
    if (use) { use.setAttribute('href', '#i-check'); setTimeout(() => use.setAttribute('href', '#i-copy'), 1200); }
    setTimeout(() => btn.classList.remove('ok'), 1200);
  };
  const makeCopyBtn = (cls, title, getText) => {
    const b = document.createElement('button');
    b.className = cls; b.title = title; b.type = 'button';
    b.innerHTML = '<svg aria-hidden="true"><use href="#i-copy"/></svg>';
    b.addEventListener('click', (e) => { e.preventDefault(); e.stopPropagation(); if (copyText(getText())) flash(b); });
    return b;
  };
  // Wrap every rendered code block in .codeblock and attach its copy button.
  // The stored raw text survives later re-renders (streaming finalize).
  const attachCodeCopy = (root) => {
    root.querySelectorAll('pre').forEach((pre) => {
      if (pre.closest('.codeblock') || pre.classList.contains('mermaid')) return;
      const wrap = document.createElement('div'); wrap.className = 'codeblock';
      pre.replaceWith(wrap); wrap.append(pre);
      wrap.append(makeCopyBtn('copy-code', 'Copy code', () => {
        const c = wrap.dataset.raw;
        return c != null ? c : (pre.querySelector('code')?.textContent ?? pre.textContent ?? '');
      }));
    });
  };
  const attachMessageCopy = (msgEl) => {
    if (msgEl.nextElementSibling?.classList.contains('msg-actions')) return;
    const bar = document.createElement('div'); bar.className = 'msg-actions';
    bar.append(makeCopyBtn('copy-msg', 'Copy message', () => msgEl.dataset.raw ?? msgEl.textContent ?? ''));
    msgEl.insertAdjacentElement('afterend', bar);
  };

  // Live streaming (typewriter): append raw text into the active bubble as chunks
  // arrive, then render it as markdown once the block ends (a tool/thinking/result).
  let streamEl = null, streamBuf = '', streamKind = null;
  const finalizeStream = () => {
    if (!streamEl) return;
    streamEl.classList.remove('streaming');
    if (streamKind === 'assistant') renderMarkdownInto(streamEl, streamBuf);
    streamEl = null; streamBuf = ''; streamKind = null;
    stick();
  };
  const streamAppend = (kind, text) => {
    if (streamKind && streamKind !== kind) finalizeStream();
    if (!streamEl) { streamEl = clone(kind); streamEl.classList.add('streaming'); streamBuf = ''; streamKind = kind; end.before(streamEl); }
    streamBuf += text;
    streamEl.textContent = streamBuf;
    stick();
  };

  const tools = Object.create(null);
  const jobOutputs = new Map();
  const pendingPlans = new Map(), agents = new Map();
  const agentsToggle = $('agents-toggle'), agentsPanel = $('agents-panel');
  const planDock = $('plan-dock'), planHead = $('plan-head'), planItems = $('plan-items');
  const agentBranches = $('agent-branches');
  const setActivity = (toggle, panel, open) => {
    const hadFocus = panel.contains(document.activeElement);
    panel.hidden = !open;
    toggle.setAttribute('aria-expanded', String(open));
    if (!open && hadFocus) toggle.focus();
  };
  agentsToggle.addEventListener('click', () => {
    const open = agentsPanel.hidden;
    setActivity(agentsToggle, agentsPanel, open);
    if (open) agentsPanel.focus();
    stick();
  });
  agentsPanel.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') { e.preventDefault(); setActivity(agentsToggle, agentsPanel, false); stick(); }
  });

  // ── Plan: pinned dock while running, a chat card once finished ──
  let plan = null, planTs = null;
  const planDone = (items) => items.filter((i) => i.status === 'completed').length;
  const planList = (items) => {
    const ul = document.createElement('ul'); ul.className = 'plan-list'; ul.setAttribute('role', 'list');
    for (const item of items) {
      const st = item.status;
      const row = document.createElement('li'); row.className = 'plan-item ' + st;
      const mark = document.createElement('span'); mark.className = 'tmark'; mark.setAttribute('aria-hidden', 'true');
      mark.textContent = st === 'completed' ? '✓' : st === 'in_progress' ? '◐' : '○';
      const label = document.createElement('span');
      const status = document.createElement('span'); status.className = 'activity-status';
      status.textContent = st === 'completed' ? 'Completed' : st === 'in_progress' ? 'In progress' : 'Pending';
      label.append(document.createTextNode(item.content + ' · '), status);
      row.append(mark, label); ul.append(row);
    }
    return ul;
  };
  const setPlanCollapsed = (collapsed) => {
    planDock.classList.toggle('collapsed', collapsed);
    planHead.setAttribute('aria-expanded', String(!collapsed));
    $('plan-chev').textContent = collapsed ? '▴' : '▾';
  };
  planHead.addEventListener('click', () => { setPlanCollapsed(!planDock.classList.contains('collapsed')); stick(); });
  const hidePlanDock = () => { planDock.hidden = true; planItems.replaceChildren(); syncRing(); };
  // The plan leaves the dock and scrolls with the chat as a tool-style card:
  // "Plan completed" when every step is done, "Plan stopped" when the run ended first.
  const detachPlan = () => {
    const items = plan; plan = null; hidePlanDock();
    if (!items || !items.length) return;
    const done = planDone(items), complete = done === items.length;
    const box = clone('tool'); box.classList.add('plan-card');
    box.querySelector('.t-head use').setAttribute('href', '#i-plan');
    box.querySelector('.t-name').textContent = 'plan';
    box.querySelector('.t-meta').textContent = planTs ? hhmm(planTs) : '';
    box.querySelector('.t-inline .t-lbl').textContent = complete ? '✓' : '■';
    const inEl = box.querySelector('.t-in');
    inEl.textContent = (complete ? 'Plan completed' : 'Plan stopped') + ' · ' + done + '/' + items.length;
    const bar = document.createElement('span'); bar.className = 'pl-bar'; bar.setAttribute('aria-hidden', 'true');
    const fill = document.createElement('span'); fill.className = 'pl-fill'; fill.style.width = (100 * done / items.length) + '%';
    bar.append(fill); box.querySelector('.t-inline').append(bar);
    box.querySelector('.t-outline .t-lbl').textContent = 'STEPS';
    box.querySelector('.t-out').replaceChildren(planList(items));
    box.addEventListener('click', () => { box.classList.toggle('expanded'); stick(); });
    end.before(box);
    stick();
  };
  // live = a running turn (dock shown); a replayed session keeps only the
  // latest list and detaches it in place.
  const renderPlan = (items, live, ts) => {
    plan = items; planTs = ts || planTs;
    if (!items.length) { hidePlanDock(); return; }
    const done = planDone(items);
    if (done === items.length) { detachPlan(); return; }
    if (!live) return;
    const cur = items.find((i) => i.status === 'in_progress') || items.find((i) => i.status !== 'completed');
    $('plan-count').textContent = done + '/' + items.length;
    $('plan-fill').style.width = (100 * done / items.length) + '%';
    $('plan-cur').textContent = cur ? cur.content : '';
    $('plan-cur').title = cur ? cur.content : '';
    planItems.replaceChildren(...planList(items).children);
    planDock.hidden = false;
    syncRing();
    stick();
  };
  const syncAgents = () => {
    const active = [...agents.values()].filter((agent) => agent.status === 'running').length;
    const count = $('agent-count');
    const text = active ? active + ' active' : agents.size + ' total';
    if (count.textContent !== 'Agents · ' + text) count.textContent = 'Agents · ' + text;
    agentsToggle.hidden = !agents.size;
  };
  const addAgent = (m) => {
    const row = document.createElement('li');
    const details = document.createElement('details'), summary = document.createElement('summary');
    const state = document.createElement('span'); state.className = 'activity-status agent-state running';
    state.textContent = m.replay ? 'Interrupted' : 'Running';
    if (m.replay) state.classList.remove('running');
    summary.append(document.createTextNode(String(m.input?.description || 'Subagent')), state);
    const detail = document.createElement('div'); detail.className = 'agent-detail';
    const steps = document.createElement('div');
    const output = document.createElement('pre'); output.hidden = true;
    detail.append(steps, output);
    // Its background jobs stay visible under the branch, outside the fold.
    const jobs = document.createElement('div'); jobs.className = 'agent-jobs';
    details.append(summary, detail); row.append(details, jobs); agentBranches.prepend(row);
    agents.set(m.id, { state, steps, output, jobs, label: String(m.input?.description || 'Subagent'), cmds: new Map(), pending: new Map(), status: m.replay ? 'interrupted' : 'running', ts: Date.parse(m.ts || '') });
    syncAgents();
  };
  const finishAgent = (agent, status, m) => {
    agent.status = status;
    agent.state.className = 'activity-status agent-state ' + status;
    const elapsed = (Date.parse(m?.ts || '') - agent.ts) / 1000;
    const label = status === 'failed' ? 'Failed' : status === 'completed' ? 'Completed' : 'Interrupted';
    agent.state.textContent = label + (elapsed >= 0 ? ' · ' + elapsed.toFixed(1) + 's' : '');
    for (const step of agent.pending.values()) step.textContent = '–';
    agent.pending.clear();
    if (m?.content) { agent.output.textContent = m.content; agent.output.hidden = false; }
    syncAgents();
  };
  // log path → the subagent row of a job it started (live and on replay).
  const agentJobs = new Map();
  const jobLine = (id, cmd) => 'job #' + id + ' ' + String(cmd || '').split('\\n')[0];
  const addAgentJob = (agent, id, log, cmd) => {
    const row = document.createElement('div'); row.className = 't-step job-step running';
    const mark = document.createElement('span'); mark.className = 'smark'; mark.textContent = '●';
    const text = document.createElement('span'); text.textContent = jobLine(id, cmd) + ' · running';
    row.append(mark, text); row.title = String(cmd || '');
    agent.jobs.append(row);
    agentJobs.set(log, { agent, row, mark, text, cmd });
  };
  const addJob = (m) => {
    const owner = agentJobs.get(m.log);
    const ok = m.exit === '0';
    if (owner) {
      owner.row.className = 't-step job-step ' + (ok ? 'ok' : 'err');
      owner.mark.textContent = ok ? '✓' : '✗';
      owner.text.textContent = jobLine(m.id, owner.cmd || m.command) + ' · ' + (ok ? '' : 'exit ' + m.exit + ' · ') + m.duration;
    }
    const origin = m.origin || owner?.agent.label;
    const event = document.createElement('details');
    event.className = 'job-output' + (m.exit !== '0' && m.exit !== '?' ? ' failed' : '');
    const summary = document.createElement('summary');
    summary.className = 't-line job-summary';
    const label = document.createElement('span'); label.className = 't-lbl'; label.textContent = 'OUT';
    const status = document.createElement('span');
    // Title: what ran and who started it, not just the exit code.
    const output = jobOutputs.get(m.log);
    const what = output ? 'Background job #' + m.id : jobLine(m.id, owner?.cmd || m.command);
    status.textContent = what + (origin ? ' · subagent «' + origin + '»' : '') + ' · '
      + (ok ? 'finished' : 'exit ' + m.exit) + ' · ' + m.duration;
    summary.append(label, status);
    const detail = document.createElement('pre'); detail.textContent = m.detail;
    event.append(summary, detail);
    if (output) {
      event.classList.add('t-outline');
      event.addEventListener('click', (e) => e.stopPropagation());
      output.replaceWith(event);
      jobOutputs.set(m.log, event);
    } else {
      event.classList.add('row', 't-io');
      end.before(event);
    }
    stick();
  };
  const closeTurnActivity = () => {
    pendingPlans.clear();
    detachPlan();
    for (const agent of agents.values()) {
      if (agent.status === 'running') finishAgent(agent, 'interrupted');
    }
  };
  const sumInput = (input) => {
    if (input == null) return '';
    if (typeof input !== 'object') return String(input);
    if (input.path) return input.path + (input.limit ? ' :' + input.limit : '');
    if (input.command) return input.command;
    if (input.description && input.prompt) return input.description;
    if (input.pattern) return input.pattern;
    const s = JSON.stringify(input); return s.length > 140 ? s.slice(0, 140) + '…' : s;
  };
  const fillOut = (box, m) => {
    const out = box.querySelector('.t-out'); out.innerHTML = '';
    box.classList.toggle('err', !!m.isError);
    const text = String(m.content == null ? '' : m.content);
    // Full output behind a click: while clipped the row shows one ellipsized
    // line; the raw text rides in the title tooltip. (Replaces the old
    // 8-lines + "+N more lines" button, which cost far more vertical space.)
    out.textContent = text;
    out.title = text;
    if (box._ts && m.ts) { const d = (Date.parse(m.ts) - box._ts) / 1000; if (d >= 0) box.querySelector('.t-meta').textContent = hhmm(m.ts) + ' · ' + d.toFixed(1) + 's'; }
    stick();
  };
  const addTool = (m) => {
    if (m.name === 'agent') { addAgent(m); return; }
    // todo/todos: sessions recorded before the tool was renamed to plan.
    if (m.name === 'plan' || m.name === 'todo') { pendingPlans.set(m.id, m.input?.steps ?? m.input?.todos); return; }
    const box = clone('tool');
    box.querySelector('.t-name').textContent = m.name;
    box.querySelector('.t-meta').textContent = hhmm(m.ts);
    const inEl = box.querySelector('.t-in');
    const inputText = sumInput(m.input);
    inEl.textContent = inputText;
    inEl.title = inputText;
    // Click anywhere on the box toggles the clipped/expanded view. Tool-name
    // selection stays safe: the head has no interactive children.
    box.addEventListener('click', () => { box.classList.toggle('expanded'); stick(); });
    box._ts = Date.parse(m.ts || '');
    end.before(box);
    if (m.id) tools[m.id] = box;
    stick();
  };
  // Child tool IDs are scoped to their own agent.
  const addSubstep = (m) => {
    const agent = agents.get(m.parent), ev = m.ev || {};
    if (!agent) return;
    if (ev.type === 'tool_end') {
      const job = /^started background job #(\\d+) \\(log: ([^\\n]+?)\\)\\./.exec(String(ev.content || ''));
      if (job && agent.cmds.has(ev.id)) addAgentJob(agent, job[1], job[2], agent.cmds.get(ev.id));
      agent.cmds.delete(ev.id);
      const mark = agent.pending.get(ev.id);
      if (mark) {
        mark.textContent = ev.is_error ? '✗' : '✓';
        mark.parentElement.classList.add(ev.is_error ? 'err' : 'ok');
        if (ev.is_error) mark.parentElement.title = String(ev.content || '');
        agent.pending.delete(ev.id);
      }
      return;
    }
    const row = document.createElement('div'); row.className = 't-step';
    const mark = document.createElement('span'); mark.className = 'smark';
    let text;
    if (ev.type === 'tool_start') {
      mark.textContent = '↳'; text = ev.name + ' ' + sumInput(ev.input); agent.pending.set(ev.id, mark);
      if (ev.name === 'bash' && ev.input?.background) agent.cmds.set(ev.id, String(ev.input.command || ''));
    }
    else if (ev.type === 'error') { row.classList.add('err'); mark.textContent = '✗'; text = String(ev.text || ''); }
    else { mark.textContent = '·'; text = String(ev.text || ''); }
    row.append(mark, document.createTextNode(text)); row.title = text;
    agent.steps.append(row);
  };
  const addResult = (m) => {
    const agent = agents.get(m.id);
    if (agent) { finishAgent(agent, m.isError ? 'failed' : 'completed', m); return; }
    if (pendingPlans.has(m.id)) {
      const items = pendingPlans.get(m.id); pendingPlans.delete(m.id);
      if (m.isError) add('err', 'Plan update failed · ' + (m.content || 'Unknown error'));
      else if (Array.isArray(items)) renderPlan(items.filter((item) =>
        typeof item?.content === 'string' && ['pending', 'in_progress', 'completed'].includes(item.status)
      ).slice(0, 50), !m.replay, m.ts);
      return;
    }
    const box = (m.id && tools[m.id]) || null;
    if (box) {
      fillOut(box, m);
      if (m.jobLog && box.querySelector('.t-name').textContent === 'bash') jobOutputs.set(m.jobLog, box.querySelector('.t-outline'));
      return;
    }
    const b = clone('tool');
    b.querySelector('.t-name').textContent = 'result';
    b.querySelector('.t-inline').remove();
    end.before(b);
    fillOut(b, m);
  };

  const grow = () => { inp.style.height = 'auto'; inp.style.height = Math.min(inp.scrollHeight, 140) + 'px'; };
  // Mid-run input. Steers go to the running agent (unacked until a 'steered'
  // event says they landed); the queue holds one message for after the run.
  let unacked = [], queued = null, stopped = false, nextAsk = null;
  const qBox = $('queued'), qText = $('q-text');
  const setQueued = (t) => { queued = t; qText.textContent = t || ''; qText.title = t || ''; qBox.hidden = !t; };
  $('q-drop').addEventListener('click', () => setQueued(null));
  const runStat = () => { stat.textContent = unacked.length ? 'steering ×' + unacked.length + ' · lands after the current step' : 'running…'; };
  const takeDraft = () => { const t = inp.value.trim(); inp.value = ''; grow(); return t; };
  // Undelivered steers stay visible as dimmed bubbles until 'steered' lands
  // them (or the run ends and they go back to the input / next message).
  let pendingEls = [];
  const dropPending = () => { pendingEls.forEach((el) => el.remove()); pendingEls = []; };
  const steer = (interrupt) => {
    const text = takeDraft();
    if (!text) return;
    unacked.push(text); runStat();
    const el = clone('user'); el.classList.add('pending'); el.textContent = text;
    el.title = interrupt ? 'interrupting the current step…' : 'queued · lands after the current step';
    end.before(el); pendingEls.push(el); stick();
    vscode.postMessage({ type: 'steer', text, interrupt });
  };
  const stop = () => { stopped = true; vscode.postMessage({ type: 'stop' }); };
  // Send button: arrow when idle; mid-run an X that interrupts — with a draft
  // the draft is the correction, with an empty input it stops the run.
  const onSend = () => {
    if (!busy.checked) return submit();
    if (inp.value.trim()) return steer(true);
    stop();
  };
  // Esc always stops a run, whatever is in the input (open prompts and the
  // suggestion list handle their own Esc first).
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && !e.defaultPrevented && busy.checked) { e.preventDefault(); stop(); }
  });
  // Run ended: undelivered steers + the queue either become the next message
  // or, after a stop, go back into the input for review.
  const afterRun = (ok) => {
    const left = unacked.concat(queued ? [queued] : []).join('\\n\\n');
    unacked = []; setQueued(null); dropPending();
    const wasStopped = stopped; stopped = false;
    if (!left) return;
    if (ok && !wasStopped) { nextAsk = left; return; } // sent on 'idle'

    inp.value = left + (inp.value ? '\\n\\n' + inp.value : ''); grow();
  };
  const submit = (raw, wakes = []) => {
    const text = (raw != null ? raw : inp.value).trim();
    const prompt = [text + skillHint(text), ...wakes].filter(Boolean).join('\\n\\n');
    if (!prompt || busy.checked) return;
    setNextPrompt(null);
    if (text) {
      autoScroll = true;
      add('user', text);
      if (titleEl.textContent === 'New chat') setTitle(text.slice(0, 60));
      inp.value = ''; grow(); clearPills();
    }
    failed = false; setBusy(true); stat.textContent = 'running…';
    vscode.postMessage({ type: 'ask', text: prompt, automatic: !text });
  };

  // Next turn after a run: the user's queued text first, then any job wake-ups,
  // joined into one message. The unsent draft in the input is preserved.
  const flushNext = (wakes) => {
    const t = nextAsk || '';
    nextAsk = null;
    const draft = inp.value;
    submit(t, wakes);
    inp.value = draft; grow();
  };

  // ── Slash commands (/) and file mentions (@) ──
  const suggest = $('suggest');
  const SLASH = [
    { cmd: '/new', desc: 'Start a new chat' },
    { cmd: '/clear', desc: 'Clear this chat' },
    { cmd: '/history', desc: 'Open chat history' },
    { cmd: '/historia', desc: 'Continue from prior project work' },
    { cmd: '/settings', desc: 'Open settings' },
    { cmd: '/help', desc: 'List commands' },
  ];
  let files = [], skills = [], sgItems = [], sgSel = -1, sgMode = null;
  const hideSg = () => { suggest.hidden = true; sgItems = []; sgSel = -1; sgMode = null; };
  const updateSel = () => { [...suggest.children].forEach((c, i) => c.classList.toggle('sel', i === sgSel)); if (sgSel >= 0) suggest.children[sgSel]?.scrollIntoView({ block: 'nearest' }); };
  const showSg = (items, mode) => {
    sgItems = items; sgMode = mode; sgSel = items.length ? 0 : -1;
    if (!items.length) { hideSg(); return; }
    suggest.innerHTML = '';
    items.forEach((it, i) => {
      const d = document.createElement('div'); d.className = 'sg-item' + (i === 0 ? ' sel' : '');
      if (mode === 'slash') {
        const a = document.createElement('span'); a.className = 'sg-cmd'; a.textContent = it.cmd;
        d.append(a);
        if (it.skill) { const tag = document.createElement('span'); tag.className = 'sg-tag' + (it.enabled ? '' : ' off'); tag.textContent = it.enabled ? 'skill' : 'skill · off'; d.append(tag); }
        if (it.desc) { const b = document.createElement('span'); b.className = 'sg-desc'; b.textContent = it.desc; d.append(b); }
      }
      else { const a = document.createElement('span'); a.className = 'sg-path'; a.textContent = it; d.append(a); }
      d.addEventListener('mousedown', (e) => { e.preventDefault(); accept(i); });
      suggest.append(d);
    });
    suggest.hidden = false;
  };
  // The '@…' or '/…' word the caret sits at the end of, anywhere in the text.
  // \`start\` is where the word begins, sigil included.
  const tokenAt = (sigil) => {
    const before = inp.value.slice(0, inp.selectionStart);
    const m = before.match(sigil === '@' ? /(^|\\s)@(\\S*)$/ : /(^|\\s)\\/([^\\s\\/]*)$/);
    return m ? { q: m[2], start: inp.selectionStart - m[2].length - 1 } : null;
  };
  const fileToken = () => tokenAt('@');
  const refreshSg = () => {
    const st = tokenAt('/');
    if (st) {
      if (!skills.length) vscode.postMessage({ type: 'skills' });
      const q = st.q.toLowerCase();
      // Built-in commands act on the whole composer, so only a lone '/word' offers them.
      const alone = st.start === 0 && inp.value.trim() === '/' + st.q;
      const cmds = alone ? SLASH.filter((c) => c.cmd.slice(1).startsWith(q)) : [];
      // Slash menu offers only ENABLED skills: the backend allowlist (skills.enabled)
      // would reject the rest, so offering them is noise. Enable skills in Settings.
      const sk = skills.filter((s) => s.enabled && s.name.toLowerCase().includes(q)).map((s) => ({ cmd: '/' + s.name, desc: s.desc, skill: true, enabled: true }));
      return showSg(cmds.concat(sk), 'slash');
    }
    const ft = fileToken();
    if (ft) {
      if (!files.length) vscode.postMessage({ type: 'files' });
      const q = ft.q.toLowerCase();
      return showSg(files.filter((f) => f.toLowerCase().includes(q)).slice(0, 50), 'file');
    }
    hideSg();
  };
  const runSlash = (cmd) => {
    if (cmd === '/historia') {
      inp.value = '/historia ';
      hideSg(); grow(); inp.focus();
      const p = inp.value.length; inp.setSelectionRange(p, p);
      return;
    }
    inp.value = ''; grow(); hideSg();
    if (cmd === '/new' || cmd === '/clear') vscode.postMessage({ type: 'reset' });
    else if (cmd === '/history') { vscode.postMessage({ type: 'history' }); histOverlay.hidden = false; }
    else if (cmd === '/settings') vscode.postMessage({ type: 'settings' });
    else if (cmd === '/help') addAssistant('**Commands**\\n\\n- \`/new\` — start a new chat\\n- \`/clear\` — clear this chat\\n- \`/history\` — open chat history\\n- \`/historia [date or topic]\` — continue prior project work\\n- \`/settings\` — open settings\\n\\nType \`@\` to mention a project file.');
  };
  const accept = (i) => {
    const it = sgItems[i]; if (it == null) return;
    if (sgMode === 'slash') {
      if (it.skill) return replaceToken(tokenAt('/'), it.cmd);
      return runSlash(it.cmd);
    }
    replaceToken(fileToken(), '@' + it);
  };
  // Swap the word under the caret for the picked item, leaving the rest of the text alone.
  const replaceToken = (tok, text) => {
    if (!tok) return hideSg();
    const pos = inp.selectionStart, v = inp.value;
    const tail = v.slice(pos).replace(/^\\S*/, '');
    inp.value = v.slice(0, tok.start) + text + (tail.startsWith(' ') ? '' : ' ') + tail;
    const caret = tok.start + text.length + 1;
    hideSg(); grow(); inp.focus(); inp.setSelectionRange(caret, caret);
  };
  // Inline '/skill' mentions stay as typed for the user; the model gets one
  // trailing line naming them so it loads each skill's instructions first.
  const skillHint = (text) => {
    const names = [...new Set([...text.matchAll(/(?:^|\\s)\\/([^\\s\\/]+)/g)].map((m) => m[1]))]
      .filter((n) => skills.some((s) => s.name === n && s.enabled));
    return names.length ? '\\n\\n(Skills requested: ' + names.join(', ') + ' — call load_skill for each before starting.)' : '';
  };

  // Image paste. The webview has no clipboard-read API, but a real paste event
  // carries the bitmap, so the gesture stays the user's and nothing is polled.
  const pills = $('pills');
  inp.addEventListener('paste', (e) => {
    const file = [...(e.clipboardData?.items ?? [])]
      .filter((it) => it.kind === 'file' && it.type.startsWith('image/'))
      .map((it) => it.getAsFile())[0];
    if (!file) return; // plain text paste — let the textarea handle it
    e.preventDefault();
    const r = new FileReader();
    r.onload = () => {
      const data = String(r.result).split(',')[1] || '';
      const ext = (file.type.split('/')[1] || 'png').replace('jpeg', 'jpg');
      vscode.postMessage({ type: 'attach', name: 'paste.' + ext, data });
    };
    r.readAsDataURL(file);
  });
  const addPill = (label, id) => {
    const p = document.createElement('span');
    p.className = 'pill';
    p.textContent = '📎 ' + label;
    const x = document.createElement('button');
    x.className = 'pill-x';
    x.textContent = '×';
    x.title = 'Remove image';
    x.onclick = () => {
      vscode.postMessage({ type: 'detach', id });
      p.remove();
      pills.hidden = !pills.children.length;
      inp.focus();
    };
    p.append(x);
    pills.append(p);
    pills.hidden = false;
  };
  const clearPills = () => { pills.innerHTML = ''; pills.hidden = true; };

  // Next-prompt suggestion: shown as the placeholder of the empty composer; Tab takes it.
  const basePlaceholder = inp.placeholder;
  let nextPrompt = null;
  const setNextPrompt = (t) => {
    nextPrompt = t || null;
    inp.placeholder = nextPrompt ? nextPrompt + '   ⇥ Tab' : basePlaceholder;
  };
  inp.addEventListener('input', () => { grow(); refreshSg(); });
  inp.addEventListener('keydown', (e) => {
    if (e.key === 'Tab' && !e.shiftKey && nextPrompt && !inp.value && suggest.hidden) {
      e.preventDefault();
      inp.value = nextPrompt; setNextPrompt(null); grow();
      return;
    }
    if (!suggest.hidden) {
      if (e.key === 'ArrowDown') { e.preventDefault(); sgSel = Math.min(sgSel + 1, sgItems.length - 1); return updateSel(); }
      if (e.key === 'ArrowUp') { e.preventDefault(); sgSel = Math.max(sgSel - 1, 0); return updateSel(); }
      if (e.key === 'Enter' || e.key === 'Tab') { e.preventDefault(); return accept(sgSel); }
      if (e.key === 'Escape') { e.preventDefault(); return hideSg(); }
    }
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      if (!busy.checked) return submit();
      if (e.altKey) { if (!queued) setQueued(takeDraft()); return; }
      return steer(false);
    }
  });
  send.addEventListener('click', onSend);
  document.querySelectorAll('.chip').forEach((c) => c.addEventListener('click', () => submit(c.dataset.p)));

  // ── Top bar + history ──
  const titleEl = $('title'), histOverlay = $('history'), histList = $('hist-list');
  const setTitle = (t) => { titleEl.textContent = t || 'New chat'; };
  const clearChat = () => {
    log.querySelectorAll('.row, .msg-actions').forEach((n) => n.remove());
    for (const k in tools) delete tools[k];
    jobOutputs.clear();
    plan = null; planTs = null; hidePlanDock();
    pendingPlans.clear(); agents.clear(); agentJobs.clear(); agentBranches.replaceChildren();
    setActivity(agentsToggle, agentsPanel, false); syncAgents();
    nextAsk = null;
  };
  const rel = (ts) => {
    const s = Math.max(0, (Date.now() - ts) / 1000);
    if (s < 60) return 'just now';
    const m = Math.floor(s / 60); if (m < 60) return m + 'm';
    const h = Math.floor(m / 60); if (h < 24) return h + 'h';
    const d = Math.floor(h / 24); if (d < 7) return d + 'd';
    return Math.floor(d / 7) + 'w';
  };
  const renderRow = (m) => {
    if (m.type === 'user') add('user', m.text);
    else if (m.type === 'job') addJob(m);
    else if (m.type === 'assistant') addAssistant(m.text);
    else if (m.type === 'thinking') { if (m.text) add('thinking', m.text); }
    else if (m.type === 'tool') addTool({ ...m, replay: true });
    else if (m.type === 'toolresult') addResult({ ...m, replay: true });
    else if (m.type === 'substep') addSubstep(m);
  };
  $('btn-history').addEventListener('click', () => { vscode.postMessage({ type: 'history' }); histOverlay.hidden = false; });
  $('hist-close').addEventListener('click', () => { histOverlay.hidden = true; });
  $('btn-new').addEventListener('click', () => { vscode.postMessage({ type: 'reset' }); });

  // Settings panel (skills + MCP checkbox lists, like the TUI subsections)
  const settingsPanel = $('settings-panel');
  const updateAccount = () => { const el = $('cur-account'); if (el) el.textContent = 'Active: ' + (providerEl.textContent || '—') + ' · ' + (modelEl.textContent || '—'); };
  const openSettings = () => { vscode.postMessage({ type: 'config' }); settingsPanel.hidden = false; histOverlay.hidden = true; updateAccount(); };
  $('btn-settings').addEventListener('click', openSettings);
  $('set-close').addEventListener('click', () => { settingsPanel.hidden = true; });
  $('open-vs-settings').addEventListener('click', () => vscode.postMessage({ type: 'settings' }));
  $('btn-signin').addEventListener('click', () => vscode.postMessage({ type: 'signIn' }));
  $('model').addEventListener('click', () => vscode.postMessage({ type: 'setModel' }));
  $('thinking-level').addEventListener('click', () => vscode.postMessage({ type: 'setThinking' }));
  $('perm-mode').addEventListener('click', () => vscode.postMessage({ type: 'setPermMode' }));
  // Skill palette (proposta B): trigger + inline command palette with fuzzy search.
  // Match on name and description: name-prefix > word > substring-name > substring-desc
  // > subsequence (e.g. "ytb" → youtube-knowledge); multi-token AND; score-ranked.
  const rootPath = (root) => ({ global: '~/.sirbone/skills', 'global-compat': '~/.agents/skills',
                                project: '.sirbone/skills', 'project-compat': '.agents/skills' })[root] || root;
  const rangePos = (start, len) => Array.from({ length: len }, (_, i) => start + i);
  const subseq = (text, q) => {
    let best = null;
    for (let start = 0; start <= text.length - q.length; start++) {
      if (text[start] !== q[0]) continue;
      const pos = [start];
      let qi = 1;
      for (let i = start + 1; i < text.length && qi < q.length; i++)
        if (text[i] === q[qi]) { pos.push(i); qi++; }
      if (qi !== q.length) continue;
      const gap = pos[pos.length - 1] - pos[0] + 1 - q.length;
      if (!best || gap < best.gap) best = { positions: pos, gap };
    }
    return best;
  };
  const matchSkill = (s, token) => {
    const name = s.name.toLowerCase(), desc = (s.desc || '').toLowerCase();
    if (name.startsWith(token)) return { score: 0, field: 'name', positions: rangePos(0, token.length) };
    const words = [...name.matchAll(/[a-z0-9]+/g)];
    const word = words.find((w) => w[0] === token);
    if (word) return { score: 100, field: 'name', positions: rangePos(word.index, token.length) };
    const wp = words.find((w) => w[0].startsWith(token));
    if (wp) return { score: 200, field: 'name', positions: rangePos(wp.index, token.length) };
    const ni = name.indexOf(token);
    if (ni !== -1) return { score: 300 + Math.min(ni, 99) / 100, field: 'name', positions: rangePos(ni, token.length) };
    const di = desc.indexOf(token);
    if (di !== -1) return { score: 400 + Math.min(di, 99) / 100, field: 'desc', positions: rangePos(di, token.length) };
    const fz = subseq(name, token);
    if (fz) return { score: 500 + Math.min(fz.gap, 99), field: 'name', positions: fz.positions };
    if (token.length >= 3) {
      const fd = subseq(desc, token);
      if (fd && fd.gap <= 12) return { score: 700 + Math.min(fd.gap, 99), field: 'desc', positions: fd.positions };
    }
    return null;
  };
  const escHTML = (v) => String(v).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const hi = (text, positions) => {
    let out = '', marked = false;
    for (let i = 0; i < text.length; i++) {
      const m = positions.has(i);
      if (m && !marked) { out += '<mark>'; marked = true; } else if (!m && marked) { out += '</mark>'; marked = false; }
      out += escHTML(text[i]);
    }
    if (marked) out += '</mark>';
    return out;
  };
  let skillPaletteSkills = [];
  const skillSearch = (query) => {
    const tokens = query.trim().toLowerCase().split(/\\s+/).filter(Boolean);
    const results = skillPaletteSkills.map((s) => {
      const namePos = new Set(), descPos = new Set();
      let score = 0, ok = true;
      for (const t of tokens) {
        const m = matchSkill(s, t);
        if (!m) { ok = false; break; }
        score += m.score;
        const target = m.field === 'name' ? namePos : descPos;
        m.positions.forEach((p) => target.add(p));
      }
      return ok ? { s, score, namePos, descPos } : null;
    }).filter(Boolean);
    if (tokens.length) results.sort((a, b) => a.score - b.score || a.s.name.localeCompare(b.s.name));
    return results;
  };
  const spRender = () => {
    const host = $('sp-results'), q = $('sp-search').value;
    $('sp-clear').disabled = !q;
    const results = skillSearch(q);
    $('sp-count').textContent = tokens_or_counts(q, results);
    if (!results.length) { host.innerHTML = '<div class="sp-empty">No matching skills.</div>'; return; }
    host.innerHTML = results.map(({ s, namePos, descPos }) => \`
      <button class="sp-skill" data-name="\${escHTML(s.name)}" role="switch" aria-checked="\${s.enabled}" title="\${escHTML(s.desc || '')}\${s.mtimeDays != null ? ' · last modified ' + spAgeDate(s.mtimeDays) : ''}">
        <div class="sp-main">
          <div class="sp-namerow">
            <span class="sp-name">\${hi(s.name, namePos)}\${spAge(s)}</span>
            <span class="sp-path">\${escHTML(rootPath(s.root))}</span>
          </div>
          <div class="sp-desc">\${hi(s.desc || '', descPos)}</div>
        </div>
        <span class="sp-switch" aria-hidden="true"></span>
      </button>\`).join('');
  };
  // Skill age (proposal 1: inline text after the name; accent when < 7 days old).
  const spAge = (s) => s.mtimeDays == null ? '' :
    \`<span class="sp-age\${s.mtimeDays < 7 ? ' fresh' : ''}">\${spAgeStr(s.mtimeDays)}</span>\`;
  const spAgeStr = (days) => days < 7 ? \`\${days}d\` : days < 30 ? \`\${Math.floor(days / 7)}w\`
    : days < 365 ? \`\${Math.floor(days / 30)}mo\` : \`\${Math.floor(days / 365)}y\`;
  const spAgeDate = (days) => new Date(Date.now() - days * 864e5).toISOString().slice(0, 10) + \` (\${days}d ago)\`;
  const tokens_or_counts = (q, results) => q.trim()
    ? \`\${results.length} match\${results.length === 1 ? '' : 'es'}\`
    : \`\${skillPaletteSkills.filter((s) => s.enabled).length}/\${skillPaletteSkills.length} enabled\`;
  let spBuilt = false;
  const buildSkillPalette = (skillsList) => {
    skillPaletteSkills = skillsList;
    if (!spBuilt) {
      spBuilt = true;
      const host = $('skill-palette-host');
      host.innerHTML = \`
        <button class="sp-trigger" id="sp-open" aria-expanded="false" aria-controls="sp-palette">
          <svg viewBox="0 0 24 24" fill="none" stroke-width="1.8" aria-hidden="true"><circle cx="10.5" cy="10.5" r="6.5"/><path d="m16 16 4.5 4.5"/></svg>
          <span class="sp-t">Find or toggle a skill...</span>
          <span class="sp-c"></span>
        </button>
        <div class="sp-palette" id="sp-palette" hidden>
          <div class="sp-head">
            <div class="sp-searchrow">
              <input id="sp-search" placeholder="Search or toggle skills..." autocomplete="off" spellcheck="false">
              <button class="sp-clear" id="sp-clear" disabled title="Clear search">✕</button>
            </div>
            <div class="sp-caption"><span id="sp-count"></span><button class="sp-close" id="sp-close">Done</button></div>
          </div>
          <div class="sp-results" id="sp-results"></div>
        </div>\`;
      const palette = $('sp-palette'), open = $('sp-open'), search = $('sp-search');
      const toggle = (show) => {
        palette.hidden = !show;
        open.setAttribute('aria-expanded', String(show));
        if (show) { spRender(); search.focus(); } else { search.value = ''; }
      };
      open.addEventListener('click', () => toggle(palette.hidden));
      $('sp-close').addEventListener('click', () => toggle(false));
      search.addEventListener('input', spRender);
      $('sp-clear').addEventListener('click', () => { search.value = ''; spRender(); search.focus(); });
      search.addEventListener('keydown', (e) => {
        if (e.key === 'Escape') { e.stopPropagation(); toggle(false); open.focus(); }
        else if (e.key === 'Enter') {
          e.preventDefault();
          const rows = [...host.querySelectorAll('.sp-skill')];
          if (rows.length && palette.hidden === false) rows[0].click();
        }
      });
      host.addEventListener('click', (e) => {
        const row = e.target.closest('.sp-skill');
        if (row) vscode.postMessage({ type: 'toggleSkill', name: row.dataset.name, on: row.getAttribute('aria-checked') !== 'true' });
      });
    } else {
      spRender();
    }
    $('sp-open').querySelector('.sp-c').textContent = \`\${skillPaletteSkills.filter((s) => s.enabled).length}/\${skillPaletteSkills.length}\`;
  };
  const renderConfig = (skillsList, mcp) => {
    buildSkillPalette(skillsList);
    const build = (host, items, kind, emptyMsg) => {
      host.innerHTML = '';
      if (!items.length) { const e = document.createElement('div'); e.className = 'set-empty'; e.textContent = emptyMsg; host.append(e); return; }
      for (const it of items) {
        const row = document.createElement('div'); row.className = 'set-row' + (it.enabled ? ' on' : '');
        const box = document.createElement('span'); box.className = 'set-box'; box.textContent = it.enabled ? '✓' : '';
        const main = document.createElement('div'); main.className = 'set-main';
        const nm = document.createElement('span'); nm.className = 'set-name'; nm.textContent = it.name;
        const ds = document.createElement('span'); ds.className = 'set-desc'; ds.textContent = kind === 'skill' ? (it.desc || '') : (it.cmd || '');
        main.append(nm, ds); row.append(box, main);
        row.addEventListener('click', () => vscode.postMessage({ type: kind === 'skill' ? 'toggleSkill' : 'toggleMcp', name: it.name, on: !it.enabled }));
        host.append(row);
      }
    };
    build($('set-mcp'), mcp, 'mcp', 'No MCP servers in ~/.sirbone/mcp.json.');
  };
  addEventListener('keydown', (e) => {
    if ((e.ctrlKey || e.metaKey) && (e.key === 'n' || e.key === 'N')) { e.preventDefault(); vscode.postMessage({ type: 'reset' }); }
    else if ((e.ctrlKey || e.metaKey) && e.key === ',') { e.preventDefault(); openSettings(); }
  });

  // Modal for a permission gate / ask_user question streamed from the agent.
  // Answers post {type:'promptReply', id, index?, text?} back to the extension,
  // which writes it to sirbone's stdin control channel.
  function showPrompt(id, p) {
    document.querySelectorAll('.prompt-back').forEach((n) => n.remove());
    const isPerm = p.kind && p.kind.type === 'permission';
    const round = p.kind && p.kind.type === 'question_round' ? (p.questions || []) : null;
    const glob = (p.kind && p.kind.suggested_glob) || '';
    const back = document.createElement('div'); back.className = 'prompt-back';
    const box = document.createElement('div'); box.className = 'prompt-box' + (isPerm ? ' perm' : '');
    box.tabIndex = -1;
    back.append(box); document.body.append(back);
    const answers = [];
    const send = (msg) => { vscode.postMessage(Object.assign({ type: 'promptReply', id }, msg)); back.remove(); };
    const el = (tag, cls, text) => { const n = document.createElement(tag); if (cls) n.className = cls; if (text != null) n.textContent = text; return n; };
    // ask_user options arrive as "label — description"; permission rows get
    // theirs from what the agent does with each answer.
    const split = (opt, i) => {
      if (isPerm) return [opt, ['run this call; ask again next time', 'save this rule to the project config', 'block it; the model must find another way'][i] || ''];
      const k = opt.indexOf(' — ');
      return k < 0 ? [opt, ''] : [opt.slice(0, k), opt.slice(k + 3)];
    };
    const render = (qi) => {
      const q = round ? round[qi] : p;
      if (!q) return;
      box.innerHTML = '';
      const head = el('div', 'prompt-head');
      head.append(el('span', 'prompt-badge', isPerm ? '⚠ Permission' : round ? 'Question ' + (qi + 1) + '/' + round.length : 'Question'));
      box.append(head, el('div', 'prompt-title', q.title || (isPerm ? 'Permission required' : 'Question')));
      if (q.detail) box.append(el(isPerm ? 'pre' : 'div', isPerm ? 'prompt-detail' : 'prompt-sub', q.detail));
      const answer = (index, text) => {
        if (!round) return send({ index, text });
        answers[qi] = { index, text };
        if (qi + 1 < round.length) render(qi + 1); else send({ answers });
      };
      const cards = [];
      const list = el('div', 'prompt-cards');
      (q.options || []).forEach((opt, i) => {
        const [label, desc] = split(opt, i);
        const card = el('div', 'pcard'); card.tabIndex = 0; card.setAttribute('role', 'button');
        const main = el('div', 'pcard-main');
        main.append(el('span', 'pcard-label', label));
        if (desc) main.append(el('span', 'pcard-desc', desc));
        let inp = null;
        if (isPerm && i === 1) {
          // "Allow always": the rule is editable before it is saved.
          inp = el('input', 'prompt-in pcard-glob'); inp.value = glob; inp.spellcheck = false;
          inp.title = 'Rule saved to the project allow list';
          inp.addEventListener('click', (ev) => ev.stopPropagation());
          inp.addEventListener('keydown', (ev) => { ev.stopPropagation(); if (ev.key === 'Enter') { ev.preventDefault(); go(); } });
          main.append(inp);
        }
        const go = () => answer(i, inp ? (inp.value.trim() || null) : null);
        card.append(el('span', 'pcard-num', String(i + 1)), main);
        card.addEventListener('click', go);
        card.addEventListener('keydown', (ev) => { if (ev.key === 'Enter' || ev.key === ' ') { ev.preventDefault(); go(); } });
        cards.push(card); list.append(card);
      });
      box.append(list);
      let other = null;
      if (q.allow_free_text) {
        const row = el('div', 'prompt-other');
        other = el('input', 'prompt-in');
        other.placeholder = isPerm ? 'Deny and tell the agent what to do instead…' : 'Other…';
        const b = el('button', 'prompt-btn', isPerm ? 'Deny' : 'Other');
        const go = () => { const t = other.value.trim(); if (t || isPerm) answer(null, t || null); else other.focus(); };
        b.addEventListener('click', go);
        other.addEventListener('keydown', (ev) => { ev.stopPropagation(); if (ev.key === 'Enter') { ev.preventDefault(); go(); } else if (ev.key === 'Escape') box.focus(); });
        row.append(other, b); box.append(row);
      }
      const n = Math.min(cards.length, 9);
      box.append(el('div', 'prompt-hint', (n ? '1-' + n + ' pick · ↑↓ move · ' : '') + 'Enter confirm · Esc ' + (isPerm ? 'deny' : 'cancel')));
      box.onkeydown = (ev) => {
        if (ev.target instanceof HTMLInputElement) return;
        const at = cards.indexOf(document.activeElement);
        if (/^[1-9]$/.test(ev.key) && Number(ev.key) <= cards.length) { ev.preventDefault(); cards[Number(ev.key) - 1].click(); }
        else if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') {
          ev.preventDefault();
          const step = ev.key === 'ArrowDown' ? 1 : -1;
          const next = at < 0 ? 0 : at + step;
          if (next >= cards.length && other) other.focus();
          else if (cards.length) cards[(next + cards.length) % cards.length].focus();
        }
        else if (ev.key === 'Escape') { ev.preventDefault(); send({ index: null, text: null }); }
      };
      (cards[0] || other || box).focus();
    };
    render(0);
  }

  // Waiting LED: an LLM request (main agent or a subagent) is queued behind the
  // concurrency cap or backing off after a rate limit. Shows a live countdown;
  // the next piece of stream traffic means requests flow again and clears it.
  const led = $('led'), ledText = $('led-text');
  let ledTimer = null, jobsTip = '', jobsCount = 0, failed = false;
  // One ring state at a time, highest priority first (see the CSS above).
  const syncRing = () => {
    const live = busy.checked && plan && plan.length && !planDock.hidden;
    const state = !led.hidden ? 'wait' : live ? 'plan' : busy.checked ? 'work'
      : failed ? 'fail' : jobsCount ? 'jobs' : '';
    document.body.dataset.ring = state;
    if (state !== 'plan') return;
    // One arc per step, small gaps between them, clockwise from the top.
    const n = plan.length, seg = 360 / n, gap = Math.min(6, seg / 4);
    const ip = plan.findIndex((i) => i.status === 'in_progress');
    const cur = ip >= 0 ? ip : Math.max(0, plan.findIndex((i) => i.status !== 'completed'));
    const arc = (i, color) => color + ' ' + (i * seg + gap / 2) + 'deg ' + ((i + 1) * seg - gap / 2) + 'deg';
    const stops = plan.map((step, i) => 'transparent ' + (i * seg) + 'deg ' + (i * seg + gap / 2) + 'deg, '
      + arc(i, step.status === 'completed' ? 'var(--accent)' : 'color-mix(in srgb, var(--fg) 18%, transparent)')
      + ', transparent ' + ((i + 1) * seg - gap / 2) + 'deg ' + ((i + 1) * seg) + 'deg');
    send.style.setProperty('--ring-steps', 'conic-gradient(' + stops.join(', ') + ')');
    send.style.setProperty('--ring-cur', 'conic-gradient(transparent 0deg ' + (cur * seg + gap / 2) + 'deg, '
      + arc(cur, 'var(--accent)') + ', transparent ' + ((cur + 1) * seg - gap / 2) + 'deg 360deg)');
  };
  const setBusy = (on) => { busy.checked = on; syncRing(); };
  const sendTitle = send.title;
  // The ring has no text: its state rides in the send button's tooltip.
  const syncSendTitle = () => {
    send.title = [led.hidden ? '' : ledText.textContent, sendTitle, jobsTip].filter(Boolean).join('\\n');
  };
  const clearThrottle = () => {
    if (ledTimer) { clearInterval(ledTimer); ledTimer = null; }
    led.hidden = true; syncSendTitle(); syncRing();
  };
  const setThrottle = (t) => {
    clearThrottle();
    led.hidden = false; syncRing();
    if (t.kind !== 'backoff') {
      ledText.textContent = t.text || 'queued';
      led.title = 'Waiting for a free request slot: ' + (t.limit || '?') + ' requests already in flight';
      syncSendTitle();
      return;
    }
    const what = String(t.reason || '').indexOf('429') >= 0 ? 'rate limited' : 'provider error';
    const until = Date.now() + (Number(t.secs) || 0) * 1000;
    const paint = () => {
      const left = Math.max(0, Math.ceil((until - Date.now()) / 1000));
      ledText.textContent = what + ' · retry in ' + left + 's (' + t.attempt + '/' + t.max + ')';
      syncSendTitle();
    };
    led.title = String(t.reason || '');
    paint();
    ledTimer = setInterval(paint, 1000);
  };
  const STREAM_TYPES = new Set(['stream_text', 'stream_thinking', 'tool', 'toolresult', 'substep', 'prompt', 'error', 'cancelled', 'idle', 'done']);

  addEventListener('message', (e) => {
    const m = e.data;
    const throttled = m.type === 'throttle' || (m.type === 'substep' && m.ev && m.ev.type === 'throttle');
    if (throttled) { setThrottle(m.type === 'throttle' ? m : m.ev); return; }
    if (STREAM_TYPES.has(m.type)) clearThrottle();
    if (m.type === 'jobs') {
      jobsCount = m.running; syncRing();
      jobsTip = m.running ? m.running + ' background job' + (m.running > 1 ? 's' : '') + ' running:\\n' + m.tip : '';
      syncSendTitle(); return;
    }
    if (m.type === 'stream_text') streamAppend('assistant', m.text);
    else if (m.type === 'stream_thinking') streamAppend('thinking', m.text);
    else if (m.type === 'stream_ctx') setCtx(m.ctxPct);
    else if (m.type === 'assistant') addAssistant(m.text);
    else if (m.type === 'thinking') { if (m.text) add('thinking', m.text); }
    else if (m.type === 'tool') { finalizeStream(); addTool(m); }
    else if (m.type === 'toolresult') addResult(m);
    else if (m.type === 'substep') addSubstep(m);
    else if (m.type === 'prompt') { finalizeStream(); showPrompt(m.id, m.prompt || {}); }
    else if (m.type === 'error') { finalizeStream(); add('err', m.text); stat.textContent = ''; afterRun(false); failed = true; syncRing(); }
    else if (m.type === 'attachError') add('err', m.text);
    else if (m.type === 'steered') {
      finalizeStream();
      unacked = []; dropPending(); // one delivery drains the agent's whole inbox
      add('notice', m.interrupted ? '⏹ interrupted · ↳ steer' : '↳ steer', 'steer');
      add('user', m.text); runStat();
    }
    else if (m.type === 'idle') { setBusy(false); closeTurnActivity(); flushNext(m.wakes || []); }
    else if (m.type === 'job') addJob(m);
    else if (m.type === 'cancelled') { finalizeStream(); add('notice', '↩ stopped', 'steer'); failed = true; syncRing(); }
    else if (m.type === 'notice') add('notice', m.text);
    else if (m.type === 'attached') addPill(m.label, m.id);
    else if (m.type === 'status') { setQuota(m.quota); }
    else if (m.type === 'permMode') { const el = $('perm-mode'); el.textContent = m.mode; el.className = 'model-action ' + m.mode; }
    else if (m.type === 'meta') {
      if (m.provider) providerEl.textContent = m.provider;
      if (m.model) modelEl.textContent = m.model;
      $('thinking-level').textContent = '(' + (m.thinking || 'off') + ')';
      updateAccount();
    }
    else if (m.type === 'files') { files = m.list || []; refreshSg(); }
    else if (m.type === 'skills') { skills = m.list || []; if (!suggest.hidden && sgMode === 'slash') refreshSg(); }
    else if (m.type === 'config') { skills = m.skills || skills; renderConfig(m.skills || [], m.mcp || []); }
    else if (m.type === 'sessions') {
      histList.innerHTML = '';
      if (!m.list.length) { const e = document.createElement('div'); e.className = 'hist-empty'; e.textContent = 'No previous chats in this project.'; histList.append(e); }
      for (const s of m.list) {
        const it = document.createElement('div'); it.className = 'hist-item';
        it.title = (s.hasMessageTime ? 'Last message: ' : 'File updated (message time unavailable): ') + new Date(s.ts).toLocaleString() + '\\nSession: ' + s.id;
        const content = document.createElement('div'); content.className = 'hist-content';
        const t = document.createElement('div'); t.className = 'hist-title'; t.textContent = s.title;
        const metrics = document.createElement('div'); metrics.className = 'hist-metrics';
        const minutes = s.durationMs == null ? null : Math.floor(s.durationMs / 60000);
        const duration = minutes == null ? '—' : minutes < 1 ? '<1m' : minutes < 60 ? minutes + 'm' : Math.floor(minutes / 60) + 'h ' + (minutes % 60) + 'm';
        const tokens = s.inputTokens == null ? 'tokens —' : s.outputTokens == null ? fmt(s.inputTokens) + ' input tokens' : fmt(s.inputTokens + s.outputTokens) + ' tokens';
        metrics.textContent = s.turns + (s.turns === 1 ? ' turn' : ' turns') + ' · ' + duration + ' · ' + tokens;
        metrics.title = 'Turns are user requests. Duration is elapsed time between the first and last recorded messages, including pauses. Token totals include input and output when both are available.';
        content.append(t, metrics);
        const tm = document.createElement('span'); tm.className = 'hist-time'; const dt = new Date(s.ts); tm.textContent = rel(s.ts) + ' (' + String(dt.getHours()).padStart(2, '0') + ':' + String(dt.getMinutes()).padStart(2, '0') + ')';
        const del = document.createElement('button'); del.className = 'hist-delete'; del.type = 'button'; del.title = 'Delete chat'; del.setAttribute('aria-label', 'Delete chat: ' + s.title);
        del.innerHTML = '<svg aria-hidden="true"><use href="#i-trash"/></svg>';
        del.addEventListener('click', (e) => { e.stopPropagation(); vscode.postMessage({ type: 'deleteSession', id: s.id }); });
        it.append(content, tm, del);
        it.addEventListener('click', () => vscode.postMessage({ type: 'open', id: s.id }));
        histList.append(it);
      }
    }
    else if (m.type === 'suggestion') { if (!busy.checked) setNextPrompt(m.text); }
    else if (m.type === 'load') {
      setNextPrompt(null);
      clearChat(); setTitle(m.title);
      for (const ev of m.events) renderRow(ev);
      closeTurnActivity();
      histOverlay.hidden = true; failed = false; setBusy(false); stat.textContent = '';
    }
    else if (m.type === 'done') {
      finalizeStream();
      const u = m.usage;
      stat.textContent = u ? (fmt(u.input_tokens) + ' in · ' + fmt(u.output_tokens) + ' out · ' + u.tool_calls + ' tools') : '';
      if (m.ctxPct != null) setCtx(m.ctxPct);
      setQuota(m.quota);
      afterRun(true);
    } else if (m.type === 'cleared') {
      setNextPrompt(null);
      streamEl = null; streamBuf = ''; streamKind = null;
      clearChat(); setTitle('New chat'); histOverlay.hidden = true;
      failed = false; setBusy(false); stat.textContent = '';
      ctxpct.textContent = '—'; ctxfill.style.width = '0%'; quotaEl.textContent = '—';
    }
  });

  vscode.postMessage({ type: 'ready' });
</script>
</body>
</html>`;
}

export function deactivate() {}
