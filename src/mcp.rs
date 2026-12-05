//! MCP client: tools from Model Context Protocol servers, next to nib's own.
//!
//! Servers are listed like Claude Code's: `mcpServers` in ~/.config/nib/config.json, and a
//! project's `.mcp.json` once trusted (`/mcp trust`). Local servers run as programs that
//! speak JSON-RPC over stdin/stdout; remote ones over HTTP (the streamable transport, with
//! keys in headers). nib uses tools only: initialize, tools/list (and list_changed),
//! tools/call. A tool `t` of server `s` is offered to the model as `mcp__s__t`.

use crate::agent::{Ev, Level};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

const PROTOCOL: &str = "2025-06-18";

// ---------------------------------------------------------------- configuration

#[derive(Clone, PartialEq, Debug)]
pub enum Transport {
    Stdio { command: String, args: Vec<String>, env: Vec<(String, String)>, cwd: PathBuf },
    Http { url: String, headers: Vec<(String, String)> },
}

#[derive(Clone, PartialEq, Debug)]
pub struct Spec {
    pub name: String,
    /// Where it's listed: "config.json" or the project's .mcp.json path.
    pub source: String,
    pub transport: Transport,
    pub disabled: bool,
    /// From a project .mcp.json that hasn't been trusted.
    pub untrusted: bool,
}

/// `${VAR}` and `${VAR:-default}` from the environment.
fn expand(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('}') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let inner = &rest[i + 2..i + j];
        let (var, default) = match inner.split_once(":-") {
            Some((v, d)) => (v, Some(d)),
            None => (inner, None),
        };
        match std::env::var(var).ok().filter(|v| !v.is_empty()) {
            Some(v) => out.push_str(&v),
            None => out.push_str(default.unwrap_or("")),
        }
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out
}

fn pairs(v: &Value) -> Vec<(String, String)> {
    v.as_object()
        .map(|o| o.iter().map(|(k, v)| (k.clone(), expand(v.as_str().map(String::from).unwrap_or_else(|| v.to_string()).as_str()))).collect())
        .unwrap_or_default()
}

fn parse(name: &str, v: &Value, source: &str, cwd: &Path) -> Result<Spec, String> {
    let kind = v["type"].as_str().unwrap_or("");
    let transport = if let Some(url) = v["url"].as_str() {
        if kind == "sse" {
            return Err(format!("{name}: the old SSE transport isn't supported; most servers also take \"type\": \"http\" at their /mcp URL"));
        }
        Transport::Http { url: expand(url), headers: pairs(&v["headers"]) }
    } else if let Some(cmd) = v["command"].as_str() {
        Transport::Stdio {
            command: expand(cmd),
            args: v["args"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).map(expand).collect()).unwrap_or_default(),
            env: pairs(&v["env"]),
            cwd: v["cwd"].as_str().map(|c| cwd.join(expand(c))).unwrap_or_else(|| cwd.to_path_buf()),
        }
    } else {
        return Err(format!("{name}: needs a \"command\" (local server) or a \"url\" (remote server)"));
    };
    let disabled = v["disabled"].as_bool().unwrap_or(false) || v["enabled"].as_bool() == Some(false);
    Ok(Spec { name: name.to_string(), source: source.to_string(), transport, disabled, untrusted: false })
}

/// The project's .mcp.json: in the working directory or a parent, up to the git root.
pub fn project_file(cwd: &Path) -> Option<PathBuf> {
    let mut d = Some(cwd);
    while let Some(dir) = d {
        let f = dir.join(".mcp.json");
        if f.is_file() {
            return Some(f);
        }
        if dir.join(".git").exists() {
            return None;
        }
        d = dir.parent();
    }
    None
}

/// Every server listed, with problems in the lists.
pub fn specs(cwd: &Path) -> (Vec<Spec>, Vec<String>) {
    let mut out: Vec<Spec> = vec![];
    let mut problems = vec![];
    let cfg = crate::config::read_json("config.json").unwrap_or_default();
    let off: Vec<String> = cfg["mcp_disabled"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).map(String::from).collect()).unwrap_or_default();
    let user = cfg.get("mcpServers").or(cfg.get("mcp_servers")).and_then(|v| v.as_object()).cloned().unwrap_or_default();
    for (name, v) in &user {
        match parse(name, v, "config.json", cwd) {
            Ok(s) => out.push(s),
            Err(e) => problems.push(e),
        }
    }
    if let Some(f) = project_file(cwd) {
        let trusted = crate::ext::is_trusted(&f);
        let dir = f.parent().unwrap_or(cwd).to_path_buf();
        match std::fs::read_to_string(&f).map_err(|e| e.to_string()).and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| e.to_string())) {
            Ok(v) => {
                let list = v.get("mcpServers").and_then(|v| v.as_object()).cloned().unwrap_or_else(Map::new);
                for (name, v) in &list {
                    if out.iter().any(|s| &s.name == name) {
                        continue; // yours wins
                    }
                    match parse(name, v, &f.display().to_string(), &dir) {
                        Ok(mut s) => {
                            s.untrusted = !trusted;
                            out.push(s)
                        }
                        Err(e) => problems.push(e),
                    }
                }
            }
            Err(e) => problems.push(format!("{}: {e}", f.display())),
        }
    }
    for s in &mut out {
        if off.contains(&s.name) {
            s.disabled = true;
        }
    }
    (out, problems)
}

// ---------------------------------------------------------------- connections

type Pending = Mutex<HashMap<u64, Sender<Result<Value, String>>>>;

struct StdioConn {
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    pending: Pending,
    alive: AtomicBool,
    stderr: Mutex<VecDeque<String>>,
}

struct HttpConn {
    url: String,
    headers: Vec<(String, String)>,
    session: Mutex<Option<String>>,
    agent: ureq::Agent,
}

enum Conn {
    Stdio(StdioConn),
    Http(HttpConn),
}

fn rpc_result(v: Value) -> Result<Value, String> {
    if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
        return Err(e["message"].as_str().map(String::from).unwrap_or_else(|| e.to_string()));
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

impl StdioConn {
    fn send(&self, v: &Value) -> bool {
        let mut g = self.stdin.lock().unwrap();
        let Some(w) = g.as_mut() else { return false };
        let line = format!("{v}\n");
        if w.write_all(line.as_bytes()).and_then(|_| w.flush()).is_err() {
            *g = None;
            return false;
        }
        true
    }

    fn stderr_tail(&self) -> String {
        let q = self.stderr.lock().unwrap();
        q.iter().rev().take(6).rev().cloned().collect::<Vec<_>>().join("\n")
    }

    fn stop(&self) {
        self.alive.store(false, Ordering::Relaxed);
        *self.stdin.lock().unwrap() = None; // servers exit when their input closes
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_millis(500) {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            #[cfg(unix)]
            unsafe {
                // the whole group: npx and friends start the real server as a child
                libc::kill(-(c.id() as i32), libc::SIGTERM);
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl HttpConn {
    fn post(&self, body: &Value, id: Option<u64>) -> Result<Value, String> {
        let mut r = self
            .agent
            .post(&self.url)
            .set("content-type", "application/json")
            .set("accept", "application/json, text/event-stream")
            .set("mcp-protocol-version", PROTOCOL);
        for (k, v) in &self.headers {
            r = r.set(k, v);
        }
        if let Some(s) = self.session.lock().unwrap().clone() {
            r = r.set("mcp-session-id", &s);
        }
        let resp = match r.send_string(&body.to_string()) {
            Ok(resp) => resp,
            Err(ureq::Error::Status(code, resp)) => {
                let text: String = resp.into_string().unwrap_or_default().chars().take(300).collect();
                return Err(match code {
                    401 | 403 => format!("HTTP {code}: the server wants authorization; give it a key in \"headers\" (nib doesn't do OAuth sign-in yet)"),
                    _ => format!("HTTP {code}: {}", text.trim()),
                });
            }
            Err(e) => return Err(e.to_string()),
        };
        if let Some(s) = resp.header("mcp-session-id") {
            *self.session.lock().unwrap() = Some(s.to_string());
        }
        let Some(id) = id else { return Ok(Value::Null) };
        if resp.status() == 202 {
            return Ok(Value::Null);
        }
        if resp.content_type().starts_with("text/event-stream") {
            // read events until our answer arrives
            let mut data = String::new();
            for line in BufReader::new(resp.into_reader()).lines() {
                let line = line.map_err(|e| e.to_string())?;
                if let Some(d) = line.strip_prefix("data:") {
                    data.push_str(d.trim_start());
                } else if line.is_empty() && !data.is_empty() {
                    if let Ok(v) = serde_json::from_str::<Value>(&data) {
                        if v["id"].as_u64() == Some(id) && v.get("method").is_none() {
                            return rpc_result(v);
                        }
                    }
                    data.clear();
                }
            }
            return Err("the server closed the stream without answering".into());
        }
        let text = resp.into_string().map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_str(&text).map_err(|_| format!("not JSON: {}", text.chars().take(200).collect::<String>()))?;
        // a batch reply is possible in older servers
        let v = match v {
            Value::Array(a) => a.into_iter().find(|x| x["id"].as_u64() == Some(id)).unwrap_or(Value::Null),
            v => v,
        };
        rpc_result(v)
    }
}

/// Wait for an answer; `timeout` None waits until the user interrupts.
fn wait(rx: &Receiver<Result<Value, String>>, timeout: Option<Duration>, alive: &dyn Fn() -> bool) -> Result<Value, String> {
    let t0 = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(r) => return r,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("the server stopped".into()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if timeout.is_some_and(|t| t0.elapsed() >= t) {
            return Err("timed out".into());
        }
        if timeout.is_none() && crate::INTERRUPT.load(Ordering::Relaxed) {
            return Err("interrupted".into());
        }
        if !alive() {
            return Err("the server stopped".into());
        }
    }
}

// ---------------------------------------------------------------- servers

#[derive(Clone, Debug)]
pub struct Tool {
    pub server: String,
    /// What the model calls it: mcp__server__tool
    pub name: String,
    /// What the server calls it.
    pub remote: String,
    pub description: String,
    pub schema: Value,
    pub readonly: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Starting,
    Ready,
    Failed(String),
    Disabled,
    Untrusted,
}

pub struct Server {
    pub spec: Spec,
    status: Mutex<Status>,
    tools: Mutex<Vec<Tool>>,
    instructions: Mutex<String>,
    conn: Mutex<Option<Arc<Conn>>>,
    next_id: AtomicU64,
    stopped: AtomicBool,
}

/// Tool names may only use letters, digits, _ and -.
fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

pub fn tool_name(server: &str, tool: &str) -> String {
    let n = format!("mcp__{}__{}", clean(server), clean(tool));
    n.chars().take(64).collect()
}

impl Server {
    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }
    pub fn tools(&self) -> Vec<Tool> {
        self.tools.lock().unwrap().clone()
    }
    pub fn instructions(&self) -> String {
        self.instructions.lock().unwrap().clone()
    }

    fn conn(&self) -> Result<Arc<Conn>, String> {
        self.conn.lock().unwrap().clone().ok_or_else(|| format!("MCP server {} isn't running", self.spec.name))
    }

    fn request(&self, method: &str, params: Value, timeout: Option<Duration>) -> Result<Value, String> {
        let conn = self.conn()?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let (tx, rx) = mpsc::channel();
        let res = match &*conn {
            Conn::Stdio(c) => {
                c.pending.lock().unwrap().insert(id, tx);
                if !c.send(&msg) {
                    c.pending.lock().unwrap().remove(&id);
                    return Err(format!("MCP server {} isn't running", self.spec.name));
                }
                wait(&rx, timeout, &|| c.alive.load(Ordering::Relaxed))
            }
            Conn::Http(_) => {
                let c2 = conn.clone();
                std::thread::spawn(move || {
                    if let Conn::Http(h) = &*c2 {
                        let _ = tx.send(h.post(&msg, Some(id)));
                    }
                });
                wait(&rx, timeout, &|| true)
            }
        };
        if let Err(e) = &res {
            if let Conn::Stdio(c) = &*conn {
                c.pending.lock().unwrap().remove(&id);
            }
            if e == "interrupted" || e == "timed out" {
                self.notify("notifications/cancelled", json!({"requestId": id, "reason": e}));
            }
        }
        res
    }

    fn notify(&self, method: &str, params: Value) {
        let Ok(conn) = self.conn() else { return };
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        match &*conn {
            Conn::Stdio(c) => {
                c.send(&msg);
            }
            Conn::Http(h) => {
                let _ = h.post(&msg, None);
            }
        }
    }

    fn fail(&self, e: String) {
        let e = match self.conn.lock().unwrap().as_deref() {
            Some(Conn::Stdio(c)) if !c.stderr_tail().is_empty() => format!("{e}\n{}", c.stderr_tail()),
            _ => e,
        };
        *self.status.lock().unwrap() = Status::Failed(e);
        self.stop();
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(c) = self.conn.lock().unwrap().take() {
            if let Conn::Stdio(s) = &*c {
                s.stop();
            }
        }
        self.tools.lock().unwrap().clear();
    }

    fn list_tools(&self) -> Result<(), String> {
        let mut all = vec![];
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let r = self.request("tools/list", params, Some(Duration::from_secs(30)))?;
            for t in r["tools"].as_array().into_iter().flatten() {
                let Some(remote) = t["name"].as_str() else { continue };
                let mut schema = t["inputSchema"].clone();
                if !schema.is_object() {
                    schema = json!({"type": "object", "properties": {}});
                }
                let title = t["title"].as_str().or(t["annotations"]["title"].as_str()).unwrap_or("");
                let desc = t["description"].as_str().unwrap_or(title);
                all.push(Tool {
                    server: self.spec.name.clone(),
                    name: tool_name(&self.spec.name, remote),
                    remote: remote.to_string(),
                    description: desc.chars().take(2000).collect(),
                    schema,
                    readonly: t["annotations"]["readOnlyHint"].as_bool().unwrap_or(false),
                });
            }
            cursor = r["nextCursor"].as_str().map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        *self.tools.lock().unwrap() = all;
        Ok(())
    }
}

fn command(cmd: &str) -> Command {
    #[cfg(windows)]
    {
        // npx, uvx and friends are .cmd files, which only cmd.exe runs
        if Path::new(cmd).extension().is_none() {
            let exts = ["exe", "cmd", "bat"];
            let dirs = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
            for d in dirs {
                for e in exts {
                    let f = d.join(format!("{cmd}.{e}"));
                    if f.is_file() {
                        if e == "exe" {
                            return Command::new(f);
                        }
                        let mut c = Command::new("cmd");
                        c.arg("/C").arg(f);
                        return c;
                    }
                }
            }
        }
    }
    Command::new(cmd)
}

// ---------------------------------------------------------------- all servers

pub struct Mcp {
    servers: RwLock<Vec<Arc<Server>>>,
    /// Bumped when tools appear or go, so the agent refreshes its list.
    pub version: AtomicU64,
    pub problems: Mutex<Vec<String>>,
    ui: Mutex<Option<Sender<Ev>>>,
}

pub fn get() -> &'static Mcp {
    static M: OnceLock<Mcp> = OnceLock::new();
    M.get_or_init(|| Mcp { servers: RwLock::new(vec![]), version: AtomicU64::new(0), problems: Mutex::new(vec![]), ui: Mutex::new(None) })
}

impl Mcp {
    pub fn set_ui(&self, tx: Option<Sender<Ev>>) {
        *self.ui.lock().unwrap() = tx;
    }

    fn note(&self, level: Level, s: String) {
        match &*self.ui.lock().unwrap() {
            Some(tx) => {
                let _ = tx.send(Ev::Note(level, s));
            }
            None if level != Level::Dim => crate::term::warn(&s),
            None => {}
        }
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    pub fn servers(&self) -> Vec<Arc<Server>> {
        self.servers.read().unwrap().clone()
    }

    pub fn server(&self, name: &str) -> Option<Arc<Server>> {
        self.servers().into_iter().find(|s| s.spec.name == name)
    }

    /// Start, stop or restart servers so they match the lists (unchanged ones keep running).
    pub fn sync(&'static self, cwd: &Path) {
        let (specs, problems) = specs(cwd);
        *self.problems.lock().unwrap() = problems;
        let old = self.servers();
        let mut next = vec![];
        for spec in specs {
            if let Some(s) = old.iter().find(|s| s.spec == spec) {
                next.push(s.clone());
                continue;
            }
            next.push(self.launch(spec));
        }
        for s in &old {
            if !next.iter().any(|n| Arc::ptr_eq(n, s)) {
                s.stop();
            }
        }
        *self.servers.write().unwrap() = next;
        self.bump();
    }

    pub fn restart(&'static self, name: &str) -> bool {
        let Some(old) = self.server(name) else { return false };
        old.stop();
        let fresh = self.launch(old.spec.clone());
        let mut list = self.servers.write().unwrap();
        for s in list.iter_mut() {
            if Arc::ptr_eq(s, &old) {
                *s = fresh.clone();
            }
        }
        drop(list);
        self.bump();
        true
    }

    fn launch(&'static self, spec: Spec) -> Arc<Server> {
        let status = if spec.untrusted {
            Status::Untrusted
        } else if spec.disabled {
            Status::Disabled
        } else {
            Status::Starting
        };
        let s = Arc::new(Server {
            spec,
            status: Mutex::new(status.clone()),
            tools: Mutex::new(vec![]),
            instructions: Mutex::new(String::new()),
            conn: Mutex::new(None),
            next_id: AtomicU64::new(1),
            stopped: AtomicBool::new(false),
        });
        if status == Status::Starting {
            let sv = s.clone();
            std::thread::spawn(move || {
                let res = self.start(&sv);
                if sv.stopped.load(Ordering::Relaxed) {
                    // stopped (by /mcp or a reload) while starting: stay stopped, quietly
                    sv.stop();
                    return;
                }
                match res {
                    Ok(()) => *sv.status.lock().unwrap() = Status::Ready,
                    Err(e) => {
                        sv.fail(e.clone());
                        let first = e.lines().next().unwrap_or("").to_string();
                        self.note(Level::Warn, format!("MCP server {} didn't start: {first} (/mcp for details)", sv.spec.name));
                    }
                }
                self.bump();
            });
        }
        s
    }

    fn start(&'static self, s: &Arc<Server>) -> Result<(), String> {
        let conn = match &s.spec.transport {
            Transport::Stdio { command: cmd, args, env, cwd } => {
                let mut c = command(cmd);
                c.args(args).envs(env.iter().map(|(k, v)| (k, v))).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    c.process_group(0); // so Ctrl+C in the terminal doesn't reach it, and it can be stopped as a group
                }
                let mut child = c.spawn().map_err(|e| format!("couldn't run {cmd}: {e}"))?;
                let stdout = child.stdout.take().ok_or("no stdout")?;
                let stderr = child.stderr.take().ok_or("no stderr")?;
                let conn = Arc::new(Conn::Stdio(StdioConn {
                    stdin: Mutex::new(child.stdin.take()),
                    child: Mutex::new(Some(child)),
                    pending: Mutex::new(HashMap::new()),
                    alive: AtomicBool::new(true),
                    stderr: Mutex::new(VecDeque::new()),
                }));
                let ce = conn.clone();
                std::thread::spawn(move || {
                    if let Conn::Stdio(c) = &*ce {
                        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                            let mut q = c.stderr.lock().unwrap();
                            q.push_back(line);
                            while q.len() > 30 {
                                q.pop_front();
                            }
                        }
                    }
                });
                let (cr, sv) = (conn.clone(), Arc::downgrade(s));
                std::thread::spawn(move || {
                    let Conn::Stdio(c) = &*cr else { return };
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
                        let method = v["method"].as_str();
                        match (method, v.get("id")) {
                            (None, Some(id)) => {
                                if let Some(tx) = id.as_u64().and_then(|id| c.pending.lock().unwrap().remove(&id)) {
                                    let _ = tx.send(rpc_result(v.clone()));
                                }
                            }
                            (Some(m), Some(id)) => {
                                // a request from the server: nib offers no client features beyond ping
                                let reply = if m == "ping" {
                                    json!({"jsonrpc": "2.0", "id": id, "result": {}})
                                } else {
                                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("nib doesn't support {m}")}})
                                };
                                c.send(&reply);
                            }
                            (Some("notifications/tools/list_changed"), None) => {
                                if let Some(sv) = sv.upgrade() {
                                    std::thread::spawn(move || {
                                        if sv.list_tools().is_ok() {
                                            get().bump();
                                        }
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                    let was = c.alive.swap(false, Ordering::Relaxed);
                    for (_, tx) in c.pending.lock().unwrap().drain() {
                        let _ = tx.send(Err("the server stopped".into()));
                    }
                    if let Some(sv) = sv.upgrade() {
                        if was && sv.status() == Status::Ready {
                            std::thread::sleep(Duration::from_millis(50));
                            let tail = c.stderr_tail();
                            *sv.status.lock().unwrap() = Status::Failed(format!("stopped{}", if tail.is_empty() { String::new() } else { format!(":\n{tail}") }));
                            sv.tools.lock().unwrap().clear();
                            get().bump();
                            get().note(Level::Warn, format!("MCP server {} stopped (/mcp restart {} to start it again)", sv.spec.name, sv.spec.name));
                        }
                    }
                });
                conn
            }
            Transport::Http { url, headers } => Arc::new(Conn::Http(HttpConn {
                url: url.clone(),
                headers: headers.clone(),
                session: Mutex::new(None),
                agent: ureq::AgentBuilder::new()
                    .timeout_connect(Duration::from_secs(15))
                    .timeout_read(Duration::from_secs(600))
                    .user_agent(concat!("nib/", env!("CARGO_PKG_VERSION")))
                    .build(),
            })),
        };
        *s.conn.lock().unwrap() = Some(conn);
        // first runs of npx/uvx servers download packages: be patient
        let init = s.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL,
                "capabilities": {},
                "clientInfo": {"name": "nib", "version": env!("CARGO_PKG_VERSION")},
            }),
            Some(Duration::from_secs(120)),
        )?;
        *s.instructions.lock().unwrap() = init["instructions"].as_str().unwrap_or("").chars().take(2000).collect();
        s.notify("notifications/initialized", json!({}));
        if init["capabilities"].get("tools").is_some() || init["capabilities"].is_null() {
            s.list_tools()?;
        }
        Ok(())
    }

    pub fn stop_all(&self) {
        for s in std::mem::take(&mut *self.servers.write().unwrap()) {
            s.stop();
        }
        self.bump();
    }

    /// Wait until no server is still starting (for one-shot runs).
    pub fn wait_ready(&self, max: Duration) {
        let t0 = Instant::now();
        while t0.elapsed() < max && self.servers().iter().any(|s| s.status() == Status::Starting) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn tools(&self) -> Vec<Tool> {
        self.servers().iter().filter(|s| s.status() == Status::Ready).flat_map(|s| s.tools()).collect()
    }

    pub fn tool(&self, name: &str) -> Option<Tool> {
        if !name.starts_with("mcp__") {
            return None;
        }
        self.tools().into_iter().find(|t| t.name == name)
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.tools().iter().map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.schema})).collect()
    }

    /// Instructions servers gave, for the system prompt.
    pub fn prompt(&self) -> String {
        let mut s = String::new();
        for sv in self.servers().iter().filter(|s| s.status() == Status::Ready) {
            let i = sv.instructions();
            if !i.trim().is_empty() {
                s.push_str(&format!("\n## {} (tools mcp__{}__*)\n{}\n", sv.spec.name, clean(&sv.spec.name), i.trim()));
            }
        }
        if s.is_empty() {
            s
        } else {
            format!("\n# MCP servers\n{s}")
        }
    }

    /// Run a tool: (text for the model, is_error).
    pub fn call(&self, t: &Tool, input: &Value) -> Result<(String, bool), String> {
        let sv = self.server(&t.server).ok_or_else(|| format!("MCP server {} is gone", t.server))?;
        let args = if input.is_object() { input.clone() } else { json!({}) };
        let r = sv.request("tools/call", json!({"name": t.remote, "arguments": args}), None)?;
        Ok(result_text(&r))
    }
}

/// A tools/call result as text.
pub fn result_text(r: &Value) -> (String, bool) {
    let mut parts: Vec<String> = vec![];
    for c in r["content"].as_array().into_iter().flatten() {
        let p = match c["type"].as_str().unwrap_or("") {
            "text" => c["text"].as_str().unwrap_or("").to_string(),
            "image" => format!("[image: {}]", c["mimeType"].as_str().unwrap_or("?")),
            "audio" => format!("[audio: {}]", c["mimeType"].as_str().unwrap_or("?")),
            "resource_link" => format!("[resource {} {}]", c["name"].as_str().unwrap_or(""), c["uri"].as_str().unwrap_or("")),
            "resource" => match c["resource"]["text"].as_str() {
                Some(t) => t.to_string(),
                None => format!("[resource {}]", c["resource"]["uri"].as_str().unwrap_or("")),
            },
            _ => c.to_string(),
        };
        parts.push(p);
    }
    if parts.is_empty() && !r["structuredContent"].is_null() {
        parts.push(serde_json::to_string_pretty(&r["structuredContent"]).unwrap_or_default());
    }
    let mut text = parts.join("\n");
    const MAX: usize = 100_000;
    if text.len() > MAX {
        let cut: String = text.chars().take(MAX).collect();
        text = format!("{cut}\n… (cut: the tool returned {} characters)", text.chars().count());
    }
    (text, r["isError"].as_bool().unwrap_or(false))
}

/// "mcp__github__create_issue" → "github › create_issue", for display.
pub fn label(name: &str) -> Option<String> {
    let rest = name.strip_prefix("mcp__")?;
    let (s, t) = rest.split_once("__")?;
    Some(format!("{s} › {t}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_labels() {
        assert_eq!(tool_name("github", "create_issue"), "mcp__github__create_issue");
        assert_eq!(tool_name("my server", "a.b"), "mcp__my_server__a_b");
        assert!(tool_name("x", &"y".repeat(100)).len() <= 64);
        assert_eq!(label("mcp__github__create_issue").as_deref(), Some("github › create_issue"));
        assert_eq!(label("bash"), None);
    }

    #[test]
    fn config_entries() {
        std::env::set_var("NIB_MCP_TEST_KEY", "k123");
        let cwd = Path::new(".");
        let s = parse("gh", &json!({"type": "http", "url": "https://x/mcp", "headers": {"Authorization": "Bearer ${NIB_MCP_TEST_KEY}"}}), "config.json", cwd).unwrap();
        assert_eq!(s.transport, Transport::Http { url: "https://x/mcp".into(), headers: vec![("Authorization".into(), "Bearer k123".into())] });
        let s = parse("fs", &json!({"command": "npx", "args": ["-y", "pkg", "${NIB_MCP_NOPE:-/tmp}"]}), "config.json", cwd).unwrap();
        match s.transport {
            Transport::Stdio { command, args, .. } => {
                assert_eq!(command, "npx");
                assert_eq!(args, vec!["-y", "pkg", "/tmp"]);
            }
            _ => panic!(),
        }
        assert!(parse("old", &json!({"type": "sse", "url": "https://x/sse"}), "c", cwd).is_err());
        assert!(parse("none", &json!({}), "c", cwd).is_err());
        assert!(parse("off", &json!({"command": "x", "disabled": true}), "c", cwd).unwrap().disabled);
    }

    #[test]
    fn results() {
        let (t, e) = result_text(&json!({"content": [{"type": "text", "text": "hi"}, {"type": "image", "mimeType": "image/png", "data": ""}], "isError": true}));
        assert_eq!(t, "hi\n[image: image/png]");
        assert!(e);
        let (t, _) = result_text(&json!({"structuredContent": {"a": 1}}));
        assert!(t.contains("\"a\": 1"));
    }
}
