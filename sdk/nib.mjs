// nib extension SDK for JavaScript / TypeScript (Node 22+). Written by nib next to your
// extensions as node_modules/nib, so this works from any extension file:
//
//   import nib from "nib";
//
//   nib.registerCommand("hello", {
//     description: "Say hello",
//     handler: async (args, ctx) => ctx.ui.notify(`Hello ${args || "world"}!`),
//   });
//
//   nib.on("tool_call", async (event, ctx) => {
//     if (event.tool_name === "bash" && /rm -rf/.test(event.input.command)) {
//       const ok = await ctx.ui.confirm("Dangerous command", event.input.command);
//       if (!ok) return { block: true, reason: "The user blocked this command." };
//     }
//   });
//
// The API follows pi's extension API (registerCommand, registerTool, registerShortcut, on,
// ctx.ui.select/confirm/input/editor/notify/setStatus/setWidget/setFooter/setHeader/custom…),
// adapted to run in its own process: anything that reads from nib returns a Promise.
// stdout carries the protocol, so console.log is redirected to stderr (nib keeps the tail
// for error reports).
//
// Protocol reference: docs/extensions.md in the nib repository.

import { createInterface } from "node:readline";
import { format } from "node:util";
import { execFile } from "node:child_process";

const write = (msg) => process.stdout.write(JSON.stringify(msg) + "\n");
console.log = console.info = console.debug = (...a) => process.stderr.write(format(...a) + "\n");

let nextId = 1;
const pending = new Map();
function request(method, params = {}) {
  const id = nextId++;
  write({ id, method, params });
  return new Promise((resolve, reject) => pending.set(id, { resolve, reject }));
}
const notify = (method, params = {}) => write({ method, params });

// ---------------------------------------------------------------- state

const handlers = new Map(); // event -> [fn]
const commands = new Map();
const tools = new Map();
const shortcuts = new Map();
const toolRenderers = new Map();
const messageRenderers = new Map();
const entryRenderers = new Map();
const inputListeners = new Set();
const autocomplete = [];
const components = new Map(); // id -> {component, ...}
const widgets = new Map(); // key -> {content, placement}
let footer = null, header = null;
const cancels = new Map(); // request id -> AbortController
const initHooks = [];
const env = { width: 80, height: 24, theme: { name: "terminal", colors: {}, ansi: {} }, hasUI: false, mode: "print", cwd: process.cwd(), state: {} };

// ---------------------------------------------------------------- text helpers

const ANSI_RE = /\x1b\[[0-9;]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g;
/** Display width of a string (ANSI escapes don't count; wide characters count 2). */
export function visibleWidth(s) {
  let w = 0;
  for (const ch of String(s).replace(ANSI_RE, "")) w += charWidth(ch);
  return w;
}
function charWidth(ch) {
  const c = ch.codePointAt(0);
  if (c < 32 || (c >= 0x7f && c < 0xa0) || (c >= 0x300 && c < 0x370) || c === 0x200b || (c >= 0xfe00 && c <= 0xfe0f)) return 0;
  if ((c >= 0x1100 && c <= 0x115f) || (c >= 0x2e80 && c <= 0xa4cf) || (c >= 0xac00 && c <= 0xd7a3) || (c >= 0xf900 && c <= 0xfaff) ||
      (c >= 0xfe30 && c <= 0xfe4f) || (c >= 0xff00 && c <= 0xff60) || (c >= 0xffe0 && c <= 0xffe6) || (c >= 0x1f300 && c <= 0x1faff) ||
      (c >= 0x20000 && c <= 0x3fffd)) return 2;
  return 1;
}
/** Cut a string to `width` columns, keeping ANSI styling, adding `ellipsis` when cut. */
export function truncateToWidth(s, width, ellipsis = "…") {
  s = String(s);
  if (visibleWidth(s) <= width) return s;
  const target = Math.max(0, width - visibleWidth(ellipsis));
  let out = "", w = 0, i = 0;
  while (i < s.length) {
    ANSI_RE.lastIndex = i;
    const m = ANSI_RE.exec(s);
    if (m && m.index === i) { out += m[0]; i += m[0].length; continue; }
    const ch = String.fromCodePoint(s.codePointAt(i));
    const cw = charWidth(ch);
    if (w + cw > target) break;
    out += ch; w += cw; i += ch.length;
  }
  return out + "\x1b[0m" + ellipsis;
}
/** Word-wrap to `width` columns (ANSI-aware for width, styling may not carry across lines). */
export function wrapText(s, width) {
  const out = [];
  for (const para of String(s).split("\n")) {
    let line = "";
    for (const word of para.split(" ")) {
      const cand = line ? line + " " + word : word;
      if (visibleWidth(cand) > width && line) { out.push(line); line = word; } else line = cand;
    }
    out.push(line);
  }
  return out;
}

// Key names: "escape", "enter", "tab", "shift+tab", "up", "ctrl+c", "a", "space"…
const ALIASES = { esc: "escape", return: "enter", del: "delete", pgup: "pageup", pgdn: "pagedown", " ": "space" };
function normKey(k) {
  k = String(k).toLowerCase();
  if (k === " " || k === "+") return k === " " ? "space" : "+";
  const parts = k.split("+").filter(Boolean);
  let last = parts.pop() ?? "";
  last = ALIASES[last] ?? last;
  return ["ctrl", "alt", "shift"].filter((m) => parts.includes(m)).concat([last]).join("+");
}
/** Whether key data from handleInput is the given key, e.g. matchesKey(data, "ctrl+k"). */
export function matchesKey(data, key) {
  return normKey(data) === normKey(key);
}
export const Key = { enter: "enter", escape: "escape", tab: "tab", up: "up", down: "down", left: "left", right: "right", backspace: "backspace", space: "space" };
const BINDINGS = {
  "tui.select.confirm": ["enter"], "tui.select.cancel": ["escape", "ctrl+c"], "tui.select.up": ["up", "ctrl+p"],
  "tui.select.down": ["down", "ctrl+n"], "tui.select.pageUp": ["pageup"], "tui.select.pageDown": ["pagedown"],
  "tui.input.submit": ["enter"], "app.tools.expand": ["ctrl+o"], "app.interrupt": ["escape"],
};
const keybindings = { matches: (data, id) => (BINDINGS[id] ?? [id]).some((k) => matchesKey(data, k)) };

// ---------------------------------------------------------------- theme

// pi's color names map onto nib's theme keys.
const COLOR_ALIASES = {
  muted: "dim", toolTitle: "accent", borderAccent: "accent", borderMuted: "border", thinking: "special", thinkingText: "special",
  mdHeading: "info", mdCode: "info", mdLink: "accent", userMessage: "accent", customMessageLabel: "accent", syntaxKeyword: "special",
  syntaxString: "success", syntaxNumber: "warning", syntaxComment: "dim", syntaxFunction: "info", toolDiffAdded: "success",
  toolDiffRemoved: "error", selected: "selected_bg",
};
const BG = { selected_bg: true };
const theme = {
  get name() { return env.theme.name; },
  get colors() { return env.theme.colors; },
  get appearance() { return env.theme.name === "paper" ? "light" : "dark"; },
  fg(color, text) {
    const k = COLOR_ALIASES[color] ?? color;
    const a = env.theme.ansi?.[k];
    return a ? `${a}${text}\x1b[39m` : String(text);
  },
  bg(color, text) {
    const k = COLOR_ALIASES[color] ?? color;
    const a = env.theme.ansi?.[k];
    return a ? `${a.replace("[3", "[4").replace("[9", "[10")}${text}\x1b[49m` : String(text);
  },
  bold: (t) => `\x1b[1m${t}\x1b[22m`,
  dim: (t) => `\x1b[2m${t}\x1b[22m`,
  italic: (t) => `\x1b[3m${t}\x1b[23m`,
  underline: (t) => `\x1b[4m${t}\x1b[24m`,
  strikethrough: (t) => `\x1b[9m${t}\x1b[29m`,
  inverse: (t) => `\x1b[7m${t}\x1b[27m`,
  style(text, o = {}) {
    let t = String(text);
    if (o.fg) t = theme.fg(o.fg, t);
    if (o.bg) t = theme.bg(o.bg, t);
    if (o.bold) t = theme.bold(t);
    if (o.italic) t = theme.italic(t);
    if (o.underline) t = theme.underline(t);
    if (o.strikethrough) t = theme.strikethrough(t);
    return t;
  },
};
void BG;

// ---------------------------------------------------------------- rendering helpers

function toLines(v, width) {
  if (v == null) return [];
  if (typeof v === "string") return v.split("\n");
  if (Array.isArray(v)) return v.map(String);
  if (typeof v.render === "function") return v.render(width).map(String);
  return [String(v)];
}
const tui = {
  get width() { return env.width; },
  get height() { return env.height; },
  get terminal() { return { columns: env.width, rows: env.height }; },
  requestRender() { rerender(); },
};
let renderQueued = false;
function rerender() {
  if (renderQueued) return;
  renderQueued = true;
  queueMicrotask(() => {
    renderQueued = false;
    for (const [id, c] of components) notify("ui.custom_update", { id, lines: c.render() });
    for (const [key, w] of widgets) if (!Array.isArray(w.content) && typeof w.content !== "string") sendWidget(key);
    if (footer && typeof footer === "object" && !Array.isArray(footer)) sendFooter();
    if (header && typeof header === "object" && !Array.isArray(header)) sendHeader();
  });
}
function instantiate(content) {
  // Widgets, footers and headers can be lines, a string, a component ({render(width)}), or
  // a factory (tui, theme, data) => component-or-lines (pi's style; use tui.width).
  if (typeof content !== "function") return content;
  const data = { getGitBranch: () => null, getExtensionStatuses: () => new Map(statuses) };
  const first = content(tui, theme, data);
  if (first && typeof first.render === "function") return first;
  return { render: (w) => toLines(content(tui, theme, data), w) };
}

/** A block of text, word-wrapped to the width (like pi-tui's Text). */
export class Text {
  constructor(text = "", paddingX = 0, paddingY = 0) { this.text = text; this.px = paddingX; this.py = paddingY; }
  setText(t) { this.text = t; }
  invalidate() {}
  render(width) {
    const pad = " ".repeat(this.px);
    const body = wrapText(this.text, Math.max(1, width - 2 * this.px)).map((l) => pad + l);
    const blank = Array(this.py).fill("");
    return [...blank, ...body, ...blank];
  }
}
const statuses = new Map();
function sendWidget(key) {
  const w = widgets.get(key);
  if (!w) return notify("ui.set_widget", { key, lines: null });
  notify("ui.set_widget", { key, lines: toLines(w.content, env.width), placement: w.placement });
}
function sendFooter() { notify("ui.set_footer", { lines: footer == null ? null : toLines(footer, env.width) }); }
function sendHeader() { notify("ui.set_header", { lines: header == null ? null : toLines(header, env.width) }); }

// ---------------------------------------------------------------- ctx.ui

const ms = (o) => (o && o.timeout ? o.timeout : undefined);
const ui = {
  get theme() { return theme; },
  async select(title, options, opts = {}) {
    const items = options.map((o) => (typeof o === "string" ? { label: o, value: o } : { label: o.label ?? String(o.value), value: o.value ?? o.label, description: o.description }));
    const r = await request("ui.select", { title, options: items, timeout_ms: ms(opts) });
    return r == null ? undefined : r;
  },
  async confirm(title, message, opts = {}) {
    return !!(await request("ui.confirm", { title, message: message ?? "", timeout_ms: ms(opts) }));
  },
  async input(title, placeholder, opts = {}) {
    const r = await request("ui.input", { title, placeholder: placeholder ?? "", timeout_ms: ms(opts), secret: !!opts.secret });
    return r == null ? undefined : r;
  },
  async editor(title, text) {
    const r = await request("ui.editor", { title, text: text ?? "" });
    return r == null ? undefined : r;
  },
  notify(message, level = "info") { notify("ui.notify", { message: String(message), level }); },
  setStatus(key, text) {
    if (text == null) statuses.delete(key); else statuses.set(key, text);
    notify("ui.set_status", { key, text: text ?? null });
  },
  setWorkingMessage(message) { notify("ui.set_working_message", { message: message ?? null }); },
  setWorkingVisible(visible) { notify("ui.set_working_visible", { visible: !!visible }); },
  setWorkingIndicator(o) { notify("ui.set_working_indicator", o ? { frames: o.frames ?? null, interval_ms: o.intervalMs ?? 90 } : { frames: null }); },
  setHiddenThinkingLabel(label) { notify("ui.set_hidden_thinking_label", { label: label ?? null }); },
  setWidget(key, content, opts = {}) {
    if (content == null) { widgets.delete(key); return sendWidget(key); }
    widgets.set(key, { content: instantiate(content), placement: opts.placement ?? "aboveEditor" });
    sendWidget(key);
  },
  setFooter(content) { footer = content == null ? null : instantiate(content); sendFooter(); },
  setHeader(content) { header = content == null ? null : instantiate(content); sendHeader(); },
  setTitle(title) { notify("ui.set_title", { title }); },
  setEditorText(text, cursor) { notify("ui.set_editor_text", { text, cursor }); },
  async getEditorText() { return (await request("ui.get_editor_text")) ?? ""; },
  pasteToEditor(text) { notify("ui.paste_to_editor", { text }); },
  async getToolsExpanded() { return !!(await request("ui.get_tools_expanded")); },
  setToolsExpanded(expanded) { notify("ui.set_tools_expanded", { expanded: !!expanded }); },
  async getAllThemes() { return ((await request("ui.list_themes")) ?? []).map((name) => ({ name })); },
  async setTheme(t) {
    try { await request("ui.set_theme", { name: typeof t === "string" ? t : t?.name }); return { success: true }; }
    catch (e) { return { success: false, error: String(e.message ?? e) }; }
  },
  async getTheme() { return request("ui.get_theme"); },
  onTerminalInput(handler) {
    inputListeners.add(handler);
    if (inputListeners.size === 1) request("listen_input", { on: true });
    return () => { inputListeners.delete(handler); if (!inputListeners.size) request("listen_input", { on: false }); };
  },
  addAutocompleteProvider(p) {
    const fallback = { getSuggestions: async () => null, applyCompletion: (l, ln, c, item) => ({ lines: l, cursorLine: ln, cursorCol: c, item }) };
    const provider = typeof p === "function" ? p(fallback) : p;
    autocomplete.push(provider);
    const triggers = [...new Set(autocomplete.flatMap((a) => a.triggerCharacters ?? []))];
    request("add_autocomplete", { triggers });
  },
  /** Show a component until it calls done(value); resolves to that value. */
  custom(factory, opts = {}) {
    const id = `c${nextId++}`;
    return new Promise((resolve) => {
      let finished = false;
      const done = (value) => {
        if (finished) return;
        finished = true;
        components.delete(id);
        notify("ui.custom_done", { id, value: value === undefined ? null : value });
      };
      Promise.resolve(factory(tui, theme, keybindings, done)).then((component) => {
        if (finished) return;
        const entry = { component, render: () => toLines(component, opts.overlay ? overlayWidth(opts) : env.width) };
        components.set(id, entry);
        const o = opts.overlayOptions ?? {};
        request("ui.custom", {
          id, lines: entry.render(), overlay: !!opts.overlay, anchor: o.anchor ?? "center",
          width: o.width ?? null, max_height: o.maxHeight ?? null, margin: o.margin ?? 1,
        }).then((v) => { components.delete(id); resolve(v === null ? undefined : v); }, () => { components.delete(id); resolve(undefined); });
        opts.onHandle?.({ focus() {}, unfocus() {}, setHidden() {}, isHidden: () => false, isFocused: () => true, getBounds: () => null });
      });
    });
  },
};
function overlayWidth(opts) {
  const w = opts.overlayOptions?.width;
  if (typeof w === "number") return Math.min(w, env.width - 2);
  if (typeof w === "string" && w.endsWith("%")) return Math.floor((env.width - 2) * parseFloat(w) / 100);
  return Math.min(env.width - 4, 80);
}

// ---------------------------------------------------------------- ctx

function makeCtx(signal) {
  return {
    ui,
    get cwd() { return env.cwd; },
    get hasUI() { return env.hasUI; },
    get mode() { return env.mode; },
    signal,
    get model() { return env.state.model; },
    get thinkingLevel() { return env.state.thinking_level; },
    isIdle: () => request("is_idle"),
    abort: () => request("abort"),
    getContextUsage: () => request("get_context_usage"),
    getSystemPrompt: () => request("get_system_prompt"),
    getState: () => request("get_state"),
    compact: (o = {}) => request("compact", { instructions: o.customInstructions ?? o.instructions ?? "" }),
    newSession: () => request("new_session"),
    reload: () => request("reload"),
    async waitForIdle() { while (!(await request("is_idle"))) await new Promise((r) => setTimeout(r, 100)); },
    shutdown: () => process.exit(0),
  };
}

// ---------------------------------------------------------------- the API

const nib = {
  /** Subscribe to an agent event. Handlers for input, tool_call, tool_result,
   *  before_agent_start, user_bash and session_before_compact can return a result. */
  on(event, handler) {
    if (!handlers.has(event)) { handlers.set(event, []); request("subscribe", { events: [event] }); }
    handlers.get(event).push(handler);
  },
  registerCommand(name, opts) {
    commands.set(name.replace(/^\//, ""), opts);
    request("register_command", { name, description: opts.description ?? "" });
  },
  registerTool(def) {
    tools.set(def.name, def);
    request("register_tool", {
      name: def.name, description: def.description ?? def.label ?? "", parameters: def.parameters ?? { type: "object", properties: {} },
      readonly: !!def.readonly, prompt_snippet: def.promptSnippet ?? "",
    });
  },
  unregisterTool(name) { tools.delete(name); request("unregister_tool", { name }); },
  registerShortcut(key, opts) {
    shortcuts.set(normKey(key), opts);
    request("register_shortcut", { key, description: opts.description ?? "" });
  },
  /** Render calls/results of any tool (built-in ones too): { renderCall(input, theme), renderResult(result, opts, theme) }. */
  registerToolRenderer(toolName, r) {
    toolRenderers.set(toolName, r);
    if (r.renderCall) nib.on("tool_call", () => undefined);
    if (r.renderResult) nib.on("tool_result", () => undefined);
  },
  registerMessageRenderer(customType, renderer) { messageRenderers.set(customType, renderer); },
  registerEntryRenderer(customType, renderer) { entryRenderers.set(customType, renderer); },
  sendUserMessage(text, opts = {}) {
    if (Array.isArray(text)) text = text.filter((b) => b.type === "text").map((b) => b.text).join("\n");
    return request("send_user_message", { text, deliver_as: opts.deliverAs ?? "followUp" });
  },
  sendMessage(message, opts = {}) {
    const r = messageRenderers.get(message.customType);
    let display = null;
    if (message.display !== false) {
      display = r ? toLines(r(message, { expanded: false, outputPad: 0, keyHint: () => "" }, theme), env.width) : null;
    }
    return request("send_message", {
      content: typeof message.content === "string" ? message.content : JSON.stringify(message.content),
      display: display ?? (message.display === false ? [] : null), deliver_as: opts.deliverAs ?? "followUp", trigger_turn: !!opts.triggerTurn,
    });
  },
  appendEntry(customType, data) {
    const r = entryRenderers.get(customType);
    const lines = r ? toLines(r({ customType, data }, { expanded: false }, theme), env.width) : [JSON.stringify(data)];
    notify("ui.append_entry", { lines });
  },
  setModel: (model) => request("set_model", { model: typeof model === "string" ? model : `${model.provider}:${model.id}` }),
  getThinkingLevel: () => request("get_thinking_level"),
  setThinkingLevel: (level) => request("set_thinking_level", { level }),
  getActiveTools: () => request("get_active_tools"),
  getAllTools: () => request("get_all_tools"),
  setActiveTools: (names) => request("set_active_tools", { tools: names }),
  setSessionName: (name) => request("set_session_name", { name }),
  getCommands: () => request("get_commands"),
  /** Run a program (not through a shell). */
  exec(cmd, args = [], opts = {}) {
    return new Promise((resolve) => execFile(cmd, args, { cwd: opts.cwd ?? env.cwd, timeout: opts.timeout, maxBuffer: 16 << 20 },
      (err, stdout, stderr) => resolve({ stdout, stderr, code: err ? (typeof err.code === "number" ? err.code : 1) : 0, killed: !!err?.killed })));
  },
  /** Called once nib has started this extension (ctx available). */
  onInit(fn) { initHooks.push(fn); },
  log(...a) { notify("log", { text: format(...a) }); },
  get theme() { return theme; },
  get ui() { return ui; },
};

// ---------------------------------------------------------------- incoming messages

function textOf(content) {
  if (content == null) return "";
  if (typeof content === "string") return content;
  if (Array.isArray(content)) return content.map((b) => (typeof b === "string" ? b : b.text ?? "")).join("\n");
  return JSON.stringify(content);
}

async function handle(msg) {
  const { id, method, params = {} } = msg;
  const reply = (result) => id != null && write({ id, result: result === undefined ? null : result });
  const fail = (e) => id != null && write({ id, error: { message: String(e?.stack ?? e?.message ?? e) } });
  const ac = new AbortController();
  if (id != null) cancels.set(id, ac);
  try {
    switch (method) {
      case "initialize": {
        Object.assign(env, { width: params.width, height: params.height, theme: params.theme, hasUI: params.has_ui, mode: params.mode, cwd: params.cwd, state: params.state ?? {} });
        for (const f of initHooks) await f(makeCtx());
        return reply({ ok: true });
      }
      case "event": {
        const list = handlers.get(params.type) ?? [];
        let result;
        const ctx = makeCtx(ac.signal);
        for (const h of list) {
          const r = await h(params, ctx);
          if (r !== undefined && r !== null) {
            result = { ...(result ?? {}), ...r };
            if (params.type === "tool_call" && r.block) break;
            if (params.type === "input" && r.action === "handled") break;
            if (params.type === "input" && r.action === "transform") params.text = r.text;
            if (params.type === "tool_call" && r.input) params.input = r.input;
          }
        }
        // tool renderers
        const tr = toolRenderers.get(params.tool_name);
        if (tr && params.type === "tool_call" && tr.renderCall && !result?.block) {
          result = { ...(result ?? {}), display: toLines(tr.renderCall(params.input, theme), env.width) };
        }
        if (tr && params.type === "tool_result" && tr.renderResult) {
          const res = { content: [{ type: "text", text: params.content }], isError: params.is_error };
          result = { ...(result ?? {}), display: toLines(tr.renderResult(res, { expanded: false, isPartial: false }, theme), env.width) };
        }
        return reply(result ?? null);
      }
      case "command": {
        const c = commands.get(params.name);
        if (!c) throw new Error(`no command ${params.name}`);
        await c.handler(params.args ?? "", makeCtx(ac.signal));
        return reply(null);
      }
      case "tool": {
        const t = tools.get(params.name);
        if (!t) throw new Error(`no tool ${params.name}`);
        const onUpdate = (u) => notify("tool_update", { call_id: params.call_id, text: textOf(u?.content ?? u) });
        let res, isError = false;
        try {
          res = await t.execute(params.call_id, params.input ?? {}, ac.signal, onUpdate, makeCtx(ac.signal));
        } catch (e) {
          res = { content: [{ type: "text", text: String(e?.message ?? e) }] };
          isError = true;
        }
        const out = { content: textOf(res?.content ?? res), is_error: isError || !!res?.isError };
        const display = {};
        if (t.renderCall) display.call = toLines(t.renderCall(params.input ?? {}, theme), env.width);
        if (t.renderResult) display.result = toLines(t.renderResult(res ?? {}, { expanded: false, isPartial: false }, theme), env.width);
        if (Object.keys(display).length) out.display = display;
        return reply(out);
      }
      case "shortcut": {
        const s = shortcuts.get(normKey(params.key));
        if (s) await s.handler(makeCtx());
        return reply(null);
      }
      case "terminal_input": {
        for (const h of inputListeners) {
          const r = await h(params.text || params.key, params.key);
          if (r?.consume) return reply({ consume: true, data: r.data });
        }
        return reply({ consume: false });
      }
      case "autocomplete": {
        const text = params.text ?? "";
        const before = text.slice(0, params.cursor ?? text.length);
        const lines = before.split("\n");
        const allLines = text.split("\n");
        for (const p of autocomplete) {
          const r = await p.getSuggestions(allLines, lines.length - 1, lines[lines.length - 1].length, {});
          if (r && r.items?.length) return reply({ prefix: r.prefix ?? "", items: r.items.map((i) => ({ value: i.value, label: i.label ?? i.value, description: i.description ?? "" })) });
        }
        return reply(null);
      }
      case "component_input": {
        const c = components.get(params.id);
        if (c) {
          const data = params.text && !/^(ctrl|alt)\+/.test(params.key) ? params.text : params.key;
          await c.component.handleInput?.(data);
          c.component.invalidate?.();
          if (components.has(params.id)) notify("ui.custom_update", { id: params.id, lines: c.render() });
        }
        return;
      }
      case "resize":
        env.width = params.width; env.height = params.height;
        for (const c of components.values()) c.component.invalidate?.();
        return rerender();
      case "theme":
        env.theme = params;
        for (const c of components.values()) c.component.invalidate?.();
        return rerender();
      case "cancel":
        cancels.get(params.id)?.abort();
        return;
      default:
        if (id != null) throw new Error(`unknown method ${method}`);
    }
  } catch (e) {
    if (id != null) fail(e); else process.stderr.write(String(e?.stack ?? e) + "\n");
  } finally {
    if (id != null) cancels.delete(id);
  }
}

createInterface({ input: process.stdin }).on("line", (line) => {
  if (!line.trim()) return;
  let msg;
  try { msg = JSON.parse(line); } catch { return; }
  if (msg.method === undefined && msg.id != null) {
    const p = pending.get(msg.id);
    if (!p) return;
    pending.delete(msg.id);
    if (msg.error) p.reject(new Error(msg.error.message ?? String(msg.error))); else p.resolve(msg.result);
    return;
  }
  handle(msg);
}).on("close", () => process.exit(0));

process.on("unhandledRejection", (e) => process.stderr.write(`unhandled: ${e?.stack ?? e}\n`));

export { nib, theme, ui, tui };
export default nib;
