//! `nib --serve`: the same agent, driven from a browser on the LAN instead of the terminal.
//!
//! Deliberately tiny: a hand-rolled HTTP/1.1 server on std's TcpListener (no async runtime),
//! one embedded page, Server-Sent Events for agent → browser and plain POSTs for
//! browser → agent. The browser does all the rendering; the Pi only forwards events and
//! keeps a bounded replay buffer so a tab that (re)connects sees the conversation.
//!
//! Every request must carry the access token (`?t=…`), printed at startup and kept in
//! ~/.config/nib/serve_token so a bookmark keeps working.

use crate::agent::{Ev, Level, Mode, Status, EFFORTS};
use crate::host::In;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Set by Ctrl+C in serve mode: shut down.
pub static QUIT: AtomicBool = AtomicBool::new(false);

const PAGE: &str = include_str!("serve.html");
/// Replay buffer budget (approximate bytes of event text).
const HISTORY_BYTES: usize = 2 << 20;
const MAX_BODY: usize = 1 << 20;
/// Largest file that can be uploaded.
const MAX_UPLOAD: usize = 32 << 20;
const MAX_CLIENTS: usize = 16;

struct Hub {
    /// Transcript events, replayed to a tab when it connects.
    history: VecDeque<Value>,
    bytes: usize,
    clients: Vec<Sender<Arc<str>>>,
    /// The latest of each piece of state, sent on connect.
    status: Status,
    busy: Option<String>,
    commands: Vec<(String, String)>,
    suggestion: Option<String>,
    /// An open permission request (what "always" would allow) and where its answer goes.
    ask: Option<(String, Sender<Option<String>>)>,
}

struct Shared {
    hub: Mutex<Hub>,
    cmd_tx: Mutex<Option<Sender<In>>>,
    mode: Arc<AtomicU8>,
    effort: Arc<AtomicU8>,
    token: String,
}

impl Shared {
    fn status_json(&self, h: &Hub) -> Value {
        let s = &h.status;
        let effort = (self.effort.load(Ordering::Relaxed) as usize).min(EFFORTS.len() - 1);
        json!({"t": "status", "spec": s.spec, "ctx": s.ctx, "window": s.window, "cost": s.cost,
            "cost_note": s.cost_note, "key_ok": s.key_ok,
            "mode": Mode::from_u8(self.mode.load(Ordering::Relaxed)).name(), "effort": EFFORTS[effort]})
    }

    fn broadcast(&self, h: &mut Hub, v: &Value) {
        let line: Arc<str> = Arc::from(v.to_string());
        h.clients.retain(|c| c.send(line.clone()).is_ok());
    }

    fn send_cmd(&self, i: In) {
        if let Some(tx) = self.cmd_tx.lock().unwrap().as_ref() {
            let _ = tx.send(i);
        }
    }
}

fn approx_size(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len() + 8,
        Value::Array(a) => a.iter().map(approx_size).sum::<usize>() + 8,
        Value::Object(o) => o.iter().map(|(k, v)| k.len() + approx_size(v)).sum::<usize>() + 16,
        _ => 8,
    }
}

impl Hub {
    /// Add to the replay buffer, merging streamed text into the entry it continues.
    fn record(&mut self, v: Value) {
        let t = v["t"].as_str().unwrap_or("");
        if let Some(last) = self.history.back_mut() {
            let lt = last["t"].as_str().unwrap_or("");
            let merge = match t {
                "text" | "thinking" => lt == t,
                "output" => lt == "output",
                "draft" => lt == "draft" && last["id"] == v["id"],
                _ => false,
            };
            if merge {
                let before = approx_size(last);
                if t == "text" || t == "thinking" {
                    let add = v["s"].as_str().unwrap_or("");
                    if let Some(Value::String(s)) = last.get_mut("s") {
                        s.push_str(add);
                    }
                } else {
                    *last = v;
                }
                self.bytes = self.bytes.saturating_sub(before) + approx_size(self.history.back().unwrap());
                self.trim();
                return;
            }
        }
        self.bytes += approx_size(&v);
        self.history.push_back(v);
        self.trim();
    }

    fn trim(&mut self) {
        while self.bytes > HISTORY_BYTES && self.history.len() > 1 {
            if let Some(v) = self.history.pop_front() {
                self.bytes = self.bytes.saturating_sub(approx_size(&v));
            }
        }
    }
}

fn level(l: Level) -> &'static str {
    match l {
        Level::Dim => "dim",
        Level::Info => "info",
        Level::Warn => "warn",
        Level::Error => "error",
    }
}

fn pairs(items: &[(String, String)]) -> Value {
    json!(items.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>())
}

/// Route one agent event: into the replay buffer and/or out to the open tabs.
fn on_event(sh: &Shared, ev: Ev) {
    let mut h = sh.hub.lock().unwrap();
    // (event, keep it for replay)
    let (v, keep) = match ev {
        Ev::Text(s) => (json!({"t": "text", "s": s}), true),
        Ev::Thinking(s) => (json!({"t": "thinking", "s": s}), true),
        Ev::BlockEnd => (json!({"t": "blockend"}), true),
        Ev::Busy(l) => {
            h.busy = l.clone();
            (json!({"t": "busy", "s": l}), false)
        }
        Ev::Tool { header, preview } => (json!({"t": "tool", "header": header, "preview": preview}), true),
        Ev::ToolDraft { id, header, body } => (json!({"t": "draft", "id": id, "header": header, "body": body}), true),
        Ev::DraftDone(id) => (json!({"t": "draftdone", "id": id}), true),
        Ev::ToolDone { summary, error } => (json!({"t": "tooldone", "s": summary, "error": error}), true),
        Ev::ToolOutput(s) => (json!({"t": "output", "s": s}), true),
        Ev::Commands(c) => {
            h.commands = c;
            (json!({"t": "commands", "items": pairs(&h.commands)}), false)
        }
        Ev::Note(l, s) => (json!({"t": "note", "level": level(l), "s": s}), true),
        Ev::User(s) => (json!({"t": "user", "s": s}), true),
        Ev::Status(s) => {
            h.status = s;
            (sh.status_json(&h), false)
        }
        Ev::Ask { always, reply } => {
            // a new request replaces (denies) any one still open
            if let Some((_, old)) = h.ask.take() {
                let _ = old.send(Some("n".into()));
            }
            h.ask = Some((always.clone(), reply));
            (json!({"t": "ask", "always": always}), false)
        }
        Ev::Pick { title, items } | Ev::ThemePick { title, items } => (json!({"t": "pick", "title": title, "items": pairs(&items)}), false),
        Ev::Input { title, secret, prefix } => (json!({"t": "input", "title": title, "secret": secret, "prefix": prefix}), false),
        Ev::Clear => {
            h.history.clear();
            h.bytes = 0;
            h.suggestion = None;
            (json!({"t": "clear"}), false)
        }
        Ev::Suggest(s) => {
            h.suggestion = s.clone();
            (json!({"t": "suggest", "s": s}), false)
        }
        Ev::TurnEnd(s) => (json!({"t": "turnend", "s": s}), true),
        Ev::Ui(r) => {
            let p = &r.params;
            match r.method.as_str() {
                "notify" => {
                    let l = match p["level"].as_str() {
                        Some("error") => "error",
                        Some("warning" | "warn") => "warn",
                        _ => "info",
                    };
                    (json!({"t": "note", "level": l, "s": p["message"].as_str().unwrap_or("")}), true)
                }
                "append_entry" => (json!({"t": "custom", "s": crate::host::lines_of(&p["lines"]).join("\n")}), true),
                // dialogs and components aren't drawn in the browser (yet): they're cancelled
                "select" | "confirm" | "input" | "editor" | "custom" => {
                    r.reply.ok(Value::Null);
                    return;
                }
                "get_editor_text" => {
                    r.reply.ok(json!(""));
                    return;
                }
                "get_tools_expanded" => {
                    r.reply.ok(json!(false));
                    return;
                }
                "list_themes" | "set_theme" => {
                    r.reply.err("not available in the web UI");
                    return;
                }
                _ => return,
            }
        }
        Ev::ExtGone(_) | Ev::Theme => return,
        Ev::ToolDisplay { call, result } => (json!({"t": "tooldisplay", "call": call, "result": result}), true),
        Ev::Panel { title, text } => (json!({"t": "panel", "title": title, "s": text}), false),
        Ev::Custom(s) => (json!({"t": "custom", "s": s}), true),
    };
    sh.broadcast(&mut h, &v);
    if keep {
        h.record(v);
    }
}

// ---------------------------------------------------------------- HTTP

pub struct Req {
    pub method: String,
    pub path: String,
    pub query: String,
    pub body: Vec<u8>,
    pub authed: bool,
}

fn read_req(s: &mut BufReader<TcpStream>, token: &str) -> Option<Req> {
    let mut line = String::new();
    s.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut len = 0usize;
    let mut total = 0;
    loop {
        let mut h = String::new();
        if s.read_line(&mut h).ok()? == 0 {
            return None;
        }
        total += h.len();
        if total > 64 * 1024 {
            return None;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().ok()?;
            }
        }
    }
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let authed = param(query, "t").is_some_and(|t| same(&t, token));
    if len > if authed && path == "/upload" { MAX_UPLOAD } else { MAX_BODY } {
        return None;
    }
    let mut body = vec![0; len];
    s.read_exact(&mut body).ok()?;
    Some(Req { method, path: path.to_string(), query: query.to_string(), body, authed })
}

pub fn param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| v.to_string())
    })
}

pub fn respond(s: &mut TcpStream, code: &str, ctype: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {code}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = s.write_all(head.as_bytes()).and_then(|_| s.write_all(body)).and_then(|_| s.flush());
}

/// Constant-time-ish compare, so the token can't be guessed a byte at a time.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Read a request from a new connection; returns it and where the response goes.
pub fn accept(stream: TcpStream, token: &str) -> Option<(Req, TcpStream)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let mut r = BufReader::new(stream.try_clone().ok()?);
    Some((read_req(&mut r, token)?, stream))
}

fn handle(sh: Arc<Shared>, stream: TcpStream) {
    let Some((req, mut w)) = accept(stream, &sh.token) else { return };
    let authed = req.authed;
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") if authed => respond(&mut w, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes()),
        ("GET", "/") => respond(&mut w, "403 Forbidden", "text/plain", b"nib: open the link nib printed (it carries the access token)\n"),
        ("GET", "/events") if authed => events(sh, w),
        ("POST", "/in") if authed => {
            let v: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            input(&sh, &v);
            respond(&mut w, "204 No Content", "text/plain", b"");
        }
        ("POST", "/upload") if authed => {
            crate::paste::upload(&mut w, &req.query, &req.body);
        }
        (_, "/events" | "/in" | "/upload") => respond(&mut w, "403 Forbidden", "text/plain", b"bad token\n"),
        _ => respond(&mut w, "404 Not Found", "text/plain", b"not found\n"),
    }
}

/// One Server-Sent Events stream: replay, then live events until the tab goes away.
fn events(sh: Arc<Shared>, mut w: TcpStream) {
    let _ = w.set_write_timeout(Some(Duration::from_secs(30)));
    let (tx, rx) = mpsc::channel::<Arc<str>>();
    let mut out = String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nX-Accel-Buffering: no\r\n\r\n");
    {
        let mut h = sh.hub.lock().unwrap();
        if h.clients.len() >= MAX_CLIENTS {
            drop(h);
            return respond(&mut w, "503 Service Unavailable", "text/plain", b"too many tabs\n");
        }
        let mut push = |v: &Value| {
            out.push_str("data: ");
            out.push_str(&v.to_string());
            out.push_str("\n\n");
        };
        push(&json!({"t": "reset", "version": crate::update::VERSION}));
        for v in &h.history {
            push(v);
        }
        push(&sh.status_json(&h));
        push(&json!({"t": "busy", "s": h.busy}));
        push(&json!({"t": "commands", "items": pairs(&h.commands)}));
        push(&json!({"t": "suggest", "s": h.suggestion}));
        if let Some((always, _)) = &h.ask {
            push(&json!({"t": "ask", "always": always}));
        }
        h.clients.push(tx);
    }
    if w.write_all(out.as_bytes()).is_err() {
        return;
    }
    drop(out);
    loop {
        match rx.recv_timeout(Duration::from_secs(20)) {
            Ok(first) => {
                // send whatever else is queued in the same write
                let mut buf = format!("data: {first}\n\n");
                while let Ok(more) = rx.try_recv() {
                    buf.push_str("data: ");
                    buf.push_str(&more);
                    buf.push_str("\n\n");
                    if buf.len() > 256 * 1024 {
                        break;
                    }
                }
                if w.write_all(buf.as_bytes()).and_then(|_| w.flush()).is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if w.write_all(b": keepalive\n\n").and_then(|_| w.flush()).is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// What a tab sent: {"t": "line" | "answer" | "interrupt" | "mode" | "effort", ...}
fn input(sh: &Shared, v: &Value) {
    match v["t"].as_str().unwrap_or("") {
        "line" => {
            let s = v["s"].as_str().unwrap_or("").trim().to_string();
            if !s.is_empty() {
                sh.send_cmd(In::Line(s));
            }
        }
        "answer" => {
            let mut h = sh.hub.lock().unwrap();
            if let Some((_, reply)) = h.ask.take() {
                // null = Esc in the terminal: deny and stop the turn
                let _ = reply.send(v["s"].as_str().map(String::from));
                sh.broadcast(&mut h, &json!({"t": "answered"}));
            }
        }
        "interrupt" => {
            crate::INTERRUPT.store(true, Ordering::Relaxed);
            let mut h = sh.hub.lock().unwrap();
            if let Some((_, reply)) = h.ask.take() {
                let _ = reply.send(None);
                sh.broadcast(&mut h, &json!({"t": "answered"}));
            }
        }
        "mode" => {
            let m = Mode::from_u8(sh.mode.load(Ordering::Relaxed)).next();
            sh.mode.store(m as u8, Ordering::Relaxed);
            let mut h = sh.hub.lock().unwrap();
            let st = sh.status_json(&h);
            sh.broadcast(&mut h, &st);
        }
        "effort" => {
            let e = (sh.effort.load(Ordering::Relaxed) + 1) % EFFORTS.len() as u8;
            sh.effort.store(e, Ordering::Relaxed);
            let _ = crate::config::edit_config(|c| {
                c.insert("effort".into(), json!(EFFORTS[e as usize]));
            });
            let mut h = sh.hub.lock().unwrap();
            let st = sh.status_json(&h);
            sh.broadcast(&mut h, &st);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------- startup

/// The saved token, or a new random one.
fn token() -> String {
    let path = crate::config::config_dir().join("serve_token");
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim();
        if t.len() >= 16 && t.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return t.to_string();
        }
    }
    let t = random_token();
    let _ = std::fs::create_dir_all(crate::config::config_dir());
    let _ = std::fs::write(&path, &t);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    t
}

pub fn random_token() -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    let mut seed = [0u8; 32];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut seed);
    }
    h.update(seed);
    h.update(format!("{:?}{}{:p}", std::time::SystemTime::now(), std::process::id(), &seed));
    // RandomState is seeded from the OS on every platform
    let rs = std::collections::hash_map::RandomState::new();
    h.update(std::hash::BuildHasher::hash_one(&rs, 0u8).to_le_bytes());
    h.finalize().iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// This machine's address on the LAN (no packet is sent).
pub fn lan_ip() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

/// Serve until Ctrl+C. Takes over the main thread in place of the TUI.
pub fn run(addr: &str, rx: Receiver<Ev>, cmd_tx: Sender<In>, mode: Arc<AtomicU8>, effort: Arc<AtomicU8>) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    let local = listener.local_addr()?;
    let token = token();
    let host = if local.ip().is_unspecified() { lan_ip().unwrap_or_else(|| "localhost".into()) } else { local.ip().to_string() };
    println!("nib is serving on http://{host}:{}/?t={token}", local.port());
    println!("(anyone with this link can run commands on this machine as you · Ctrl+C to stop)");

    let sh = Arc::new(Shared {
        hub: Mutex::new(Hub { history: VecDeque::new(), bytes: 0, clients: vec![], status: Status::default(), busy: None, commands: vec![], suggestion: None, ask: None }),
        cmd_tx: Mutex::new(Some(cmd_tx)),
        mode,
        effort,
        token,
    });
    {
        let sh = sh.clone();
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let sh = sh.clone();
                // small stacks: these threads only shuffle bytes
                let _ = std::thread::Builder::new().stack_size(64 * 1024).spawn(move || handle(sh, s));
            }
        });
    }
    while !QUIT.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(ev) => on_event(&sh, ev),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // let the agent thread finish: no more input, deny anything it's waiting on
    sh.cmd_tx.lock().unwrap().take();
    let mut h = sh.hub.lock().unwrap();
    if let Some((_, reply)) = h.ask.take() {
        let _ = reply.send(None);
    }
    h.clients.clear();
    Ok(())
}
