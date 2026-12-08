// Syntax-check the webview's inline script. It lives inside a TS template
// literal, so a `'\n'` written there becomes a real newline in the emitted JS
// and the whole panel dies silently (no meta, no send). tsc cannot see that.
const fs = require("fs"), path = require("path"), vm = require("vm"), Module = require("module");

const stub = () => new Proxy(function () {}, { get: (_t, k) => (k === Symbol.toPrimitive ? () => "" : stub()), apply: () => stub() });
const load = Module._load;
Module._load = function (req, ...rest) { return req === "vscode" ? stub() : load.call(this, req, ...rest); };

const file = path.resolve(__dirname, "..", "out", "extension.js");
const mod = new Module(file, null);
mod.filename = file;
mod.paths = Module._nodeModulePaths(path.dirname(file));
mod._compile(fs.readFileSync(file, "utf8") + "\nmodule.exports.__getHtml = getHtml;", file);

const html = mod.exports.__getHtml({ cspSource: "csp" }, new Proxy({}, { get: () => "asset" }), "NONCE");
const scripts = [...html.matchAll(/<script nonce="NONCE">([\s\S]*?)<\/script>/g)].map((m) => m[1]);
if (!scripts.length) throw new Error("check-webview: no inline script found in getHtml output");
scripts.forEach((src, i) => {
  try { new vm.Script(src, { filename: `webview-inline-${i}.js` }); }
  catch (e) { console.error(`check-webview: inline script ${i} does not parse:\n${e.stack}`); process.exit(1); }
});
console.log(`check-webview: ${scripts.length} inline script(s) parse`);
