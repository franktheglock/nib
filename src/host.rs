//! Extension host: long-running extension programs that nib starts and talks to with JSON
//! lines over stdin/stdout. Either side can send a request ({"id", "method", "params"}), a
//! response ({"id", "result"} or {"id", "error"}) or a notification ({"method", "params"}).
//!
//! An extension registers commands, tools, shortcuts and autocomplete providers, subscribes
//! to agent events (some of which it can change the outcome of: input, tool_call,
//! tool_result, before_agent_start, user_bash), drives the UI (ui.* methods: dialogs,
//! status, widgets, footer, header, custom components…) and acts on the agent (send a
//! message, switch model, compact, abort…). See docs/extensions.md.
//!
//! Files: extensions/<name>.{py,js,mjs,ts,sh} or extensions/<name>/main.* (or an executable),
//! under ~/.config/nib/ or a trusted project's .nib/.

use crate::agent::{Ev, Level};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

pub const PROTOCOL: u32 = 1;


// ---------------------------------------------------------------- messages between threads

/// Something for the agent thread: a line the user submitted, or an operation an
/// extension asked for.
pub enum In {
    Line(String),
    Op(Op, Reply),
}

pub enum Op {
    /// A user message; `steer` delivers it mid-turn, otherwise it waits for the turn to end.
    SendUser { text: String, steer: bool },
    /// A message from the extension into the conversation, shown with `display` lines.
    SendMessage { content: String, display: Option<Vec<String>>, steer: bool, trigger: bool },
    SetModel(String),
    SetThinking(String),
    Compact(String),
    NewSession,
    SetActiveTools(Vec<String>),
    SetSessionName(String),
    Reload,
}

/// Answers an extension's request (does nothing for notifications).
#[derive(Clone)]
pub struct Reply {
    ext: Option<Arc<ExtProc>>,
    id: Option<Value>,
}

impl Reply {
    pub fn ok(&self, v: Value) {
        if let (Some(e), Some(id)) = (&self.ext, &self.id) {
            e.send(&json!({"id": id, "result": v}));
        }
    }
    pub fn err(&self, msg: impl Into<String>) {
        if let (Some(e), Some(id)) = (&self.ext, &self.id) {
            e.send(&json!({"id": id, "error": {"message": msg.into()}}));
        }
    }
}

/// A UI request for the TUI thread.
pub struct UiReq {
    pub ext: String,
    pub method: String,
    pub params: Value,
    pub reply: Reply,
}

// ---------------------------------------------------------------- one extension process

pub struct ExtProc {
    pub name: String,
    pub path: PathBuf,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, Sender<Result<Value, String>>>>,
    pub subs: Mutex<HashSet<String>>,
    pub alive: AtomicBool,
    stderr: Mutex<VecDeque<String>>,
}

impl ExtProc {
    fn send(&self, v: &Value) -> bool {
        let mut g = self.stdin.lock().unwrap();
        let Some(w) = g.as_mut() else { return false };
        let mut line = v.to_string();
        line.push('\n');
        if w.write_all(line.as_bytes()).and_then(|_| w.flush()).is_err() {
            *g = None;
            return false;
        }
        true
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"method": method, "params": params}));
    }

    /// Send a request; the answer arrives on the returned channel.
    pub fn request(&self, method: &str, params: Value) -> (u64, Receiver<Result<Value, String>>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        if !self.send(&json!({"id": id, "method": method, "params": params})) {
            if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
                let _ = tx.send(Err(format!("extension {} isn't running", self.name)));
            }
        }
        (id, rx)
    }

    /// Request and wait. `timeout` None waits until answered, the extension exits, or the
    /// user interrupts (then the extension gets a `cancel` notification).
    pub fn call(&self, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, String> {
        let (id, rx) = self.request(method, params);
        let t0 = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(40)) {
                Ok(r) => return r,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(format!("extension {} stopped", self.name)),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if timeout.is_some_and(|t| t0.elapsed() >= t) {
                self.pending.lock().unwrap().remove(&id);
                self.notify("cancel", json!({"id": id}));
                return Err(format!("extension {} didn't answer {method} in time", self.name));
            }
            if timeout.is_none() && crate::INTERRUPT.load(Ordering::Relaxed) {
                self.pending.lock().unwrap().remove(&id);
                self.notify("cancel", json!({"id": id}));
                return Err("interrupted".into());
            }
            if !self.alive.load(Ordering::Relaxed) {
                return Err(format!("extension {} stopped", self.name));
            }
        }
    }

    fn stderr_tail(&self) -> String {
        self.stderr.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n")
    }

    fn kill(&self) {
        *self.stdin.lock().unwrap() = None;
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(500) {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

// ---------------------------------------------------------------- registrations and state

#[derive(Clone)]
pub struct RegCommand {
    pub ext: String,
    pub name: String,
    pub description: String,
}

#[derive(Clone)]
pub struct RegTool {
    pub ext: String,
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub readonly: bool,
    pub prompt: String,
}

#[derive(Clone)]
pub struct RegShortcut {
    pub ext: String,
    pub key: String,
    pub description: String,
}

#[derive(Default, Clone)]
pub struct Registry {
    pub commands: Vec<RegCommand>,
    pub tools: Vec<RegTool>,
    pub shortcuts: Vec<RegShortcut>,
    /// (extension, trigger characters)
    pub autocomplete: Vec<(String, Vec<String>)>,
    /// Extensions that see every key first (ui.onTerminalInput).
    pub input_listeners: Vec<String>,
}

impl Registry {
    fn forget(&mut self, ext: &str) {
        self.commands.retain(|c| c.ext != ext);
        self.tools.retain(|c| c.ext != ext);
        self.shortcuts.retain(|c| c.ext != ext);
        self.autocomplete.retain(|c| c.0 != ext);
        self.input_listeners.retain(|c| c != ext);
    }
}

/// What extensions can read about the agent without waiting for it.
#[derive(Default, Clone)]
pub struct Snap {
    pub idle: bool,
    pub model: String,
    pub thinking_level: String,
    pub mode: String,
    pub context_tokens: u64,
    pub context_window: u64,
    pub cost: f64,
    pub system_prompt: String,
    pub tools: Vec<String>,
    pub active_tools: Vec<String>,
    pub session_id: String,
    pub session_name: String,
    pub messages: usize,
}

impl Snap {
    fn to_json(&self) -> Value {
        json!({
            "idle": self.idle, "model": self.model, "thinking_level": self.thinking_level, "mode": self.mode,
            "context": {"tokens": self.context_tokens, "window": self.context_window,
                        "percent": if self.context_window > 0 { self.context_tokens as f64 * 100.0 / self.context_window as f64 } else { 0.0 }},
            "cost": self.cost, "tools": self.tools, "active_tools": self.active_tools,
            "session": {"id": self.session_id, "name": self.session_name, "messages": self.messages},
        })
    }
}

pub struct Host {
    exts: RwLock<Vec<Arc<ExtProc>>>,
    pub reg: Mutex<Registry>,
    /// Bumped whenever registrations change, so the agent and UI refresh.
    pub version: AtomicU64,
    pub snap: Mutex<Snap>,
    ui: Mutex<Option<Sender<Ev>>>,
    inbox: Mutex<Option<Sender<In>>>,
    pub cwd: PathBuf,
    size: Mutex<(u16, u16)>,
    /// Problems starting extensions, for /extensions.
    pub problems: Mutex<Vec<String>>,
}

static HOST: OnceLock<Host> = OnceLock::new();

pub fn get() -> &'static Host {
    HOST.get_or_init(|| Host {
        exts: RwLock::new(vec![]),
        reg: Mutex::new(Registry::default()),
        version: AtomicU64::new(0),
        snap: Mutex::new(Snap { idle: true, ..Default::default() }),
        ui: Mutex::new(None),
        inbox: Mutex::new(None),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        size: Mutex::new((crate::term::term_width() as u16, 24)),
        problems: Mutex::new(vec![]),
    })
}

/// How to start an extension file, or None if it isn't one.
fn launcher(p: &Path) -> Option<Command> {
    let file = if p.is_dir() {
        let names = ["main.py", "main.mjs", "main.js", "main.ts", "main.sh", "main", "index.mjs", "index.js", "index.ts"];
        names.iter().map(|n| p.join(n)).find(|f| f.is_file())?
    } else {
        p.to_path_buf()
    };
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut c = match ext {
        "py" => Command::new(if cfg!(windows) { "python" } else { "python3" }),
        "js" | "mjs" | "cjs" | "ts" | "mts" => Command::new("node"),
        "sh" | "bash" => Command::new(crate::tools::shell()),
        "rb" => Command::new("ruby"),
        "md" | "json" | "txt" | "toml" | "yaml" | "yml" => return None,
        _ => {
            if !crate::ext::runnable(&file) {
                return None;
            }
            return Some(Command::new(file));
        }
    };
    c.arg(&file);
    Some(c)
}

/// Extension files in a directory (sorted).
pub fn discover(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    !n.starts_with('.') && !n.starts_with('_') && n != "node_modules" && !n.ends_with('~') && launcher(p).is_some()
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn ext_name(p: &Path) -> String {
    let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    if p.is_dir() {
        return n;
    }
    n.split_once('.').map(|(s, _)| s.to_string()).filter(|s| !s.is_empty()).unwrap_or(n)
}

/// The helper libraries extensions import: written next to the extensions so `import nib`
/// (Python, via PYTHONPATH) and `import ... from "nib"` (Node, via node_modules) find them.
const SDK_PY: &str = include_str!("../sdk/nib.py");
const SDK_JS: &str = include_str!("../sdk/nib.mjs");

pub fn sdk_dir() -> PathBuf {
    crate::config::data_dir().join("sdk")
}

fn install_sdk(ext_dir: &Path) {
    let write = |p: PathBuf, body: &str| {
        if std::fs::read_to_string(&p).ok().as_deref() != Some(body) {
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(&p, body);
        }
    };
    write(sdk_dir().join("nib.py"), SDK_PY);
    write(sdk_dir().join("nib.mjs"), SDK_JS);
    let pkg = ext_dir.join("node_modules").join("nib");
    write(pkg.join("index.mjs"), SDK_JS);
    write(pkg.join("package.json"), "{\"name\": \"nib\", \"type\": \"module\", \"main\": \"index.mjs\", \"exports\": \"./index.mjs\"}\n");
}

impl Host {
    pub fn set_ui(&self, tx: Option<Sender<Ev>>) {
        *self.ui.lock().unwrap() = tx;
    }
    pub fn set_inbox(&self, tx: Option<Sender<In>>) {
        *self.inbox.lock().unwrap() = tx;
    }
    pub fn has_ui(&self) -> bool {
        self.ui.lock().unwrap().is_some()
    }
    fn to_ui(&self, ev: Ev) -> bool {
        match self.ui.lock().unwrap().as_ref() {
            Some(tx) => tx.send(ev).is_ok(),
            None => false,
        }
    }
    fn note(&self, level: Level, s: String) {
        if !self.to_ui(Ev::Note(level, s.clone())) {
            match level {
                Level::Error => crate::term::error(&s),
                Level::Warn => crate::term::warn(&s),
                _ => crate::term::note(&s),
            }
        }
    }

    pub fn running(&self) -> Vec<Arc<ExtProc>> {
        self.exts.read().unwrap().iter().filter(|e| e.alive.load(Ordering::Relaxed)).cloned().collect()
    }

    fn by_name(&self, name: &str) -> Option<Arc<ExtProc>> {
        self.exts.read().unwrap().iter().find(|e| e.name == name && e.alive.load(Ordering::Relaxed)).cloned()
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// Start every extension in `dirs` (later directories win on name clashes).
    pub fn start_all(&'static self, dirs: &[PathBuf]) {
        let mut chosen: Vec<(String, PathBuf)> = vec![];
        for d in dirs {
            let found = discover(d);
            if !found.is_empty() {
                install_sdk(d);
            }
            for p in found {
                let n = ext_name(&p);
                chosen.retain(|(c, _)| *c != n);
                chosen.push((n, p));
            }
        }
        self.problems.lock().unwrap().clear();
        let started: Vec<Arc<ExtProc>> = chosen.into_iter().filter_map(|(n, p)| self.spawn(n, p)).collect();
        // wait (briefly) for each to finish registering
        for e in &started {
            if let Err(err) = e.call("initialize", self.init_params(), Some(Duration::from_secs(10))) {
                let tail = e.stderr_tail();
                let msg = format!("{}: {err}{}", e.name, if tail.is_empty() { String::new() } else { format!("\n{tail}") });
                self.problems.lock().unwrap().push(msg);
            }
        }
        self.bump();
    }

    fn init_params(&self) -> Value {
        let (w, h) = *self.size.lock().unwrap();
        let snap = self.snap.lock().unwrap().to_json();
        json!({
            "protocol": PROTOCOL, "nib_version": env!("CARGO_PKG_VERSION"), "cwd": self.cwd.display().to_string(),
            "has_ui": self.has_ui(), "mode": if self.has_ui() { "tui" } else { "print" },
            "width": w, "height": h, "theme": crate::theme::current().to_json(), "state": snap,
        })
    }

    fn spawn(&'static self, name: String, path: PathBuf) -> Option<Arc<ExtProc>> {
        let mut cmd = launcher(&path)?;
        let sdk = sdk_dir();
        let py = match std::env::var_os("PYTHONPATH") {
            Some(old) if !old.is_empty() => std::env::join_paths(std::iter::once(sdk.clone()).chain(std::env::split_paths(&old))).unwrap_or_default(),
            _ => sdk.clone().into_os_string(),
        };
        cmd.current_dir(&self.cwd)
            .env("NIB_EXTENSION", &name)
            .env("NIB_SDK", &sdk)
            .env("PYTHONPATH", py)
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.problems.lock().unwrap().push(format!("{name}: couldn't start ({e})"));
                return None;
            }
        };
        let stdout = child.stdout.take()?;
        let stderr = child.stderr.take()?;
        let p = Arc::new(ExtProc {
            name: name.clone(),
            path,
            stdin: Mutex::new(child.stdin.take()),
            child: Mutex::new(Some(child)),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            subs: Mutex::new(HashSet::new()),
            alive: AtomicBool::new(true),
            stderr: Mutex::new(VecDeque::new()),
        });
        self.exts.write().unwrap().retain(|e| e.name != name);
        self.exts.write().unwrap().push(p.clone());
        let pe = p.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut q = pe.stderr.lock().unwrap();
                q.push_back(line);
                while q.len() > 20 {
                    q.pop_front();
                }
            }
        });
        let pr = p.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(line) {
                    Ok(v) => self.dispatch(&pr, v),
                    Err(_) => {
                        // stray prints go to the log, like stderr
                        let mut q = pr.stderr.lock().unwrap();
                        q.push_back(line.to_string());
                        while q.len() > 20 {
                            q.pop_front();
                        }
                    }
                }
            }
            self.exited(&pr);
        });
        Some(p)
    }

    fn exited(&self, e: &Arc<ExtProc>) {
        let was = e.alive.swap(false, Ordering::Relaxed);
        for (_, tx) in e.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(format!("extension {} stopped", e.name)));
        }
        self.reg.lock().unwrap().forget(&e.name);
        self.bump();
        self.to_ui(Ev::ExtGone(e.name.clone()));
        let still_listed = self.exts.read().unwrap().iter().any(|x| Arc::ptr_eq(x, e));
        if was && still_listed {
            std::thread::sleep(Duration::from_millis(50)); // let stderr drain
            let tail = e.stderr_tail();
            let code = e.child.lock().unwrap().as_mut().and_then(|c| c.try_wait().ok().flatten()).and_then(|s| s.code());
            let how = code.map(|c| format!(" (exit {c})")).unwrap_or_default();
            self.note(Level::Warn, format!("extension {} stopped{how}{}", e.name, if tail.is_empty() { String::new() } else { format!(":\n{tail}") }));
        }
    }

    /// Stop every extension (after telling them the session is ending).
    pub fn stop_all(&self) {
        let all: Vec<Arc<ExtProc>> = std::mem::take(&mut *self.exts.write().unwrap());
        for e in &all {
            if e.subs.lock().unwrap().contains("session_shutdown") {
                let _ = e.call("event", json!({"type": "session_shutdown"}), Some(Duration::from_millis(800)));
            }
            e.alive.store(false, Ordering::Relaxed);
            e.kill();
        }
        *self.reg.lock().unwrap() = Registry::default();
        self.bump();
    }

    // ------------------------------------------------------------ extension → nib

    fn dispatch(&'static self, e: &Arc<ExtProc>, v: Value) {
        let method = v["method"].as_str().map(String::from);
        let Some(method) = method else {
            // a response to one of our requests
            if let Some(id) = v["id"].as_u64() {
                if let Some(tx) = e.pending.lock().unwrap().remove(&id) {
                    let r = match v.get("error") {
                        Some(err) if !err.is_null() => Err(err["message"].as_str().map(String::from).unwrap_or_else(|| err.to_string())),
                        _ => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(r);
                }
            }
            return;
        };
        let p = v.get("params").cloned().unwrap_or(Value::Null);
        let reply = Reply { ext: Some(e.clone()), id: v.get("id").cloned().filter(|i| !i.is_null()) };
        let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
        match method.as_str() {
            "register_command" => {
                let name = s("name").trim_start_matches('/').to_string();
                if name.is_empty() {
                    return reply.err("register_command needs a name");
                }
                let mut r = self.reg.lock().unwrap();
                r.commands.retain(|c| c.name != name);
                r.commands.push(RegCommand { ext: e.name.clone(), name, description: s("description") });
                drop(r);
                self.bump();
                reply.ok(json!(true));
            }
            "register_tool" => {
                let name = s("name");
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                    return reply.err("register_tool needs a name of letters, digits, _ or -");
                }
                let schema = match p.get("parameters").or(p.get("input_schema")) {
                    Some(s) if s.is_object() => s.clone(),
                    _ => json!({"type": "object", "properties": {}}),
                };
                let mut r = self.reg.lock().unwrap();
                r.tools.retain(|t| t.name != name);
                r.tools.push(RegTool {
                    ext: e.name.clone(),
                    name,
                    description: s("description"),
                    schema,
                    readonly: p["readonly"].as_bool().unwrap_or(false),
                    prompt: s("prompt_snippet"),
                });
                drop(r);
                self.bump();
                reply.ok(json!(true));
            }
            "unregister_tool" => {
                self.reg.lock().unwrap().tools.retain(|t| !(t.name == s("name") && t.ext == e.name));
                self.bump();
                reply.ok(json!(true));
            }
            "register_shortcut" => {
                let key = normalize_key(&s("key"));
                let mut r = self.reg.lock().unwrap();
                r.shortcuts.retain(|c| c.key != key);
                r.shortcuts.push(RegShortcut { ext: e.name.clone(), key, description: s("description") });
                drop(r);
                self.bump();
                reply.ok(json!(true));
            }
            "subscribe" => {
                let mut subs = e.subs.lock().unwrap();
                for ev in p["events"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
                    subs.insert(ev.to_string());
                }
                reply.ok(json!(true));
            }
            "add_autocomplete" => {
                let triggers: Vec<String> = p["triggers"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
                let mut r = self.reg.lock().unwrap();
                r.autocomplete.retain(|a| a.0 != e.name);
                r.autocomplete.push((e.name.clone(), triggers));
                drop(r);
                self.bump();
                reply.ok(json!(true));
            }
            "listen_input" => {
                let mut r = self.reg.lock().unwrap();
                r.input_listeners.retain(|n| *n != e.name);
                if p["on"].as_bool().unwrap_or(true) {
                    r.input_listeners.push(e.name.clone());
                }
                drop(r);
                self.bump();
                reply.ok(json!(true));
            }
            "tool_update" => {
                let text = s("text");
                self.to_ui(Ev::ToolOutput(text));
            }
            "log" => {
                let mut q = e.stderr.lock().unwrap();
                q.push_back(s("text"));
                while q.len() > 20 {
                    q.pop_front();
                }
            }
            // reading state never waits for the agent
            "get_state" => reply.ok(self.snap.lock().unwrap().to_json()),
            "is_idle" => reply.ok(json!(self.snap.lock().unwrap().idle)),
            "get_context_usage" => reply.ok(self.snap.lock().unwrap().to_json()["context"].clone()),
            "get_system_prompt" => reply.ok(json!(self.snap.lock().unwrap().system_prompt)),
            "get_model" => reply.ok(json!(self.snap.lock().unwrap().model)),
            "get_thinking_level" => reply.ok(json!(self.snap.lock().unwrap().thinking_level)),
            "get_active_tools" => reply.ok(json!(self.snap.lock().unwrap().active_tools)),
            "get_all_tools" => reply.ok(json!(self.snap.lock().unwrap().tools)),
            "get_commands" => {
                let mut v: Vec<Value> = crate::agent::COMMANDS.iter().map(|(c, d)| json!({"name": &c[1..], "description": d, "source": "builtin"})).collect();
                v.extend(self.reg.lock().unwrap().commands.iter().map(|c| json!({"name": c.name, "description": c.description, "source": c.ext})));
                reply.ok(json!(v));
            }
            "abort" => {
                crate::INTERRUPT.store(true, Ordering::Relaxed);
                reply.ok(json!(true));
            }
            // acting on the agent: queued for its thread
            "send_user_message" | "send_message" | "set_model" | "set_thinking_level" | "compact" | "new_session" | "set_active_tools"
            | "set_session_name" | "reload" => {
                let steer = p["deliver_as"].as_str() == Some("steer");
                let op = match method.as_str() {
                    "send_user_message" => Op::SendUser { text: s("text"), steer },
                    "send_message" => Op::SendMessage {
                        content: s("content"),
                        display: if p["display"].is_null() { None } else { Some(lines_of(&p["display"])) },
                        steer,
                        trigger: p["trigger_turn"].as_bool().unwrap_or(false),
                    },
                    "set_model" => Op::SetModel(s("model")),
                    "set_thinking_level" => Op::SetThinking(s("level")),
                    "compact" => Op::Compact(s("instructions")),
                    "new_session" => Op::NewSession,
                    "set_active_tools" => Op::SetActiveTools(p["tools"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect()),
                    "set_session_name" => Op::SetSessionName(s("name")),
                    _ => Op::Reload,
                };
                let sent = self.inbox.lock().unwrap().as_ref().is_some_and(|tx| tx.send(In::Op(op, reply.clone())).is_ok());
                if !sent {
                    reply.err("not available in print mode");
                }
            }
            m if m.starts_with("ui.") => {
                let req = UiReq { ext: e.name.clone(), method: m[3..].to_string(), params: p, reply };
                if let Some(tx) = self.ui.lock().unwrap().as_ref() {
                    if let Err(mpsc::SendError(Ev::Ui(req))) = tx.send(Ev::Ui(req)) {
                        no_ui(req);
                    }
                    return;
                }
                no_ui(req);
            }
            other => reply.err(format!("unknown method {other}")),
        }
    }

    // ------------------------------------------------------------ nib → extensions

    pub fn wants(&self, event: &str) -> bool {
        self.exts.read().unwrap().iter().any(|e| e.alive.load(Ordering::Relaxed) && e.subs.lock().unwrap().contains(event))
    }

    /// Tell subscribers about an event (fire and forget).
    pub fn emit(&self, event: &str, data: Value) {
        if !self.wants(event) {
            return;
        }
        let mut payload = data;
        payload["type"] = json!(event);
        for e in self.running() {
            if e.subs.lock().unwrap().contains(event) {
                e.notify("event", payload.clone());
            }
        }
    }

    /// Ask subscribers about an event they can change; returns each non-null answer, in
    /// extension order. `stop` ends early once an answer satisfies it (e.g. a block).
    pub fn intercept(&self, event: &str, data: Value, stop: impl Fn(&Value) -> bool) -> Vec<(String, Value)> {
        let mut out = vec![];
        if !self.wants(event) {
            return out;
        }
        let mut payload = data;
        payload["type"] = json!(event);
        for e in self.running() {
            if !e.subs.lock().unwrap().contains(event) {
                continue;
            }
            match e.call("event", payload.clone(), None) {
                Ok(v) if !v.is_null() => {
                    let done = stop(&v);
                    out.push((e.name.clone(), v));
                    if done {
                        break;
                    }
                }
                Ok(_) => {}
                Err(err) if err == "interrupted" => break,
                Err(err) => self.note(Level::Warn, format!("extension {}: {event}: {err}", e.name)),
            }
        }
        out
    }

    pub fn command(&self, name: &str) -> Option<RegCommand> {
        self.reg.lock().unwrap().commands.iter().find(|c| c.name == name).cloned()
    }

    pub fn tool(&self, name: &str) -> Option<RegTool> {
        self.reg.lock().unwrap().tools.iter().find(|t| t.name == name).cloned()
    }

    /// Run an extension command and wait for it to finish.
    pub fn run_command(&self, c: &RegCommand, args: &str) -> Result<Value, String> {
        let e = self.by_name(&c.ext).ok_or_else(|| format!("extension {} isn't running", c.ext))?;
        e.call("command", json!({"name": c.name, "args": args}), None)
    }

    /// Run an extension tool; progress arrives as tool_update notifications.
    pub fn run_tool(&self, t: &RegTool, call_id: &str, input: &Value) -> Result<Value, String> {
        let e = self.by_name(&t.ext).ok_or_else(|| format!("extension {} isn't running", t.ext))?;
        e.call("tool", json!({"name": t.name, "call_id": call_id, "input": input}), None)
    }

    /// A key the TUI didn't handle itself: shortcuts first.
    pub fn shortcut(&self, key: &str) -> bool {
        let found = self.reg.lock().unwrap().shortcuts.iter().find(|s| s.key == key).cloned();
        match found.and_then(|s| self.by_name(&s.ext).map(|e| (e, s))) {
            Some((e, s)) => {
                e.notify("shortcut", json!({"key": s.key}));
                true
            }
            None => false,
        }
    }

    /// Offer a key to extensions listening to raw input; true if one consumed it.
    pub fn terminal_input(&self, key: &str, text: &str) -> bool {
        let listeners = self.reg.lock().unwrap().input_listeners.clone();
        for n in listeners {
            let Some(e) = self.by_name(&n) else { continue };
            if let Ok(v) = e.call("terminal_input", json!({"key": key, "text": text}), Some(Duration::from_millis(150))) {
                if v["consume"].as_bool().unwrap_or(false) {
                    return true;
                }
            }
        }
        false
    }

    /// Ask an extension for completions (answer arrives on the channel).
    pub fn autocomplete(&self, ext: &str, text: &str, cursor: usize) -> Option<Receiver<Result<Value, String>>> {
        let e = self.by_name(ext)?;
        Some(e.request("autocomplete", json!({"text": text, "cursor": cursor})).1)
    }

    pub fn to_component(&self, ext: &str, id: &str, key: &str, text: &str) {
        if let Some(e) = self.by_name(ext) {
            e.notify("component_input", json!({"id": id, "key": key, "text": text}));
        }
    }

    pub fn resized(&self, w: u16, h: u16) {
        {
            let mut s = self.size.lock().unwrap();
            if *s == (w, h) {
                return;
            }
            *s = (w, h);
        }
        for e in self.running() {
            e.notify("resize", json!({"width": w, "height": h}));
        }
    }

    pub fn theme_changed(&self) {
        let t = crate::theme::current().to_json();
        for e in self.running() {
            e.notify("theme", t.clone());
        }
    }

    pub fn names(&self) -> Vec<String> {
        self.running().iter().map(|e| e.name.clone()).collect()
    }
}

/// Lines from a string or an array of strings.
pub fn lines_of(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => s.lines().map(String::from).collect(),
        Value::Array(a) => a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.to_string())).collect(),
        _ => vec![],
    }
}

/// UI calls without a UI (print mode): dialogs get their "cancelled" answer.
fn no_ui(r: UiReq) {
    let p = &r.params;
    match r.method.as_str() {
        "notify" => crate::term::note(p["message"].as_str().unwrap_or("")),
        "confirm" => r.reply.ok(json!(false)),
        "get_editor_text" => r.reply.ok(json!("")),
        "get_tools_expanded" => r.reply.ok(json!(false)),
        "get_theme" => r.reply.ok(crate::theme::current().to_json()),
        "list_themes" => r.reply.ok(json!(crate::theme::list().into_iter().map(|t| t.0).collect::<Vec<_>>())),
        "select" | "input" | "editor" | "custom" => r.reply.ok(Value::Null),
        _ => r.reply.ok(json!(null)),
    }
}

/// Canonical key names: "ctrl+shift+k", "alt+enter", "f5", "a", "escape"…
pub fn normalize_key(k: &str) -> String {
    let k = k.trim().to_ascii_lowercase().replace("control", "ctrl").replace("option", "alt").replace("esc+", "escape+");
    let mut parts: Vec<&str> = k.split('+').filter(|s| !s.is_empty()).collect();
    let Some(last) = parts.pop() else { return String::new() };
    let last = match last {
        "esc" => "escape",
        "return" => "enter",
        "del" => "delete",
        "pgup" => "pageup",
        "pgdn" => "pagedown",
        "spacebar" => "space",
        x => x,
    };
    let mut mods: Vec<&str> = ["ctrl", "alt", "shift"].into_iter().filter(|m| parts.contains(m)).collect();
    mods.push(last);
    mods.join("+")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys() {
        assert_eq!(normalize_key("Shift+Ctrl+K"), "ctrl+shift+k");
        assert_eq!(normalize_key("esc"), "escape");
        assert_eq!(normalize_key("alt+Return"), "alt+enter");
    }
    #[test]
    fn lines() {
        assert_eq!(lines_of(&json!("a\nb")), vec!["a", "b"]);
        assert_eq!(lines_of(&json!(["x", "y"])), vec!["x", "y"]);
    }
}
