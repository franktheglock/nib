//! The agent: conversation state, the tool loop, permissions and slash commands.
//! It never draws anything itself; it emits `Ev`s that the TUI (or the plain
//! printer used by `--print`) renders.

use crate::config::{self, Config, Kind, Provider};
use crate::pricing::{self, Priced};
use std::sync::Mutex;
use crate::llm::{self, LlmErr, Req, Sink, Stop, Turn, Usage};
use crate::session::{self, Session};
use crate::term::{self, Md, Spinner};
use crate::tools;
use crate::{ext, web};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::Instant;

pub const COMMANDS: &[(&str, &str)] = &[
    ("/model", "switch model (opens a picker; or /model provider:model)"),
    ("/connect", "connect a llama.cpp / Ollama / OpenAI-compatible server: /connect host:port"),
    ("/login", "add an API key for a provider"),
    ("/logout", "forget a stored API key"),
    ("/effort", "reasoning effort: low | medium | high | xhigh | max"),
    ("/autocompact", "compact the context automatically at N% full: /autocompact 70 | off"),
    ("/mode", "permissions: ask | edits | yolo (shift+tab cycles)"),
    ("/compact", "summarize the conversation to free context: /compact [focus]"),
    ("/clear", "start a new conversation"),
    ("/new", "start a new conversation (same as /clear)"),
    ("/resume", "resume an earlier conversation in this directory"),
    ("/cost", "token usage, cost and where prices come from"),
    ("/power", "local models: GPU watts and electricity $/kWh, so cost counts power"),
    ("/search", "web search provider for web_search: brave, tinyfish, tavily, exa, … or off"),
    ("/extensions", "list your tools, commands, hooks and skills (and any problems)"),
    ("/reload", "reload extensions now (they also reload automatically when files change)"),
    ("/trust", "allow this project's .nib/ extensions to load and run"),
    ("/thinking", "show/hide reasoning summaries"),
    ("/init", "create or improve AGENTS.md for this project"),
    ("/help", "commands and keys"),
    ("/exit", "quit"),
];

// ---------------------------------------------------------------- events

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Level {
    Dim,
    Info,
    Warn,
    Error,
}

#[derive(Clone, Default, Debug)]
pub struct Status {
    pub spec: String,
    pub ctx: u64,
    pub window: u64,
    pub cost: f64,
    /// Shown instead of the cost when it's zero: "free", "cost ?".
    pub cost_note: String,
    pub key_ok: bool,
}

pub enum Ev {
    /// Streaming assistant text / reasoning summary.
    Text(String),
    Thinking(String),
    BlockEnd,
    /// Spinner label while working; None when idle.
    Busy(Option<String>),
    /// A tool call header plus an optional ANSI preview (e.g. a diff).
    Tool { header: String, preview: String },
    ToolDone { summary: String, error: bool },
    /// The last few lines of a running command's output (replaces the previous ones).
    ToolOutput(String),
    /// Slash commands defined by extensions, for completion.
    Commands(Vec<(String, String)>),
    Note(Level, String),
    /// A user message being processed (echo / replay).
    User(String),
    Status(Status),
    /// Permission request; reply with the user's answer (None = interrupted).
    Ask { always: String, reply: Sender<Option<String>> },
    /// Show a picker; selecting an item runs its command.
    Pick { title: String, items: Vec<(String, String)> },
    /// Ask for a line of input; Enter runs `prefix + text`.
    Input { title: String, secret: bool, prefix: String },
    Clear,
    TurnEnd(String),
}

pub type Emit = Box<dyn FnMut(Ev) + Send>;

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Ask = 0,
    Edits = 1,
    Yolo = 2,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Ask => "ask",
            Mode::Edits => "auto-edit",
            Mode::Yolo => "yolo",
        }
    }
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "ask" | "default" => Some(Mode::Ask),
            "edits" | "edit" | "auto-edit" | "accept-edits" => Some(Mode::Edits),
            "yolo" | "auto" | "bypass" => Some(Mode::Yolo),
            _ => None,
        }
    }
    pub fn from_u8(v: u8) -> Mode {
        match v {
            1 => Mode::Edits,
            2 => Mode::Yolo,
            _ => Mode::Ask,
        }
    }
    pub fn next(self) -> Mode {
        Mode::from_u8((self as u8 + 1) % 3)
    }
}

pub struct Agent {
    pub cfg: Config,
    pub provider: Provider,
    pub model: String,
    /// Index into EFFORTS; shared with the UI so ctrl+t works mid-turn.
    pub effort: Arc<AtomicU8>,
    /// Compact automatically when the context is this full (0.0–1.0); None = never.
    pub autocompact: Option<f64>,
    /// Shared with the UI so shift+tab works even while the agent is busy.
    pub mode: Arc<AtomicU8>,
    pub show_thinking: bool,
    pub cwd: PathBuf,
    pub system: String,
    /// The system prompt without the extensions section.
    pub base_system: String,
    pub tools: Vec<Value>,
    pub ext: crate::ext::Ext,
    /// What the user submits (from the TUI). Read between steps of a turn too, so
    /// messages typed while the agent works reach the model at its next request.
    pub inbox: Option<mpsc::Receiver<String>>,
    /// Commands that arrived mid-turn, run once the turn ends.
    pub deferred: std::collections::VecDeque<String>,
    pub session: Session,
    pub last_usage: Usage,
    pub allow: Vec<String>,
    pub pending: Vec<String>,
    pub emit: Emit,
    pub model_ctx: Option<u64>,
    pub ctx_cache: Vec<(String, u64)>,
    /// How the current model is billed, looked up in the background: (spec, price).
    pub price: Arc<Mutex<Option<(String, Priced)>>>,
    /// Requests whose cost couldn't be worked out.
    pub unpriced: u32,
}

/// Adapts streaming callbacks from the backends into events.
struct SinkTo<'a> {
    emit: &'a mut Emit,
    show_thinking: bool,
    quiet: bool,
}

impl Sink for SinkTo<'_> {
    fn text(&mut self, s: &str) {
        if !self.quiet {
            (self.emit)(Ev::Text(s.to_string()));
        }
    }
    fn thinking(&mut self, s: &str) {
        if !self.quiet && self.show_thinking {
            (self.emit)(Ev::Thinking(s.to_string()));
        }
    }
    fn block_end(&mut self) {
        (self.emit)(Ev::BlockEnd);
        (self.emit)(Ev::Busy(Some("working".into())));
    }
    fn status(&mut self, label: &str) {
        (self.emit)(Ev::BlockEnd);
        (self.emit)(Ev::Busy(Some(label.to_string())));
    }
    fn notice(&mut self, s: &str) {
        (self.emit)(Ev::Note(Level::Dim, s.to_string()));
    }
    fn server_tool(&mut self, name: &str, input: &Value) {
        if self.quiet {
            return;
        }
        let arg = input["query"].as_str().or(input["url"].as_str()).map(String::from).unwrap_or_else(|| input.to_string());
        (self.emit)(Ev::Tool { header: format!("{name}({})", term::clip(&arg, 80)), preview: String::new() });
        (self.emit)(Ev::Busy(Some(name.to_string())));
    }
}

// ---------------------------------------------------------------- helpers

fn push_user(messages: &mut Vec<Value>, blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut() {
        if last["role"] == "user" {
            if let Value::String(s) = &last["content"] {
                last["content"] = json!([{"type": "text", "text": s}]);
            }
            last["content"].as_array_mut().unwrap().extend(blocks);
            return;
        }
    }
    messages.push(json!({"role": "user", "content": blocks}));
}

fn text_block(t: &str) -> Value {
    json!({"type": "text", "text": t})
}


/// Hard cap on the conversation kept in memory (≈2M tokens), whatever the model's window.
const MAX_HISTORY_BYTES: usize = 8_000_000;

/// Text size of a conversation, a cheap proxy for its token count and memory.
fn history_bytes(v: &[Value]) -> usize {
    fn walk(v: &Value) -> usize {
        match v {
            Value::String(s) => s.len(),
            Value::Array(a) => a.iter().map(walk).sum(),
            Value::Object(o) => o.iter().map(|(k, v)| k.len() + walk(v)).sum(),
            _ => 8,
        }
    }
    v.iter().map(walk).sum()
}

pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

pub fn effort_index(e: &str) -> u8 {
    EFFORTS.iter().position(|x| *x == e).unwrap_or(2) as u8
}

pub fn fmt_cost(c: f64) -> String {
    if c < 0.01 { format!("${c:.4}") } else { format!("${c:.3}") }
}

pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

enum Decision {
    Allow,
    Deny(Option<String>),
}

const COMPACT_PROMPT: &str = "Your context window is being reset. Write a summary of this conversation that lets you continue the work seamlessly in a fresh context. Include: the user's goals and requests (quote exact wording where it matters), key decisions and constraints, every file created or modified and its current state, important commands and their results, errors hit and how they were resolved, and precisely what remains to be done next. Do not call any tools; reply with the summary only.";

const HELP_KEYS: &str = "Keys: enter send · shift+enter / alt+enter / ctrl+j newline · esc interrupt · shift+tab permission mode · ctrl+t thinking effort
      ↑/↓ history · pgup/pgdn or mouse wheel scroll · tab complete · ctrl+c clear/quit · ctrl+d quit
      drag to select and copy · ctrl+o (or click) expand folded tool calls · ctrl+l redraw
Input: @path attaches a file · !cmd runs a shell command (output goes to the agent with your next message)
       messages typed while the agent works reach it at its next step (after the current tool call)";

impl Agent {
    fn send(&mut self, ev: Ev) {
        (self.emit)(ev)
    }

    fn note(&mut self, level: Level, s: impl Into<String>) {
        self.send(Ev::Note(level, s.into()));
    }

    pub fn mode(&self) -> Mode {
        Mode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    fn set_mode(&self, m: Mode) {
        self.mode.store(m as u8, Ordering::Relaxed);
    }

    pub fn spec(&self) -> String {
        format!("{}:{}", self.provider.name, self.model)
    }

    pub fn window(&self) -> u64 {
        self.cfg.context_window.or(self.model_ctx).unwrap_or_else(|| config::context_window(self.provider.kind, &self.model))
    }

    pub fn status(&self) -> Status {
        Status {
            spec: self.spec(),
            ctx: self.last_usage.context(),
            window: self.window(),
            cost: self.session.cost,
            cost_note: match self.price.lock().unwrap().as_ref() {
                Some((s, Priced::Free)) if *s == self.spec() => "free".into(),
                Some((s, Priced::Unknown(_))) if *s == self.spec() => "cost ?".into(),
                _ => String::new(),
            },
            key_ok: self.provider.usable(),
        }
    }

    pub fn emit_status(&mut self) {
        let s = self.status();
        self.send(Ev::Status(s));
    }

    /// One LLM call. Temporarily moves the emitter into the stream sink.
    fn call(&mut self, msgs: Option<&[Value]>, no_tools: bool, quiet: bool) -> Result<Turn, LlmErr> {
        let mut emit: Emit = std::mem::replace(&mut self.emit, Box::new(|_| {}));
        let res = {
            let messages = msgs.unwrap_or(&self.session.messages);
            let req = Req {
                provider: &self.provider,
                model: &self.model,
                system: &self.system,
                messages,
                tools: &self.tools,
                effort: Some(self.effort()),
                max_tokens: self.cfg.max_tokens,
                web: self.cfg.web_tools && !self.client_web(),
                no_tools,
            };
            let mut sink = SinkTo { emit: &mut emit, show_thinking: self.show_thinking, quiet };
            llm::send(&req, &mut sink)
        };
        self.emit = emit;
        res
    }

    /// First screen of the TUI.
    pub fn welcome(&mut self) {
        self.refresh_ctx();
        let home = config::home().display().to_string();
        let cwd = self.cwd.display().to_string();
        let cwd = cwd.strip_prefix(&home).map(|r| format!("~{r}")).unwrap_or(cwd);
        self.note(Level::Info, format!("nib v{} · {cwd}", env!("CARGO_PKG_VERSION")));
        self.note(Level::Dim, "Type a message to start. / for commands · /model to switch models · /help for keys");
        if !self.provider.usable() {
            self.note(
                Level::Warn,
                format!("No API key for {}. Use /login to add one, or /connect to use a llama.cpp server.", self.provider.name),
            );
        }
        let cmds = self.ext.commands.iter().map(|c| (format!("/{}", c.name), c.description.clone())).collect();
        self.send(Ev::Commands(cmds));
        for p in self.ext.problems.clone() {
            self.note(Level::Warn, format!("extension skipped: {p}"));
        }
        if let Some((dir, false)) = self.ext.project.clone() {
            let has = ext::KINDS.iter().any(|k| std::fs::read_dir(dir.join(k)).is_ok_and(|mut d| d.next().is_some()));
            if has {
                self.note(Level::Warn, format!("This project has extensions in {} that run code. They stay off until you trust them (/trust).", dir.display()));
                self.trust_picker();
            }
        }
        self.emit_status();
    }

    /// Entry point for everything the user submits.
    pub fn handle(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        self.reload_ext(false, false);
        if line.starts_with('/') {
            self.command(line);
        } else if let Some(cmd) = line.strip_prefix('!') {
            self.shell(cmd.trim());
        } else {
            self.send(Ev::User(line.to_string()));
            let text = self.expand_mentions(line);
            self.turn(&text);
        }
        self.send(Ev::Busy(None));
        self.emit_status();
    }

    /// The next line to handle: deferred commands first, then whatever the user sends.
    pub fn next_input(&mut self) -> Option<String> {
        if let Some(l) = self.deferred.pop_front() {
            return Some(l);
        }
        self.inbox.as_ref()?.recv().ok()
    }

    /// Messages the user typed while the agent was working join the conversation right
    /// after the latest tool results, so the model sees them on its next request.
    /// Commands (/…, !…) wait until the turn is over.
    fn take_followups(&mut self) {
        let Some(rx) = &self.inbox else { return };
        let mut msgs = vec![];
        while let Ok(l) = rx.try_recv() {
            let t = l.trim();
            if t.is_empty() {
                continue;
            }
            if t.starts_with('/') || t.starts_with('!') || !self.deferred.is_empty() {
                self.deferred.push_back(l);
            } else {
                msgs.push(t.to_string());
            }
        }
        for m in msgs {
            self.send(Ev::User(m.clone()));
            let text = self.expand_mentions(&m);
            push_user(
                &mut self.session.messages,
                vec![text_block(&format!("[The user sent this while you were working. Take it into account from here on.]\n{text}"))],
            );
        }
    }

    fn account(&mut self, turn_model: &str, u: &Usage) {
        self.charge(turn_model, u);
        self.last_usage = *u;
    }

    /// Tokens in the conversation: what the server last reported, or an estimate
    /// (~4 bytes a token) when it hasn't reported or tool results have been added since.
    fn used_tokens(&self) -> u64 {
        self.last_usage.context().max(history_bytes(&self.session.messages) as u64 / 4)
    }

    /// Compact at the /autocompact threshold, or (always, as a memory guard) when the
    /// history alone passes MAX_HISTORY_BYTES.
    fn needs_compact(&self) -> bool {
        let full = self.autocompact.is_some_and(|f| self.used_tokens() as f64 > self.window() as f64 * f);
        full || history_bytes(&self.session.messages) > MAX_HISTORY_BYTES
    }

    pub fn effort(&self) -> &'static str {
        EFFORTS[(self.effort.load(Ordering::Relaxed) as usize).min(EFFORTS.len() - 1)]
    }

    fn set_autocompact(&mut self, arg: &str) {
        let cur = match self.autocompact {
            Some(f) => format!("{:.0}%", f * 100.0),
            None => "off".into(),
        };
        let value = match arg.trim_end_matches('%') {
            "" => {
                let items = ["50", "60", "70", "80", "90", "95", "off"]
                    .iter()
                    .map(|v| {
                        let label = if *v == "off" { "off  (only /compact by hand)".to_string() } else { format!("{v}% full") };
                        let on = (*v == "off" && self.autocompact.is_none()) || self.autocompact.is_some_and(|f| format!("{:.0}", f * 100.0) == *v);
                        (format!("{} {label}", if on { "●" } else { " " }), format!("/autocompact {v}"))
                    })
                    .collect();
                self.send(Ev::Pick { title: format!("Auto-compact when the context is… (now {cur})"), items });
                return;
            }
            "off" | "never" | "0" => None,
            n => match n.parse::<f64>().ok().filter(|p| *p >= 10.0 && *p <= 99.0) {
                Some(p) => Some(p / 100.0),
                None => {
                    self.note(Level::Error, "use a percentage between 10 and 99, or off");
                    return;
                }
            },
        };
        self.autocompact = value;
        let _ = config::edit_config(|c| {
            c.insert("autocompact".into(), value.map(|f| json!((f * 100.0).round() as u64)).unwrap_or(json!(false)));
        });
        match value {
            Some(f) => {
                let at = (self.window() as f64 * f) as u64;
                self.note(Level::Info, format!("Auto-compact at {:.0}% full (~{} tokens of {}).", f * 100.0, fmt_tokens(at), fmt_tokens(self.window())));
            }
            None => self.note(Level::Info, "Auto-compact off. Use /compact when you want it."),
        }
    }

    /// Start working out how the current model is billed (network, so off-thread).
    pub fn refresh_price(&mut self) {
        let spec = self.spec();
        if self.price.lock().unwrap().as_ref().is_some_and(|(s, _)| *s == spec) {
            return;
        }
        *self.price.lock().unwrap() = None;
        let (p, m, kwh, slot) = (self.provider.clone(), self.model.clone(), self.cfg.usd_per_kwh, self.price.clone());
        std::thread::spawn(move || {
            let priced = pricing::lookup(&p, &m, kwh);
            *slot.lock().unwrap() = Some((spec, priced));
        });
    }

    /// The current model's pricing, waiting briefly if the lookup is still running.
    fn priced(&self) -> Priced {
        let spec = self.spec();
        let t0 = Instant::now();
        loop {
            if let Some((s, p)) = self.price.lock().unwrap().as_ref() {
                if *s == spec {
                    return p.clone();
                }
            }
            if t0.elapsed().as_secs() >= 10 {
                return Priced::Unknown("price lookup timed out".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Add one request's cost to the session.
    fn charge(&mut self, turn_model: &str, u: &Usage) {
        // A server-side fallback can answer with a different Claude model.
        let priced = match pricing::anthropic(turn_model) {
            Some(rates) if self.provider.kind == Kind::Anthropic && turn_model != self.model => {
                Priced::Rates { rates, source: String::new() }
            }
            _ => self.priced(),
        };
        match priced.cost(u) {
            Some(c) => self.session.cost += c,
            None => self.unpriced += 1,
        }
    }

    /// Run one user turn to completion.
    pub fn turn(&mut self, user_text: &str) {
        let t0 = Instant::now();
        crate::INTERRUPT.store(false, Ordering::Relaxed);
        if self.needs_compact() {
            self.note(Level::Dim, "Context is nearly full; compacting first…");
            self.compact("");
        }
        let mut blocks: Vec<Value> = self.pending.drain(..).map(|p| text_block(&p)).collect();
        blocks.push(text_block(user_text));
        push_user(&mut self.session.messages, blocks);
        self.session.save();
        let mut calls = 0;
        let mut empty_retries = 0;
        let mut hook_rounds = 0;
        loop {
            self.reload_ext(false, false);
            self.send(Ev::Busy(Some("thinking".into())));
            let res = self.call(None, false, false);
            self.send(Ev::BlockEnd);
            let turn = match res {
                Err(LlmErr::Interrupted) => {
                    self.note(Level::Warn, "⏹ Interrupted. What should I do instead?");
                    push_user(&mut self.session.messages, vec![text_block("[The user interrupted your previous response before it finished.]")]);
                    break;
                }
                Err(LlmErr::Fatal(m)) => {
                    let hint = if m.contains("API key") || m.contains("401") { "  (use /login to add a key)" } else { "" };
                    self.note(Level::Error, format!("{m}{hint}"));
                    break;
                }
                Ok(t) => t,
            };
            self.account(&turn.model, &turn.usage);
            if let Stop::Refusal(why) = &turn.stop {
                self.note(Level::Warn, format!("The model declined this request ({why}). Try rephrasing, or switch models with /model."));
                break;
            }
            let tool_uses: Vec<Value> = turn.content.iter().filter(|b| b["type"] == "tool_use").cloned().collect();
            if turn.content.is_empty() {
                if turn.stop == Stop::PauseTurn && empty_retries < 3 {
                    empty_retries += 1;
                    continue;
                }
                break;
            }
            self.session.messages.push(json!({"role": "assistant", "content": turn.content}));
            match turn.stop {
                Stop::PauseTurn => continue,
                Stop::MaxTokens if tool_uses.is_empty() => {
                    self.note(Level::Warn, "(response hit the max_tokens limit)");
                    break;
                }
                _ => {}
            }
            if tool_uses.is_empty() {
                if hook_rounds < 3 && !crate::INTERRUPT.load(Ordering::Relaxed) {
                    let text: String = turn.content.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
                    if let Some(msg) = self.turn_end_hooks(&text) {
                        hook_rounds += 1;
                        push_user(&mut self.session.messages, vec![text_block(&msg)]);
                        continue;
                    }
                }
                break;
            }
            calls += tool_uses.len();
            let truncated = turn.stop == Stop::MaxTokens;
            let (results, stop) = self.run_tools(&tool_uses, &turn.invalid, truncated);
            self.session.messages.push(json!({"role": "user", "content": results}));
            if !stop {
                self.take_followups();
            }
            self.session.save();
            if stop {
                break;
            }
            // long tool loops can fill the window within a single turn
            if self.needs_compact() {
                self.note(Level::Dim, "Context is nearly full; compacting before continuing…");
                self.compact("the task in progress and its exact next step");
                if self.session.messages.len() == 1 {
                    push_user(&mut self.session.messages, vec![text_block("[Context was compacted mid-task. Continue where you left off.]")]);
                } else {
                    break; // compaction failed; stop rather than overflow
                }
            }
        }
        self.session.save();
        let ctx = self.last_usage.context();
        let mut parts = vec![self.model.clone()];
        if calls > 0 {
            parts.push(format!("{calls} tool call{}", if calls == 1 { "" } else { "s" }));
        }
        parts.push(format!("{:.1}s", t0.elapsed().as_secs_f32()));
        parts.push(format!("ctx {} ({:.0}%)", fmt_tokens(ctx), ctx as f64 * 100.0 / self.window() as f64));
        if self.session.cost > 0.0 {
            parts.push(fmt_cost(self.session.cost));
        }
        self.send(Ev::TurnEnd(parts.join(" · ")));
    }

    fn run_tools(&mut self, uses: &[Value], invalid: &[(String, String)], truncated: bool) -> (Vec<Value>, bool) {
        let mut results = vec![];
        let mut halt: Option<String> = None;
        let mut stop_turn = false;
        for u in uses {
            let id = u["id"].as_str().unwrap_or("").to_string();
            let name = u["name"].as_str().unwrap_or("").to_string();
            let input = &u["input"];
            let mut result = |content: String, is_error: bool| {
                results.push(json!({"type": "tool_result", "tool_use_id": id, "content": content, "is_error": is_error}));
            };
            if let Some(reason) = &halt {
                result(reason.clone(), true);
                continue;
            }
            if crate::INTERRUPT.load(Ordering::Relaxed) {
                result("Interrupted by the user before this ran.".into(), true);
                stop_turn = true;
                continue;
            }
            if truncated {
                result("Your output hit max_tokens and this tool call was cut off, so it was not run. Retry with smaller steps (e.g. several small edits instead of one huge write).".into(), true);
                continue;
            }
            if let Some((_, raw)) = invalid.iter().find(|(i, _)| *i == id) {
                result(json!({ "INVALID_JSON": raw }).to_string(), true);
                continue;
            }
            let header = tools::describe(&name, input, &self.cwd);
            let preview = tools::preview(&name, input, &self.cwd);
            (self.emit)(Ev::Tool { header, preview });
            if let Some(reason) = self.before_tool_hooks(&name, input) {
                (self.emit)(Ev::ToolDone { summary: format!("blocked by hook: {}", term::clip(&reason, 200)), error: true });
                result(format!("A before_tool hook blocked this call: {reason}"), true);
                continue;
            }
            match self.permission(&name, input) {
                Decision::Allow => {}
                Decision::Deny(None) => {
                    (self.emit)(Ev::ToolDone { summary: "denied".into(), error: true });
                    result("The user denied this tool call. Stop and wait for their instructions.".into(), true);
                    halt = Some("Not run: the user denied an earlier tool call in this batch.".into());
                    stop_turn = true;
                    continue;
                }
                Decision::Deny(Some(fb)) => {
                    (self.emit)(Ev::ToolDone { summary: format!("denied: {fb}"), error: true });
                    result(format!("The user denied this tool call and said: {fb}"), true);
                    halt = Some("Not run: the user denied an earlier tool call in this batch and gave instructions.".into());
                    continue;
                }
            }
            (self.emit)(Ev::Busy(Some(if name == "bash" { "running".into() } else { name.clone() })));
            let mut out = if name == "web_search" || name == "web_fetch" {
                self.web_tool(&name, input)
            } else if self.ext.tool(&name).is_some() {
                self.ext_tool(&name, input)
            } else {
                let emit = &mut self.emit;
                tools::run(&name, input, &self.cwd, &mut |t| emit(Ev::ToolOutput(t)))
            };
            self.after_tool_hooks(&name, input, &mut out);
            let summary = if out.summary.trim().is_empty() { "(no output)".to_string() } else { out.summary.clone() };
            (self.emit)(Ev::ToolDone { summary, error: out.is_error });
            if crate::INTERRUPT.load(Ordering::Relaxed) {
                stop_turn = true;
            }
            result(out.content, out.is_error);
        }
        if stop_turn && crate::INTERRUPT.load(Ordering::Relaxed) {
            self.note(Level::Warn, "⏹ Interrupted.");
        }
        (results, stop_turn)
    }

    fn permission(&mut self, name: &str, input: &Value) -> Decision {
        let path = tools::resolve(&self.cwd, tools::s(input, "path"));
        let inside = tools::inside(&self.cwd, &path);
        let needs = match (name, self.mode()) {
            (_, Mode::Yolo) => false,
            ("read_file", _) => !inside,
            ("write_file" | "edit_file", Mode::Edits) => !inside,
            ("write_file" | "edit_file", Mode::Ask) => true,
            ("bash", _) => {
                let cmd = tools::s(input, "command").trim();
                let chained = cmd.contains([';', '&', '|', '>', '<', '`', '\n']) || cmd.contains("$(");
                !(tools::is_safe_command(cmd) || (!chained && self.allow.iter().any(|a| cmd == a || cmd.starts_with(&format!("{a} ")))))
            }
            ("web_search", _) => false,
            ("web_fetch", Mode::Ask) => !self.allow.contains(&format!("fetch:{}", host(tools::s(input, "url")))),
            ("web_fetch", _) => false,
            (n, _) if self.ext.tool(n).is_some() => !(self.ext.tool(n).is_some_and(|t| t.readonly) || self.allow.contains(&format!("tool:{n}"))),
            _ => true,
        };
        if !needs {
            return Decision::Allow;
        }
        let (always, prefix) = match name {
            "bash" => {
                let w: Vec<&str> = tools::s(input, "command").split_whitespace().collect();
                let p = match w.as_slice() {
                    [a, b, ..]
                        if b.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                            && b.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
                    {
                        format!("{a} {b}")
                    }
                    [a, ..] => a.to_string(),
                    [] => String::new(),
                };
                (format!("always allow `{p}`"), Some(p))
            }
            "read_file" => ("allow".into(), None),
            "web_fetch" => {
                let h = host(tools::s(input, "url"));
                (format!("always allow {h}"), Some(format!("fetch:{h}")))
            }
            n if self.ext.tool(n).is_some() => (format!("always allow {n}"), Some(format!("tool:{n}"))),
            _ => ("allow all edits this session".into(), None),
        };
        let (tx, rx) = mpsc::channel();
        self.send(Ev::Ask { always, reply: tx });
        let answer = rx.recv().ok().flatten();
        match answer {
            None => {
                crate::INTERRUPT.store(true, Ordering::Relaxed);
                Decision::Deny(None)
            }
            Some(a) => match a.trim() {
                "" | "y" | "Y" | "yes" => Decision::Allow,
                "a" | "A" | "always" => {
                    match (name, prefix) {
                        ("bash", Some(p)) if !p.is_empty() => self.allow.push(p),
                        ("bash" | "read_file", _) => {}
                        (_, Some(p)) => self.allow.push(p),
                        _ => {
                            if self.mode() == Mode::Ask {
                                self.set_mode(Mode::Edits);
                                self.note(Level::Dim, "(switched to auto-edit mode; shift+tab to change)");
                            }
                        }
                    }
                    Decision::Allow
                }
                "n" | "N" | "no" => Decision::Deny(None),
                other => Decision::Deny(Some(other.to_string())),
            },
        }
    }

    /// Summarize the conversation and continue from the summary in a fresh context.
    pub fn compact(&mut self, focus: &str) {
        if self.session.messages.is_empty() {
            self.note(Level::Dim, "Nothing to compact.");
            return;
        }
        crate::INTERRUPT.store(false, Ordering::Relaxed);
        let mut prompt = COMPACT_PROMPT.to_string();
        if !focus.trim().is_empty() {
            prompt.push_str(&format!("\n\nPay particular attention to: {focus}"));
        }
        // Append the request to the history itself (no copy of the whole conversation)
        // and take it back off afterwards.
        let len = self.session.messages.len();
        push_user(&mut self.session.messages, vec![text_block(&prompt)]);
        self.send(Ev::Busy(Some("compacting".into())));
        let res = self.call(None, true, true);
        if self.session.messages.len() > len {
            self.session.messages.pop();
        } else if let Some(c) = self.session.messages.last_mut().and_then(|m| m["content"].as_array_mut()) {
            c.pop();
        }
        match res {
            Ok(t) => {
                self.charge(&t.model, &t.usage);
                let summary: String =
                    t.content.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
                if summary.trim().is_empty() {
                    self.note(Level::Error, "compaction returned no summary; history unchanged");
                    return;
                }
                let before = self.used_tokens();
                self.session.messages = vec![json!({"role": "user", "content": [text_block(&format!(
                    "<context-summary>\nThis session continues from an earlier conversation whose context was compacted. Summary of everything so far:\n\n{summary}\n</context-summary>"
                ))]})];
                self.last_usage = Usage { input: (summary.len() / 4) as u64, ..Default::default() };
                self.session.save();
                self.note(Level::Info, format!("✓ Compacted ({} → ~{} tokens)", fmt_tokens(before), fmt_tokens(self.last_usage.input)));
            }
            Err(LlmErr::Interrupted) => self.note(Level::Warn, "compaction interrupted; history unchanged"),
            Err(LlmErr::Fatal(m)) => self.note(Level::Error, format!("compaction failed: {m}")),
        }
    }

    // ------------------------------------------------------------ input helpers

    fn expand_mentions(&mut self, text: &str) -> String {
        let mut attachments = String::new();
        for word in text.split_whitespace() {
            let Some(p) = word.strip_prefix('@') else { continue };
            let p = p.trim_end_matches([',', '.', ')', ':', ';', '?', '!']);
            if p.is_empty() {
                continue;
            }
            let path = tools::resolve(&self.cwd, p);
            if path.is_dir() {
                let out = tools::run("read_file", &json!({ "path": p }), &self.cwd, &mut |_| {});
                attachments.push_str(&format!("\n\n<directory path=\"{p}\">\n{}\n</directory>", out.content));
            } else if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() > 256 * 1024 {
                    self.note(Level::Warn, format!("@{p} is too large to attach ({} KB); the agent can read it itself", meta.len() / 1024));
                    continue;
                }
                match std::fs::read_to_string(&path) {
                    Ok(c) => {
                        self.note(Level::Dim, format!("attached {p} ({} lines)", c.lines().count()));
                        attachments.push_str(&format!("\n\n<file path=\"{p}\">\n{c}\n</file>"));
                    }
                    Err(_) => self.note(Level::Warn, format!("@{p} is not a text file; not attached")),
                }
            }
        }
        format!("{text}{attachments}")
    }

    fn shell(&mut self, cmd: &str) {
        if cmd.is_empty() {
            return;
        }
        crate::INTERRUPT.store(false, Ordering::Relaxed);
        self.send(Ev::Tool { header: format!("$ {cmd}"), preview: String::new() });
        self.send(Ev::Busy(Some("running".into())));
        let emit = &mut self.emit;
        let res = tools::exec(cmd, 600, &self.cwd, &mut |t| emit(Ev::ToolOutput(t)));
        match res {
            Ok((out, code, _)) => {
                let lines: Vec<&str> = out.trim_end().lines().collect();
                let shown = if lines.len() > 60 {
                    format!("… {} lines above\n{}", lines.len() - 60, lines[lines.len() - 60..].join("\n"))
                } else {
                    lines.join("\n")
                };
                let mut summary = if shown.is_empty() { "(no output)".to_string() } else { shown };
                if code != Some(0) {
                    summary.push_str(&format!("\n[exit {}]", code.map(|c| c.to_string()).unwrap_or("killed".into())));
                }
                self.send(Ev::ToolDone { summary, error: code != Some(0) });
                let clipped: String = out.chars().take(20_000).collect();
                self.pending.push(format!("<user-shell-command>\n$ {cmd}\n{clipped}\n[exit {}]\n</user-shell-command>", code.unwrap_or(-1)));
                self.note(Level::Dim, "(output will be included with your next message)");
            }
            Err(e) => self.note(Level::Error, e),
        }
    }

    /// Re-render a loaded conversation.
    fn replay(&mut self) {
        self.send(Ev::Clear);
        let msgs = self.session.messages.clone();
        for m in &msgs {
            let blocks: Vec<Value> = match &m["content"] {
                Value::String(s) => vec![text_block(s)],
                Value::Array(a) => a.clone(),
                _ => vec![],
            };
            for b in blocks {
                match (m["role"].as_str().unwrap_or(""), b["type"].as_str().unwrap_or("")) {
                    ("user", "text") => {
                        let t = b["text"].as_str().unwrap_or("");
                        if t.starts_with("<context-summary>") {
                            self.note(Level::Dim, "(earlier conversation was compacted)");
                        } else if t.starts_with("<user-shell-command>") || t.starts_with('[') {
                        } else {
                            let visible = t.split("\n\n<file path=").next().unwrap_or(t);
                            self.send(Ev::User(visible.to_string()));
                        }
                    }
                    ("user", "tool_result") => {
                        let c = b["content"].as_str().unwrap_or("");
                        let first = c.lines().find(|l| !l.trim().is_empty()).unwrap_or("done");
                        let error = b["is_error"].as_bool().unwrap_or(false);
                        self.send(Ev::ToolDone { summary: term::clip(first, 100), error });
                    }
                    ("assistant", "text") => {
                        self.send(Ev::Text(b["text"].as_str().unwrap_or("").to_string()));
                        self.send(Ev::BlockEnd);
                    }
                    ("assistant", "tool_use") => {
                        let header = tools::describe(b["name"].as_str().unwrap_or(""), &b["input"], &self.cwd);
                        self.send(Ev::Tool { header, preview: String::new() });
                    }
                    _ => {}
                }
            }
        }
    }

    // ------------------------------------------------------------ models & providers

    /// Look up (or fetch) the context size of the current model.
    pub fn refresh_ctx(&mut self) {
        self.refresh_tools();
        self.refresh_price();
        let spec = self.spec();
        if let Some((_, c)) = self.ctx_cache.iter().find(|(s, _)| *s == spec) {
            self.model_ctx = Some(*c);
            return;
        }
        self.model_ctx = None;
        if self.provider.kind == Kind::OpenAi && !self.provider.custom {
            // hosted models: the real window from OpenRouter's catalog (cached daily on disk)
            if let Some(c) = pricing::context(&self.provider, &self.model) {
                self.model_ctx = Some(c);
                self.ctx_cache.push((spec, c));
            }
            return;
        }
        if self.provider.kind == Kind::OpenAi && self.provider.custom {
            if let Ok(ms) = llm::list_models(&self.provider, 4) {
                for m in ms {
                    if let Some(c) = m.ctx {
                        let s = format!("{}:{}", self.provider.name, m.id);
                        if m.id == self.model {
                            self.model_ctx = Some(c);
                        }
                        self.ctx_cache.push((s, c));
                    }
                }
            }
        }
    }

    fn switch_model(&mut self, spec: &str) {
        match self.cfg.resolve(spec, Some(&self.provider.name.clone())) {
            Ok((p, m)) => {
                self.provider = p;
                self.model = m;
                self.session.model = self.spec();
                self.refresh_ctx();
                let s = self.spec();
                let _ = config::edit_config(|c| {
                    c.insert("model".into(), json!(s));
                });
                let ctx = self.model_ctx.map(|c| format!(" · {} ctx", fmt_tokens(c))).unwrap_or_default();
                self.note(Level::Info, format!("→ {}{ctx}", self.spec()));
                if !self.provider.usable() {
                    self.note(Level::Warn, format!("No API key for {}: run /login {}", self.provider.name, self.provider.name));
                }
            }
            Err(e) => self.note(Level::Error, e),
        }
    }

    fn model_picker(&mut self, only: Option<&str>) {
        self.send(Ev::Busy(Some("fetching models".into())));
        let providers: Vec<Provider> =
            self.cfg.providers.iter().filter(|p| p.usable() && only.is_none_or(|o| o == p.name)).cloned().collect();
        let current = self.spec();
        let mut items = vec![];
        for p in providers {
            match llm::list_models(&p, 5) {
                Ok(ms) => {
                    for m in ms {
                        let spec = format!("{}:{}", p.name, m.id);
                        if let Some(c) = m.ctx {
                            self.ctx_cache.retain(|(s, _)| *s != spec);
                            self.ctx_cache.push((spec.clone(), c));
                        }
                        let mut label = format!("{} {spec}", if spec == current { "●" } else { " " });
                        if let Some(c) = m.ctx {
                            label.push_str(&format!("  · {} ctx", fmt_tokens(c)));
                        }
                        if m.loaded {
                            label.push_str("  · loaded");
                        }
                        items.push((label, format!("/model {spec}")));
                    }
                }
                Err(e) => {
                    if p.custom || only.is_some() {
                        self.note(Level::Warn, format!("{}: {}", p.name, term::clip(&e, 120)));
                    }
                }
            }
        }
        self.send(Ev::Busy(None));
        if items.is_empty() {
            self.note(Level::Warn, "No models available. Use /login to add an API key, or /connect to add a llama.cpp server.");
        } else {
            self.send(Ev::Pick { title: "Switch model (type to filter)".into(), items });
        }
    }

    fn connect(&mut self, arg: &str) {
        let mut parts = arg.split_whitespace();
        let Some(raw) = parts.next() else {
            self.send(Ev::Input {
                title: "Server address, e.g. 192.168.1.129:8084 (llama.cpp, Ollama, LM Studio, vLLM…)".into(),
                secret: false,
                prefix: "/connect ".into(),
            });
            return;
        };
        let name = parts.next().unwrap_or("llamacpp").to_string();
        let mut url = raw.trim_end_matches('/').to_string();
        if !url.contains("://") {
            url = format!("http://{url}");
        }
        if !url.ends_with("/v1") {
            url.push_str("/v1");
        }
        let probe = Provider {
            name: name.clone(),
            kind: Kind::OpenAi,
            base_url: url.clone(),
            key_env: None,
            key: self.cfg.provider(&name).and_then(|p| p.key.clone()),
            default_model: None,
            headers: vec![],
            extra_body: None,
            custom: true,
            watts: self.cfg.provider(&name).and_then(|p| p.watts),
        };
        self.send(Ev::Busy(Some(format!("connecting to {url}"))));
        match llm::list_models(&probe, 8) {
            Ok(models) => {
                let saved = config::edit_config(|c| {
                    let ps = c.entry("providers").or_insert_with(|| json!({}));
                    if !ps.is_object() {
                        *ps = json!({});
                    }
                    let entry = ps.as_object_mut().unwrap().entry(name.clone()).or_insert_with(|| json!({}));
                    if !entry.is_object() {
                        *entry = json!({});
                    }
                    entry["base_url"] = json!(url);
                    entry["kind"] = json!("openai");
                });
                if let Err(e) = saved {
                    self.note(Level::Error, format!("couldn't save config: {e}"));
                }
                match Config::load() {
                    Ok(c) => self.cfg = c,
                    Err(e) => self.note(Level::Error, e),
                }
                self.note(Level::Info, format!("✓ Connected to {url} as '{name}' ({} models)", models.len()));
                self.send(Ev::Busy(None));
                if !models.is_empty() {
                    self.model_picker(Some(&name));
                }
            }
            Err(e) => {
                self.send(Ev::Busy(None));
                let hint = if e.contains("401") || e.contains("403") {
                    format!(" — it needs a key: /login {name}")
                } else {
                    " — is the server running and listening on the network (llama-server --host 0.0.0.0)?".into()
                };
                self.note(Level::Error, format!("couldn't reach {url}/models: {}{hint}", term::clip(&e, 120)));
            }
        }
    }

    fn login(&mut self, arg: &str) {
        let mut parts = arg.split_whitespace();
        let Some(name) = parts.next() else {
            let items = self
                .cfg
                .providers
                .iter()
                .filter(|p| p.key_env.is_some() || p.custom)
                .map(|p| (format!("{:<12} {}", p.name, p.key_source()), format!("/login {}", p.name)))
                .chain(web::PROVIDERS.iter().filter(|w| !w.1.is_empty()).map(|w| {
                    let st = if web::key(w.0).is_some() { "web search · key set" } else { "web search" };
                    (format!("{:<12} {st}", w.0), format!("/login {}", w.0))
                }))
                .collect();
            self.send(Ev::Pick { title: "Log in to which provider?".into(), items });
            return;
        };
        if web::needs_key(name) && self.cfg.provider(name).is_none() {
            self.login_search(name, parts.next());
            return;
        }
        let Some(prov) = self.cfg.provider(name).cloned() else {
            self.note(Level::Error, format!("unknown provider {name} (try /login with no arguments)"));
            return;
        };
        let Some(key) = parts.next() else {
            let hint = match name {
                "anthropic" => " (console.anthropic.com → API keys)",
                "openai" => " (platform.openai.com/api-keys)",
                "openrouter" => " (openrouter.ai/keys)",
                "gemini" => " (aistudio.google.com/apikey)",
                _ => "",
            };
            self.send(Ev::Input { title: format!("Paste your {name} API key{hint}"), secret: true, prefix: format!("/login {name} ") });
            return;
        };
        let mut test = prov.clone();
        test.key = Some(key.to_string());
        self.send(Ev::Busy(Some("checking key".into())));
        let check = llm::list_models(&test, 15);
        self.send(Ev::Busy(None));
        let rejected = matches!(&check, Err(e) if e.starts_with("HTTP 401") || e.starts_with("HTTP 403"));
        if rejected {
            self.note(Level::Error, format!("{name} rejected that key; not saved."));
            return;
        }
        if let Err(e) = config::save_credential(name, Some(key)) {
            self.note(Level::Error, format!("couldn't save key: {e}"));
            return;
        }
        for p in self.cfg.providers.iter_mut().filter(|p| p.name == name) {
            p.key = Some(key.to_string());
        }
        if self.provider.name == name {
            self.provider.key = Some(key.to_string());
        }
        match check {
            Ok(ms) => self.note(Level::Info, format!("✓ Logged in to {name} ({} models available)", ms.len())),
            Err(e) => self.note(Level::Warn, format!("Saved, but couldn't verify the key: {}", term::clip(&e, 120))),
        }
        if self.provider.name != name {
            self.note(Level::Dim, format!("Use /model to switch to a {name} model."));
        }
    }

    /// `/power [watts|off] [usd_per_kwh]`: cost local models by electricity.
    fn power(&mut self, arg: &str) {
        if !pricing::is_local(&self.provider) {
            self.note(Level::Warn, format!("/power is for local models. {} is billed by its provider: {}", self.provider.name, self.priced().describe()));
            return;
        }
        let name = self.provider.name.clone();
        let mut parts = arg.split_whitespace();
        let first = parts.next();
        if first == Some("off") {
            let _ = config::edit_config(|c| {
                if let Some(p) = c.get_mut("providers").and_then(|p| p.get_mut(&name)).and_then(|p| p.as_object_mut()) {
                    p.remove("watts");
                }
            });
            self.reload_power();
            self.note(Level::Info, format!("{name} is free again (power costs off)."));
            return;
        }
        let Some(watts) = first else {
            let cur = self.provider.watts.map(|w| format!(", now {w} W")).unwrap_or_default();
            self.send(Ev::Input {
                title: format!("GPU power draw of {name}'s machine while generating, in watts{cur} (nvidia-smi shows it)"),
                secret: false,
                prefix: "/power ".into(),
            });
            return;
        };
        let Some(watts) = watts.trim_end_matches(['w', 'W']).parse::<f64>().ok().filter(|w| *w > 0.0 && *w < 100_000.0) else {
            self.note(Level::Error, "watts must be a number, e.g. /power 350 0.15");
            return;
        };
        let price = match parts.next() {
            Some(p) => match p.trim_start_matches('$').parse::<f64>().ok().filter(|p| *p >= 0.0 && *p < 100.0) {
                Some(p) => Some(p),
                None => {
                    self.note(Level::Error, "electricity price must be in $ per kWh, e.g. 0.15");
                    return;
                }
            },
            None => None,
        };
        if price.is_none() && self.cfg.usd_per_kwh.is_none() {
            self.send(Ev::Input {
                title: "Electricity price in $ per kWh (e.g. 0.15)".into(),
                secret: false,
                prefix: format!("/power {watts} "),
            });
            return;
        }
        let saved = config::edit_config(|c| {
            let ps = c.entry("providers").or_insert_with(|| json!({}));
            if !ps.is_object() {
                *ps = json!({});
            }
            let e = ps.as_object_mut().unwrap().entry(name.clone()).or_insert_with(|| json!({}));
            if !e.is_object() {
                *e = json!({});
            }
            e["watts"] = json!(watts);
            if let Some(p) = price {
                c.insert("usd_per_kwh".into(), json!(p));
            }
        });
        if let Err(e) = saved {
            self.note(Level::Error, format!("couldn't save config: {e}"));
            return;
        }
        self.reload_power();
        let kwh = self.cfg.usd_per_kwh.unwrap_or(0.0);
        self.note(
            Level::Info,
            format!("✓ {name}: {watts} W × ${kwh}/kWh = ${:.3} per hour of generation. Cost now counts electricity.", watts / 1000.0 * kwh),
        );
    }

    fn reload_power(&mut self) {
        if let Ok(c) = Config::load() {
            self.provider.watts = c.provider(&self.provider.name).and_then(|p| p.watts);
            self.cfg = c;
        }
        *self.price.lock().unwrap() = None;
        self.refresh_price();
    }

    fn logout(&mut self, arg: &str) {
        let name = if arg.is_empty() { self.provider.name.clone() } else { arg.to_string() };
        match config::save_credential(&name, None) {
            Ok(()) => {
                for p in self.cfg.providers.iter_mut().filter(|p| p.name == name) {
                    p.key = None;
                }
                if self.provider.name == name {
                    self.provider.key = None;
                }
                self.note(Level::Info, format!("Forgot the stored {name} key."));
            }
            Err(e) => self.note(Level::Error, e),
        }
    }

    // ------------------------------------------------------------ slash commands

    pub fn command(&mut self, line: &str) {
        let (cmd, arg) = line.split_once(' ').map(|(c, a)| (c, a.trim())).unwrap_or((line, ""));
        match cmd {
            "/exit" | "/quit" => {}
            "/help" | "/?" => {
                let mut s = String::from("Commands:\n");
                for (c, d) in COMMANDS {
                    s.push_str(&format!("  {c:<12} {d}\n"));
                }
                for c in &self.ext.commands {
                    s.push_str(&format!("  /{:<11} {}\n", c.name, c.description));
                }
                s.push('\n');
                s.push_str(HELP_KEYS);
                self.note(Level::Info, s);
            }
            "/model" | "/models" => {
                if arg.is_empty() || cmd == "/models" {
                    self.model_picker(if arg.is_empty() { None } else { Some(arg) });
                } else {
                    self.switch_model(arg);
                }
            }
            "/connect" => self.connect(arg),
            "/power" => self.power(arg),
            "/login" => self.login(arg),
            "/logout" => self.logout(arg),
            "/effort" => match arg {
                "" => {
                    let items = ["low", "medium", "high", "xhigh", "max"]
                        .iter()
                        .map(|e| (format!("{} {e}", if self.effort() == *e { "●" } else { " " }), format!("/effort {e}")))
                        .collect();
                    self.send(Ev::Pick { title: "Reasoning effort".into(), items });
                }
                "low" | "medium" | "high" | "xhigh" | "max" => {
                    self.effort.store(effort_index(arg), Ordering::Relaxed);
                    let _ = config::edit_config(|c| {
                        c.insert("effort".into(), json!(arg));
                    });
                    self.note(Level::Dim, format!("effort → {arg}"));
                }
                _ => self.note(Level::Error, "effort must be low, medium, high, xhigh or max"),
            },
            "/mode" => match (arg, Mode::parse(arg)) {
                ("next", _) => self.set_mode(self.mode().next()),
                (_, Some(m)) => {
                    self.set_mode(m);
                    self.note(Level::Dim, format!("mode → {}", m.name()));
                }
                ("", None) => {
                    let items = [("ask", "ask before edits and commands"), ("edits", "auto-approve file edits"), ("yolo", "approve everything")]
                        .iter()
                        .map(|(m, d)| (format!("{m:<6} {d}"), format!("/mode {m}")))
                        .collect();
                    self.send(Ev::Pick { title: "Permission mode".into(), items });
                }
                _ => self.note(Level::Error, "mode must be ask, edits or yolo"),
            },
            "/autocompact" => self.set_autocompact(arg),
            "/thinking" => {
                self.show_thinking = !self.show_thinking;
                let s = if self.show_thinking { "shown" } else { "hidden" };
                self.note(Level::Dim, format!("reasoning summaries {s}"));
            }
            "/compact" => self.compact(arg),
            "/clear" | "/new" => {
                self.session.save();
                self.session = Session::new(&self.session.cwd.clone(), &self.spec());
                self.last_usage = Default::default();
                self.pending.clear();
                self.send(Ev::Clear);
                self.note(Level::Dim, "New conversation.");
            }
            "/resume" => {
                if arg.is_empty() {
                    let items: Vec<(String, String)> = session::list(&self.session.cwd)
                        .into_iter()
                        .take(50)
                        .map(|m| (format!("{}  ({}, {} turns)", m.title, session::ago(m.updated), m.turns), format!("/resume {}", m.id)))
                        .collect();
                    if items.is_empty() {
                        self.note(Level::Dim, "No earlier conversations in this directory.");
                    } else {
                        self.send(Ev::Pick { title: "Resume a conversation".into(), items });
                    }
                } else {
                    match Session::load(arg) {
                        Ok(s) => {
                            self.session.save();
                            self.session = s;
                            self.last_usage = Default::default();
                            if let Ok((p, m)) = self.cfg.resolve(&self.session.model.clone(), None) {
                                self.provider = p;
                                self.model = m;
                                self.refresh_ctx();
                            }
                            self.session.model = self.spec();
                            self.replay();
                            self.note(Level::Dim, format!("Resumed · {}", self.spec()));
                        }
                        Err(e) => self.note(Level::Error, e),
                    }
                }
            }
            "/cost" | "/usage" => {
                let u = self.last_usage;
                let mut s = format!(
                    "Session cost ${:.4}\nLast request: {} input · {} cached · {} cache-write · {} output\nContext: {} of {}",
                    self.session.cost,
                    fmt_tokens(u.input),
                    fmt_tokens(u.cache_read),
                    fmt_tokens(u.cache_write),
                    fmt_tokens(u.output),
                    fmt_tokens(u.context()),
                    fmt_tokens(self.window()),
                );
                s.push_str(&format!("\nPricing for {}: {}", self.spec(), self.priced().describe()));
                if self.unpriced > 0 {
                    s.push_str(&format!("\n({} request{} couldn't be priced and aren't included)", self.unpriced, if self.unpriced == 1 { "" } else { "s" }));
                }
                self.note(Level::Info, s);
            }
            "/init" => {
                let p = "Analyze this codebase and write an AGENTS.md at the project root for future coding agents: how to build, test, lint and run it; a brief architecture overview; and conventions that aren't obvious from the code. Keep it short and specific. If AGENTS.md or CLAUDE.md already exists, improve it instead.";
                self.send(Ev::User("/init".into()));
                self.turn(p);
            }
            "/search" => self.set_search(arg),
            "/reload" => self.reload_ext(true, false),
            "/extensions" | "/ext" => self.list_ext(),
            "/trust" => self.trust(arg),
            c if self.ext.command(&c[1..]).is_some() => self.run_ext_command(&c[1..], arg, line),
            _ => self.note(Level::Error, format!("unknown command {cmd} (try /help)")),
        }
    }
}

/// Host part of a URL, for per-site fetch permissions.
fn host(url: &str) -> String {
    let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or("").rsplit('@').next().unwrap_or("").split(':').next().unwrap_or("").to_ascii_lowercase()
}

// ---------------------------------------------------------------- web tools & extensions

impl Agent {
    /// Whether web_search/web_fetch run here rather than on the provider's servers.
    /// Current Claude models search server-side unless a search provider is chosen.
    fn client_web(&self) -> bool {
        self.cfg.web_tools
            && !(self.provider.kind == Kind::Anthropic && config::claude_modern(&self.model) && matches!(self.cfg.search.as_deref(), None | Some("auto")))
    }

    pub fn refresh_tools(&mut self) {
        let mut t = tools::definitions();
        if self.client_web() {
            t.extend(web::definitions());
        }
        t.extend(self.ext.definitions());
        self.tools = t;
        self.system = format!("{}{}", self.base_system, self.ext.prompt(&self.cwd));
    }

    /// Reload extensions when their files changed (always when `force`), and say what changed.
    pub fn reload_ext(&mut self, force: bool, quiet: bool) {
        if !force && ext::stamp(&self.cwd) == self.ext.stamp {
            return;
        }
        let before = self.ext.names();
        let old_problems = std::mem::take(&mut self.ext.problems);
        self.ext = ext::load(&self.cwd);
        self.refresh_tools();
        let cmds = self.ext.commands.iter().map(|c| (format!("/{}", c.name), c.description.clone())).collect();
        self.send(Ev::Commands(cmds));
        if quiet {
            return;
        }
        let after = self.ext.names();
        let mut changes: Vec<String> = after.iter().filter(|n| !before.contains(n)).map(|n| format!("+ {n}")).collect();
        changes.extend(before.iter().filter(|n| !after.contains(n)).map(|n| format!("− {n}")));
        if !changes.is_empty() {
            self.note(Level::Info, format!("⟳ extensions: {}", changes.join(" · ")));
        } else if force {
            self.note(Level::Dim, format!("Reloaded extensions ({} loaded).", after.len()));
        }
        for p in self.ext.problems.clone() {
            if force || !old_problems.contains(&p) {
                self.note(Level::Warn, format!("extension skipped: {p}"));
            }
        }
    }

    fn trust_picker(&mut self) {
        let items = vec![
            ("Trust this project's extensions and load them".to_string(), "/trust yes".to_string()),
            ("Not now (they stay off)".to_string(), "/trust no".to_string()),
        ];
        self.send(Ev::Pick { title: "Load .nib/ extensions? They can run any code".into(), items });
    }

    fn trust(&mut self, arg: &str) {
        let Some(dir) = ext::project_dir(&self.cwd) else {
            self.note(Level::Dim, format!("No .nib/ directory here or up to the git root. User-wide extensions in {} always load.", ext::user_dir().display()));
            return;
        };
        match arg {
            "" => self.trust_picker(),
            "yes" | "y" | "on" => {
                if let Err(e) = ext::set_trusted(&dir, true) {
                    self.note(Level::Error, e);
                    return;
                }
                self.note(Level::Info, format!("✓ Trusted {}.", dir.display()));
                self.reload_ext(true, false);
            }
            "no" | "n" | "off" => {
                let _ = ext::set_trusted(&dir, false);
                self.note(Level::Dim, format!("{} stays off. /trust to change your mind.", dir.display()));
                self.reload_ext(true, true);
            }
            _ => self.note(Level::Error, "usage: /trust [yes|no]"),
        }
    }

    fn list_ext(&mut self) {
        let home = config::home();
        let short = |p: &std::path::Path| p.strip_prefix(&home).map(|r| format!("~/{}", r.display())).unwrap_or_else(|_| p.display().to_string());
        let mut s = format!("Extensions load from {}/", short(&ext::user_dir()));
        match &self.ext.project {
            Some((p, true)) => s.push_str(&format!(" and {}/", short(p))),
            Some((p, false)) => s.push_str(&format!(" ({} is not trusted: /trust)", short(p))),
            None => {}
        }
        s.push_str(" · tools/ commands/ hooks/ skills/");
        let shared: Vec<String> = ext::shared_skill_dirs(&self.cwd).iter().map(|d| short(d)).collect();
        if !shared.is_empty() {
            s.push_str(&format!("\nShared skills (npx skills) from {}", shared.join(", ")));
        }
        s.push('\n');
        let mut any = false;
        for t in &self.ext.tools {
            any = true;
            let ro = if t.readonly { " (read-only)" } else { "" };
            s.push_str(&format!("\n  tool    {}{ro}: {}  {}", t.name, term::clip(&t.description, 60), short(&t.path)));
        }
        for c in &self.ext.commands {
            any = true;
            s.push_str(&format!("\n  command /{}: {}  {}", c.name, term::clip(&c.description, 60), short(&c.path)));
        }
        for (e, p) in &self.ext.hooks {
            any = true;
            s.push_str(&format!("\n  hook    {e}  {}", short(p)));
        }
        for k in &self.ext.skills {
            any = true;
            s.push_str(&format!("\n  skill   {}: {}  {}", k.name, term::clip(&k.description, 60), short(&k.path)));
        }
        if !any {
            s.push_str("\nNone yet. Ask me to make one, e.g. \"make yourself a tool that shows the CPU temperature\".");
        }
        for p in &self.ext.problems {
            s.push_str(&format!("\n  ⚠ {p}"));
        }
        let search = if !self.cfg.web_tools {
            "off".to_string()
        } else if self.client_web() {
            web::resolve(self.cfg.search.as_deref(), self.cfg.searxng_url.as_deref())
        } else {
            "Claude's built-in server-side search".to_string()
        };
        s.push_str(&format!("\n\nWeb search: {search} (/search to change)"));
        self.note(Level::Info, s);
    }

    /// `/search [provider [url] | auto | off | on]`
    fn set_search(&mut self, arg: &str) {
        let mut parts = arg.split_whitespace();
        let Some(choice) = parts.next() else {
            let cur = if !self.cfg.web_tools { "off".to_string() } else { self.cfg.search.clone().unwrap_or_else(|| "auto".into()) };
            let mut items = vec![(
                format!("{} auto        Claude: built-in search · others: first provider below with a key", if cur == "auto" { "●" } else { " " }),
                "/search auto".to_string(),
            )];
            for (name, env, _, desc) in web::PROVIDERS {
                let ready = if env.is_empty() {
                    if *name == "searxng" && self.cfg.searxng_url.is_none() { "needs URL" } else { "" }
                } else if web::key(name).is_some() {
                    "key ✓"
                } else {
                    "needs key"
                };
                items.push((format!("{} {name:<11} {ready:<9} {desc}", if cur == *name { "●" } else { " " }), format!("/search {name}")));
            }
            items.push((format!("{} off         no web tools", if cur == "off" { "●" } else { " " }), "/search off".into()));
            self.send(Ev::Pick { title: "Web search provider".into(), items });
            return;
        };
        let url = parts.next();
        match choice {
            "off" | "on" => {
                let on = choice == "on";
                let _ = config::edit_config(|c| {
                    c.insert("web_tools".into(), json!(on));
                });
                self.cfg.web_tools = on;
                self.note(Level::Info, format!("Web tools {}.", if on { "on" } else { "off" }));
            }
            "auto" => {
                let _ = config::edit_config(|c| {
                    c.remove("search");
                    c.insert("web_tools".into(), json!(true));
                });
                self.cfg.search = None;
                self.cfg.web_tools = true;
                let others = web::resolve(None, self.cfg.searxng_url.as_deref());
                self.note(Level::Info, format!("Web search: automatic (Claude uses its built-in search; other models use {others})."));
            }
            name if web::is_provider(name) => {
                if name == "searxng" && url.is_none() && self.cfg.searxng_url.is_none() {
                    self.send(Ev::Input { title: "SearXNG URL (e.g. http://192.168.1.10:8888)".into(), secret: false, prefix: "/search searxng ".into() });
                    return;
                }
                if web::needs_key(name) && web::key(name).is_none() {
                    // save the choice, then ask for the key
                    let n = name.to_string();
                    let _ = config::edit_config(|c| {
                        c.insert("search".into(), json!(n));
                        c.insert("web_tools".into(), json!(true));
                    });
                    self.cfg.search = Some(name.into());
                    self.cfg.web_tools = true;
                    self.login_search(name, None);
                    return;
                }
                let (n, u) = (name.to_string(), url.map(|u| u.trim_end_matches('/').to_string()));
                let saved = config::edit_config(|c| {
                    c.insert("search".into(), json!(n));
                    c.insert("web_tools".into(), json!(true));
                    if let Some(u) = &u {
                        c.insert("searxng_url".into(), json!(u));
                    }
                });
                if let Err(e) = saved {
                    self.note(Level::Error, format!("couldn't save config: {e}"));
                    return;
                }
                self.cfg.search = Some(name.into());
                self.cfg.web_tools = true;
                if url.is_some() {
                    self.cfg.searxng_url = url.map(|u| u.trim_end_matches('/').to_string());
                }
                self.note(Level::Info, format!("✓ web_search now uses {name} for every model."));
            }
            other => {
                self.note(Level::Error, format!("unknown search provider {other} (try /search)"));
                return;
            }
        }
        self.refresh_tools();
    }

    fn login_search(&mut self, name: &str, key: Option<&str>) {
        let Some(key) = key else {
            self.send(Ev::Input {
                title: format!("Paste your {name} API key ({})", web::signup(name)),
                secret: true,
                prefix: format!("/login {name} "),
            });
            return;
        };
        if let Err(e) = config::save_credential(name, Some(key)) {
            self.note(Level::Error, format!("couldn't save key: {e}"));
            return;
        }
        self.send(Ev::Busy(Some("checking key".into())));
        let check = web::search(name, None, "raspberry pi", 1);
        self.send(Ev::Busy(None));
        match check {
            Err(e) if e.starts_with("HTTP 401") || e.starts_with("HTTP 403") => {
                let _ = config::save_credential(name, None);
                self.note(Level::Error, format!("{name} rejected that key; not saved. ({})", term::clip(&e, 120)));
                return;
            }
            Err(e) => self.note(Level::Warn, format!("Saved, but a test search failed: {}", term::clip(&e, 160))),
            Ok(_) => self.note(Level::Info, format!("✓ {name} key works.")),
        }
        let using = if self.client_web() { web::resolve(self.cfg.search.as_deref(), self.cfg.searxng_url.as_deref()) } else { String::new() };
        if using != name {
            self.note(Level::Dim, format!("Use /search {name} to search with it for every model."));
        }
        self.refresh_tools();
    }

    fn web_tool(&mut self, name: &str, input: &Value) -> tools::Outcome {
        let fail = |m: String| tools::Outcome { summary: m.clone(), content: m, is_error: true };
        if name == "web_search" {
            let provider = web::resolve(self.cfg.search.as_deref(), self.cfg.searxng_url.as_deref());
            let q = tools::s(input, "query");
            if q.trim().is_empty() {
                return fail("empty query".into());
            }
            let n = input["count"].as_u64().unwrap_or(8).clamp(1, 20) as usize;
            self.send(Ev::Busy(Some(format!("searching {provider}"))));
            match web::search(&provider, self.cfg.searxng_url.as_deref(), q, n) {
                Ok(hits) => {
                    let lines: Vec<String> = hits.iter().take(3).map(|h| term::clip(&format!("{} · {}", h.title.trim(), h.url), 100)).collect();
                    let mut summary = format!("{} results via {provider}", hits.len());
                    for l in lines {
                        summary.push('\n');
                        summary.push_str(&l);
                    }
                    tools::Outcome { content: web::format_hits(&hits), summary, is_error: false }
                }
                Err(e) => fail(format!("{provider} search failed: {e}")),
            }
        } else {
            let url = tools::s(input, "url");
            let start = input["start"].as_u64().unwrap_or(0) as usize;
            let max = input["max_chars"].as_u64().unwrap_or(20_000).clamp(1000, 100_000) as usize;
            self.send(Ev::Busy(Some("fetching".into())));
            match web::fetch(url) {
                Ok((final_url, title, text)) => {
                    let n = text.chars().count();
                    let mut content = format!("URL: {final_url}\n");
                    if !title.is_empty() {
                        content.push_str(&format!("Title: {title}\n"));
                    }
                    content.push('\n');
                    content.push_str(&web::window(&text, start, max));
                    let t = if title.is_empty() { String::new() } else { format!(" · {}", term::clip(&title, 70)) };
                    tools::Outcome { content, summary: format!("{} chars{t}", fmt_tokens(n as u64)), is_error: false }
                }
                Err(e) => fail(format!("fetch failed: {e}")),
            }
        }
    }

    fn ext_tool(&mut self, name: &str, input: &Value) -> tools::Outcome {
        let Some(t) = self.ext.tool(name) else {
            return tools::Outcome { content: format!("unknown tool: {name}"), summary: "unknown tool".into(), is_error: true };
        };
        let (path, timeout) = (t.path.clone(), t.timeout);
        let mut env = ext::env_for(input, &self.cwd);
        env.push(("NIB_TOOL".into(), name.into()));
        let emit = &mut self.emit;
        match tools::run_process(ext::command_for(&path), Some(input.to_string()), &env, timeout, &self.cwd, &mut |t| emit(Ev::ToolOutput(t))) {
            Ok((out, code, timed_out)) => tools::shaped(&out, code, timed_out, timeout),
            Err(e) => tools::Outcome { content: e.clone(), summary: e, is_error: true },
        }
    }

    fn run_ext_command(&mut self, name: &str, arg: &str, line: &str) {
        let Some(c) = self.ext.command(name) else { return };
        let (path, template) = (c.path.clone(), c.template.clone());
        match template {
            Some(t) => {
                let prompt = ext::expand(&t, arg);
                self.send(Ev::User(line.to_string()));
                let text = self.expand_mentions(&prompt);
                self.turn(&text);
            }
            None => {
                crate::INTERRUPT.store(false, Ordering::Relaxed);
                self.send(Ev::Tool { header: line.to_string(), preview: String::new() });
                self.send(Ev::Busy(Some("running".into())));
                let mut c = ext::command_for(&path);
                c.args(arg.split_whitespace());
                let env = vec![("NIB_ARGS".to_string(), arg.to_string()), ("NIB_CWD".to_string(), self.cwd.display().to_string())];
                let emit = &mut self.emit;
                let res = tools::run_process(c, None, &env, 600, &self.cwd, &mut |t| emit(Ev::ToolOutput(t)));
                match res {
                    Ok((out, code, _)) => {
                        let lines: Vec<&str> = out.trim_end().lines().collect();
                        let mut summary = if lines.len() > 80 {
                            format!("… {} lines above\n{}", lines.len() - 80, lines[lines.len() - 80..].join("\n"))
                        } else if lines.is_empty() {
                            "(no output)".into()
                        } else {
                            lines.join("\n")
                        };
                        if code != Some(0) {
                            summary.push_str(&format!("\n[exit {}]", code.map(|c| c.to_string()).unwrap_or("killed".into())));
                        }
                        self.send(Ev::ToolDone { summary, error: code != Some(0) });
                    }
                    Err(e) => self.send(Ev::ToolDone { summary: e, error: true }),
                }
            }
        }
    }

    /// Run every hook for `event`; returns (exit code, output, hook file name) for each.
    fn run_hooks(&mut self, event: &str, payload: Value) -> Vec<(Option<i32>, String, String)> {
        let paths: Vec<PathBuf> = self.ext.hooks(event).cloned().collect();
        let mut out = vec![];
        for p in paths {
            let env = vec![("NIB_EVENT".to_string(), event.to_string()), ("NIB_CWD".to_string(), self.cwd.display().to_string())];
            let file = p.file_name().unwrap_or_default().to_string_lossy().to_string();
            match tools::run_process(ext::command_for(&p), Some(payload.to_string()), &env, 60, &self.cwd, &mut |_| {}) {
                Ok((o, code, _)) => {
                    if !matches!(code, Some(0) | Some(2)) {
                        self.note(Level::Warn, format!("hook {file} failed (exit {}): {}", code.map(|c| c.to_string()).unwrap_or("killed".into()), term::clip(o.trim(), 200)));
                    }
                    out.push((code, o.trim().to_string(), file));
                }
                Err(e) => self.note(Level::Warn, format!("hook {file}: {e}")),
            }
        }
        out
    }

    fn before_tool_hooks(&mut self, name: &str, input: &Value) -> Option<String> {
        if self.ext.hooks("before_tool").next().is_none() {
            return None;
        }
        let payload = json!({"event": "before_tool", "tool": name, "input": input, "cwd": self.cwd.display().to_string()});
        self.run_hooks("before_tool", payload)
            .into_iter()
            .find(|(c, ..)| *c == Some(2))
            .map(|(_, o, f)| if o.is_empty() { format!("blocked by {f}") } else { o })
    }

    fn after_tool_hooks(&mut self, name: &str, input: &Value, out: &mut tools::Outcome) {
        if self.ext.hooks("after_tool").next().is_none() {
            return;
        }
        let content: String = out.content.chars().take(100_000).collect();
        let payload = json!({"event": "after_tool", "tool": name, "input": input, "output": content, "is_error": out.is_error, "cwd": self.cwd.display().to_string()});
        for (code, o, f) in self.run_hooks("after_tool", payload) {
            if matches!(code, Some(0) | Some(2)) && !o.is_empty() {
                out.content.push_str(&format!("\n\n[after_tool hook {f}]\n{o}"));
                out.summary.push_str(&format!("\n{f}: {}", term::clip(o.lines().next().unwrap_or(""), 100)));
            }
        }
    }

    /// turn_end hooks that exit 2 send their output back to the model to keep going.
    fn turn_end_hooks(&mut self, last_message: &str) -> Option<String> {
        if self.ext.hooks("turn_end").next().is_none() {
            return None;
        }
        let payload = json!({"event": "turn_end", "last_message": last_message, "cwd": self.cwd.display().to_string()});
        let msgs: Vec<String> = self
            .run_hooks("turn_end", payload)
            .into_iter()
            .filter(|(c, o, _)| *c == Some(2) && !o.is_empty())
            .map(|(_, o, f)| {
                self.note(Level::Dim, format!("↻ {f}: {}", term::clip(o.lines().next().unwrap_or(""), 120)));
                format!("[turn_end hook {f}]\n{o}")
            })
            .collect();
        (!msgs.is_empty()).then(|| msgs.join("\n\n"))
    }
}

/// Renders events straight to the terminal, for `--print` mode.
pub fn plain_emitter() -> Emit {
    struct Plain {
        md: Md,
        spin: Option<Spinner>,
        in_text: bool,
    }
    let mut p = Plain { md: Md::new(), spin: None, in_text: false };
    Box::new(move |ev| {
        if !matches!(ev, Ev::Busy(Some(_)) | Ev::Status(_)) {
            if let Some(s) = p.spin.take() {
                s.stop();
            }
        }
        match ev {
            Ev::Busy(Some(l)) => {
                if p.spin.is_none() && !p.in_text {
                    p.spin = Some(Spinner::start(&l));
                }
            }
            Ev::Text(s) => {
                p.in_text = true;
                term::out(&p.md.feed(&s));
            }
            Ev::BlockEnd => {
                if p.in_text {
                    term::out(&p.md.finish());
                    p.in_text = false;
                }
            }
            Ev::Tool { header, preview } => {
                eprint!("{}●{} {}{}{}\n{preview}", term::blue(), term::reset(), term::bold(), header, term::reset());
            }
            Ev::ToolDone { summary, error } => {
                let color = if error { term::red() } else { term::dim() };
                for (i, line) in summary.lines().enumerate() {
                    eprintln!("{color}{}{line}{}", if i == 0 { "  ⎿ " } else { "    " }, term::reset());
                }
            }
            Ev::Note(Level::Dim, s) => term::note(&s),
            Ev::Note(Level::Info, s) => eprintln!("{s}"),
            Ev::Note(Level::Warn, s) => term::warn(&s),
            Ev::Note(Level::Error, s) => term::error(&s),
            Ev::Ask { reply, .. } => {
                term::warn("  denied: permission needed (run interactively, or pass --auto-edit / --yolo)");
                let _ = reply.send(Some("n".into()));
            }
            _ => {}
        }
    })
}

/// Build the system prompt: behavior, environment, and project instructions.
pub fn system_prompt(cwd: &std::path::Path) -> String {
    let machine = std::fs::read_to_string("/proc/device-tree/model")
        .map(|s| s.trim_end_matches('\0').trim().to_string())
        .unwrap_or_default();
    let uname = tools::exec("uname -srm", 5, cwd, &mut |_| {}).map(|(o, ..)| o.trim().to_string()).unwrap_or_default();
    let git = cwd.ancestors().any(|d| d.join(".git").exists());
    let mut s = format!(
        "You are nib, a coding agent running in the user's terminal. You help with software engineering: reading and changing code, running commands, debugging, and explaining.

# How to work
- Investigate before changing anything: read the relevant files and search the codebase instead of guessing.
- Make focused changes that fit the existing code style. Don't add features, refactors or files the user didn't ask for.
- After changing code, verify it when practical: build, run the tests, or run the program.
- Use edit_file for changes to existing files, after reading them so old_string matches exactly. Use write_file only for new files or full rewrites.
- If a tool call is denied, don't retry it; adjust your approach or ask the user.
- Don't run destructive or irreversible commands (rm -rf, git reset --hard, force pushes, deleting data) unless the user asked for them.
- Be concise. The terminal renders basic Markdown. Refer to code as path:line.
- When you finish, give a short summary of what you changed and anything left to do.

# Environment
- Working directory: {}
- Git repository: {}
- Platform: {}{}
- Today's date: {}
",
        cwd.display(),
        if git { "yes" } else { "no" },
        if uname.is_empty() { std::env::consts::OS } else { &uname },
        if machine.is_empty() { String::new() } else { format!(" ({machine}; limited CPU and RAM, so prefer light commands and avoid huge parallel builds)") },
        session::today(),
    );
    let mut docs = vec![];
    let global = config::config_dir().join("AGENTS.md");
    if let Ok(t) = std::fs::read_to_string(&global) {
        docs.push((global, t));
    }
    let mut found = vec![];
    for dir in cwd.ancestors() {
        for name in ["AGENTS.md", "CLAUDE.md"] {
            let p = dir.join(name);
            if let Ok(t) = std::fs::read_to_string(&p) {
                found.push((p, t));
                break;
            }
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    found.reverse();
    docs.extend(found);
    if !docs.is_empty() {
        s.push_str("\n# Project instructions\nThe user's instruction files follow. Follow them; they take precedence over the defaults above.\n");
        for (p, t) in docs {
            let t: String = t.chars().take(40_000).collect();
            s.push_str(&format!("\n<instructions path=\"{}\">\n{}\n</instructions>\n", p.display(), t.trim()));
        }
    }
    s
}
