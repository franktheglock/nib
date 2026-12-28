//! Model backends: Anthropic Messages API (native) and OpenAI-compatible Chat Completions.
//! The conversation is always stored in Anthropic's content-block format; the OpenAI
//! backend translates on the way out and on the way back.

use crate::config::{claude_fallback_ok, claude_modern, Kind, Provider};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Default, Clone, Copy, Debug)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Server-side web searches (billed per search).
    pub searches: u64,
    /// Cost the provider reported for this request (OpenRouter).
    pub reported: Option<f64>,
    /// Wall-clock seconds the request took (for pricing local models by energy).
    pub secs: f64,
}

impl Usage {
    pub fn context(&self) -> u64 {
        self.input + self.cache_read + self.cache_write + self.output
    }
}

#[derive(Debug, PartialEq)]
pub enum Stop {
    EndTurn,
    ToolUse,
    MaxTokens,
    PauseTurn,
    Refusal(String),
    Other(String),
}

pub struct Turn {
    pub content: Vec<Value>,
    pub stop: Stop,
    pub usage: Usage,
    pub model: String,
    /// tool_use ids whose streamed input was not valid JSON, with the raw text.
    pub invalid: Vec<(String, String)>,
}

pub enum LlmErr {
    Interrupted,
    Fatal(String),
}

/// Where streamed output goes (implemented by the agent's UI).
pub trait Sink {
    fn text(&mut self, s: &str);
    fn thinking(&mut self, s: &str);
    fn block_end(&mut self);
    /// Something is happening that has no visible output yet (e.g. a tool input is streaming).
    fn status(&mut self, label: &str);
    fn notice(&mut self, s: &str);
    fn server_tool(&mut self, name: &str, input: &Value);
    /// A tool call's input so far, while the model is still writing it.
    fn tool_input(&mut self, _id: &str, _name: &str, _raw: &str) {}
}

#[derive(Clone, Copy)]
pub struct Req<'a> {
    pub provider: &'a Provider,
    /// The conversation's id, for providers that route by session (`{session}` in a header).
    pub session: &'a str,
    pub model: &'a str,
    pub system: &'a str,
    pub messages: &'a [Value],
    pub tools: &'a [Value],
    pub effort: Option<&'a str>,
    pub max_tokens: u64,
    pub web: bool,
    pub no_tools: bool,
    /// Set for requests nobody is waiting on: give up as soon as this returns true, and don't retry.
    pub cancel: Option<&'a dyn Fn() -> bool>,
}

pub fn send(req: &Req, sink: &mut dyn Sink) -> Result<Turn, LlmErr> {
    if req.provider.headers.iter().any(|(_, v)| v.contains("{session}")) {
        let mut p = req.provider.clone();
        for (_, v) in p.headers.iter_mut() {
            *v = v.replace("{session}", req.session);
        }
        p.headers.retain(|(_, v)| !v.is_empty());
        return send_inner(&Req { provider: &p, ..*req }, sink);
    }
    send_inner(req, sink)
}

fn send_inner(req: &Req, sink: &mut dyn Sink) -> Result<Turn, LlmErr> {
    let t0 = std::time::Instant::now();
    let go = |hide: bool, sink: &mut dyn Sink| match req.provider.kind {
        Kind::Anthropic => anthropic(req, hide, sink),
        Kind::OpenAi => openai(req, hide, sink),
    };
    // Images stay in the conversation, so a model that refuses them would refuse every request
    // from then on: leave them out for it instead.
    static BLIND: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(vec![]);
    let spec = format!("{}:{}", req.provider.name, req.model);
    let images = crate::scratch::has_images(req.messages);
    let hide = images && BLIND.lock().unwrap().contains(&spec);
    let mut res = go(hide, sink);
    if let Err(LlmErr::Fatal(m)) = &res {
        if images && !hide && image_refused(m) {
            sink.notice(&format!("the images were refused ({}); sending without them", crate::term::clip(m, 160)));
            // Claude models can all see, so there it's about these particular images
            if req.provider.kind == Kind::OpenAi {
                BLIND.lock().unwrap().push(spec);
            }
            res = go(true, sink);
        }
    }
    let mut turn = res?;
    // llama.cpp reports exact prompt-processing + generation time; otherwise use wall time.
    if turn.usage.secs <= 0.0 {
        turn.usage.secs = t0.elapsed().as_secs_f64();
    }
    Ok(turn)
}

/// Whether an error on a request with images is about the images.
fn image_refused(msg: &str) -> bool {
    let m = msg.to_lowercase();
    ["image", "vision", "multimodal", "mmproj", "must be a string"].iter().any(|w| m.contains(w))
}

// ---------------------------------------------------------------- transport

enum Ev {
    Line(String),
    Fail { status: Option<u16>, retry_after: Option<u64>, msg: String },
    End,
}

pub fn http() -> &'static ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(20))
            .timeout_read(Duration::from_secs(600))
            .user_agent(concat!("nib/", env!("CARGO_PKG_VERSION")))
            .build()
    })
}

/// The request body as JSON text, with the conversation serialized straight into it
/// rather than first copied into the `Value` tree (it is the largest thing in memory).
fn with_messages<T: serde::Serialize + ?Sized>(head: Value, messages: &T) -> String {
    let mut out = head.to_string().into_bytes();
    out.pop(); // the closing brace
    if out.len() > 1 {
        out.push(b',');
    }
    out.extend_from_slice(b"\"messages\":");
    let _ = serde_json::to_writer(&mut out, messages);
    out.push(b'}');
    String::from_utf8(out).unwrap_or_default()
}

/// POST and stream the response body line by line from a background thread,
/// so the caller can stay responsive to Ctrl-C.
fn post_lines(url: String, headers: Vec<(String, String)>, body: std::sync::Arc<String>) -> Receiver<Ev> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut r = http().post(&url);
        for (k, v) in &headers {
            r = r.set(k, v);
        }
        match r.send_string(&body) {
            Ok(resp) => {
                let mut rd = BufReader::new(resp.into_reader());
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match rd.read_until(b'\n', &mut buf) {
                        Ok(0) => break,
                        Ok(_) => {
                            let s = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                            if tx.send(Ev::Line(s)).is_err() {
                                return;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Ev::Fail { status: None, retry_after: None, msg: format!("stream: {e}") });
                            return;
                        }
                    }
                }
                let _ = tx.send(Ev::End);
            }
            Err(ureq::Error::Status(code, resp)) => {
                let retry_after = resp.header("retry-after").and_then(|v| v.trim().parse().ok());
                let text = resp.into_string().unwrap_or_default();
                let msg = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v.pointer("/error/message").or_else(|| v.get("message")).and_then(|m| m.as_str()).map(String::from)
                    })
                    .unwrap_or(text);
                let _ = tx.send(Ev::Fail { status: Some(code), retry_after, msg });
            }
            Err(e) => {
                let _ = tx.send(Ev::Fail { status: None, retry_after: None, msg: e.to_string() });
            }
        }
    });
    rx
}

enum Attempt {
    Retry { after: Option<u64>, msg: String },
    Stop(LlmErr),
}

fn interrupted() -> bool {
    crate::INTERRUPT.load(Ordering::Relaxed)
}

fn sleep_interruptible(secs: u64) -> bool {
    for _ in 0..secs * 10 {
        if interrupted() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

/// Run one streamed request with retries for transient failures (only before any output).
#[allow(clippy::too_many_arguments)]
fn stream<T>(
    url: &str,
    headers: &[(String, String)],
    body: String,
    cancel: Option<&dyn Fn() -> bool>,
    sink: &mut dyn Sink,
    mut on_line: impl FnMut(&str, &mut dyn Sink) -> Result<bool, Attempt>,
    mut finish: impl FnMut() -> T,
    mut reset: impl FnMut(),
) -> Result<T, LlmErr> {
    // shared with each attempt's reader thread instead of copied
    let body = std::sync::Arc::new(body);
    const MAX: u32 = 6;
    let mut attempt = 0;
    loop {
        attempt += 1;
        reset();
        let rx = post_lines(url.to_string(), headers.to_vec(), body.clone());
        let outcome: Result<(), Attempt> = loop {
            if interrupted() || cancel.is_some_and(|c| c()) {
                break Err(Attempt::Stop(LlmErr::Interrupted));
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) | Ok(Ev::End) => break Ok(()),
                Ok(Ev::Line(l)) => match on_line(&l, sink) {
                    Ok(true) => break Ok(()),
                    Ok(false) => {}
                    Err(a) => break Err(a),
                },
                Ok(Ev::Fail { status, retry_after, msg }) => {
                    let label = status.map(|s| format!("HTTP {s}: ")).unwrap_or_default();
                    let retryable = matches!(status, None | Some(408 | 409 | 429 | 500 | 502 | 503 | 504 | 529));
                    break Err(if retryable {
                        Attempt::Retry { after: retry_after, msg: format!("{label}{msg}") }
                    } else {
                        Attempt::Stop(LlmErr::Fatal(format!("{label}{msg}")))
                    });
                }
            }
        };
        match outcome {
            Ok(()) => return Ok(finish()),
            Err(Attempt::Stop(e)) => return Err(e),
            Err(Attempt::Retry { after, msg }) => {
                // llama.cpp reports a model without vision as a server error; retrying won't help
                if attempt >= MAX || cancel.is_some() || msg.contains("image input is not supported") {
                    return Err(LlmErr::Fatal(msg));
                }
                let wait = after.unwrap_or(1 << attempt).min(60);
                sink.notice(&format!("⟳ {} — retrying in {wait}s ({attempt}/{})", crate::term::clip(&msg, 120), MAX - 1));
                if !sleep_interruptible(wait) {
                    return Err(LlmErr::Interrupted);
                }
            }
        }
    }
}

/// A tool call's id, made safe (and made up when the server sends none).
fn call_id(id: &str, n: usize) -> String {
    let id: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
    if id.is_empty() {
        format!("call_{}_{n}", std::process::id())
    } else {
        id
    }
}

fn strict_input(raw: &str) -> Result<Value, ()> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v) if v.is_object() => Ok(v),
        _ => Err(()),
    }
}

// ---------------------------------------------------------------- Anthropic

fn anthropic_headers(p: &Provider) -> Result<Vec<(String, String)>, LlmErr> {
    let mut h = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("anthropic-version".to_string(), "2026-10-21".to_string()),
    ];
    if let Some(k) = p.api_key() {
        h.push(("x-api-key".into(), k));
    } else if let Ok(t) = std::env::var("ANTHROPIC_AUTH_TOKEN") {
        h.push(("authorization".into(), format!("Bearer {t}")));
    } else {
        return Err(LlmErr::Fatal("no API key: set ANTHROPIC_API_KEY".into()));
    }
    h.extend(p.headers.iter().cloned());
    Ok(h)
}

fn anthropic_base(p: &Provider) -> String {
    if p.name == "anthropic" {
        if let Ok(b) = std::env::var("ANTHROPIC_BASE_URL") {
            return b.trim_end_matches('/').to_string();
        }
    }
    p.base_url.clone()
}

fn anthropic(req: &Req, hide_images: bool, sink: &mut dyn Sink) -> Result<Turn, LlmErr> {
    let modern = claude_modern(req.model);
    let mut tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            let mut t = t.clone();
            t["eager_input_streaming"] = json!(true);
            t
        })
        .collect();
    if req.web && modern {
        tools.push(json!({"type": "web_search_20260209", "name": "web_search"}));
        tools.push(json!({"type": "web_fetch_20260209", "name": "web_fetch"}));
    }
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_tokens,
        "stream": true,
        "system": [{"type": "text", "text": req.system}],
        "tools": tools,
        "cache_control": {"type": "ephemeral"},
    });
    if req.no_tools {
        body["tool_choice"] = json!({"type": "none"});
    }
    // effort "none": no thinking (quick side requests like auto mode's safety check)
    if modern && req.effort != Some("none") {
        body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        if let Some(e) = req.effort {
            body["output_config"] = json!({ "effort": e });
        }
    }
    let mut headers = anthropic_headers(req.provider)?;
    if claude_fallback_ok(req.model) && req.provider.name == "anthropic" {
        body["fallbacks"] = json!("default");
        headers.push(("anthropic-beta".into(), "server-side-fallback-2026-07-01".into()));
    }
    if let Some(Value::Object(x)) = &req.provider.extra_body {
        for (k, v) in x {
            body[k] = v.clone();
        }
    }
    let url = format!("{}/v1/messages", anthropic_base(req.provider));

    use std::cell::RefCell;
    #[derive(Default)]
    struct St {
        blocks: Vec<Value>,
        partial: Vec<Option<String>>,
        stop: Option<String>,
        stop_details: Value,
        usage: Usage,
        model: String,
        invalid: Vec<(String, String)>,
    }
    let st = RefCell::new(St::default());

    let on_line = |line: &str, sink: &mut dyn Sink| -> Result<bool, Attempt> {
        let Some(data) = line.strip_prefix("data:") else { return Ok(false) };
        let Ok(v) = serde_json::from_str::<Value>(data.trim()) else { return Ok(false) };
        let mut s = st.borrow_mut();
        let idx = v["index"].as_u64().unwrap_or(0) as usize;
        match v["type"].as_str().unwrap_or("") {
            "message_start" => {
                s.model = v.pointer("/message/model").and_then(|m| m.as_str()).unwrap_or("").to_string();
                read_usage(&v["message"]["usage"], &mut s.usage);
            }
            "content_block_start" => {
                let block = v["content_block"].clone();
                while s.blocks.len() <= idx {
                    s.blocks.push(Value::Null);
                    s.partial.push(None);
                }
                match block["type"].as_str().unwrap_or("") {
                    "text" => {
                        if let Some(t) = block["text"].as_str().filter(|t| !t.is_empty()) {
                            sink.text(t);
                        }
                    }
                    "tool_use" => {
                        s.partial[idx] = Some(String::new());
                        sink.status(&format!("preparing {}", block["name"].as_str().unwrap_or("tool")));
                    }
                    "server_tool_use" => {
                        s.partial[idx] = Some(String::new());
                    }
                    "fallback" => sink.notice(&format!(
                        "↪ {} declined this request; {} is continuing",
                        block.pointer("/from/model").and_then(|m| m.as_str()).unwrap_or("model"),
                        block.pointer("/to/model").and_then(|m| m.as_str()).unwrap_or("fallback model"),
                    )),
                    _ => {}
                }
                s.blocks[idx] = block;
            }
            "content_block_delta" => {
                if idx >= s.blocks.len() {
                    return Ok(false);
                }
                let d = &v["delta"];
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        let t = d["text"].as_str().unwrap_or("");
                        append(&mut s.blocks[idx], "text", t);
                        sink.text(t);
                    }
                    "thinking_delta" => {
                        let t = d["thinking"].as_str().unwrap_or("");
                        append(&mut s.blocks[idx], "thinking", t);
                        sink.thinking(t);
                    }
                    "signature_delta" => {
                        let t = d["signature"].as_str().unwrap_or("");
                        append(&mut s.blocks[idx], "signature", t);
                    }
                    "input_json_delta" => {
                        if let Some(p) = s.partial[idx].as_mut() {
                            p.push_str(d["partial_json"].as_str().unwrap_or(""));
                        }
                        let b = &s.blocks[idx];
                        if let (Some(p), true) = (&s.partial[idx], b["type"] == "tool_use") {
                            sink.tool_input(b["id"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""), p);
                        }
                    }
                    "citations_delta" => {
                        let b = &mut s.blocks[idx];
                        if !b["citations"].is_array() {
                            b["citations"] = json!([]);
                        }
                        b["citations"].as_array_mut().unwrap().push(d["citation"].clone());
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if idx < s.blocks.len() {
                    if let Some(raw) = s.partial[idx].take() {
                        let kind = s.blocks[idx]["type"].as_str().unwrap_or("").to_string();
                        match strict_input(&raw) {
                            Ok(input) => s.blocks[idx]["input"] = input,
                            Err(()) => {
                                s.blocks[idx]["input"] = json!({});
                                let id = s.blocks[idx]["id"].as_str().unwrap_or("").to_string();
                                s.invalid.push((id, raw));
                            }
                        }
                        if kind == "server_tool_use" {
                            let b = s.blocks[idx].clone();
                            sink.server_tool(b["name"].as_str().unwrap_or("?"), &b["input"]);
                        }
                    }
                }
                sink.block_end();
            }
            "message_delta" => {
                if let Some(r) = v.pointer("/delta/stop_reason").and_then(|r| r.as_str()) {
                    s.stop = Some(r.to_string());
                }
                s.stop_details = v.pointer("/delta/stop_details").cloned().unwrap_or(Value::Null);
                read_usage(&v["usage"], &mut s.usage);
            }
            "message_stop" => return Ok(true),
            "error" => {
                let kind = v.pointer("/error/type").and_then(|t| t.as_str()).unwrap_or("error");
                let msg = format!("{kind}: {}", v.pointer("/error/message").and_then(|t| t.as_str()).unwrap_or(""));
                let nothing_yet = s.blocks.is_empty();
                return Err(if nothing_yet && matches!(kind, "overloaded_error" | "api_error" | "rate_limit_error") {
                    Attempt::Retry { after: None, msg }
                } else {
                    Attempt::Stop(LlmErr::Fatal(msg))
                });
            }
            _ => {}
        }
        Ok(false)
    };

    stream(&url, &headers, with_messages(body, &AnthropicMessages { messages: req.messages, hide_images }), req.cancel, sink, on_line, || (), || *st.borrow_mut() = St::default())?;
    let s = st.into_inner();
    if s.stop.is_none() {
        return Err(LlmErr::Fatal("stream ended early (connection dropped)".into()));
    }
    let stop = match s.stop.as_deref().unwrap_or("") {
        "end_turn" | "stop_sequence" => Stop::EndTurn,
        "tool_use" => Stop::ToolUse,
        "max_tokens" => Stop::MaxTokens,
        "pause_turn" => Stop::PauseTurn,
        "refusal" => {
            let d = &s.stop_details;
            let why = d["explanation"]
                .as_str()
                .or(d["category"].as_str())
                .unwrap_or("the model declined this request")
                .to_string();
            Stop::Refusal(why)
        }
        other => Stop::Other(other.to_string()),
    };
    let content = strip_before_fallback(s.blocks.into_iter().filter(|b| !b.is_null()).collect());
    Ok(Turn { content, stop, usage: s.usage, model: s.model, invalid: s.invalid })
}

/// The conversation as stored, with the images read in one message at a time.
struct AnthropicMessages<'a> {
    messages: &'a [Value],
    hide_images: bool,
}

impl serde::Serialize for AnthropicMessages<'_> {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let l = crate::scratch::Loader::new(self.messages, self.hide_images);
        ser.collect_seq(self.messages.iter().map(|m| l.load(m)))
    }
}

fn append(block: &mut Value, key: &str, s: &str) {
    let cur = block[key].as_str().unwrap_or("").to_string();
    block[key] = Value::String(cur + s);
}

fn read_usage(u: &Value, out: &mut Usage) {
    let g = |k: &str| u.get(k).and_then(|v| v.as_u64());
    if let Some(v) = g("input_tokens") {
        out.input = v;
    }
    if let Some(v) = g("output_tokens") {
        out.output = v;
    }
    if let Some(v) = g("cache_read_input_tokens") {
        out.cache_read = v;
    }
    if let Some(v) = g("cache_creation_input_tokens") {
        out.cache_write = v;
    }
    if let Some(v) = u.pointer("/server_tool_use/web_search_requests").and_then(|v| v.as_u64()) {
        out.searches = v;
    }
}

/// After a mid-output refusal fallback, the blocks before the last `fallback` block that
/// are model-internal (thinking, tool calls, unpaired server tool calls) must not be echoed.
fn strip_before_fallback(blocks: Vec<Value>) -> Vec<Value> {
    let Some(last) = blocks.iter().rposition(|b| b["type"] == "fallback") else { return blocks };
    let result_ids: Vec<String> =
        blocks.iter().filter_map(|b| b["tool_use_id"].as_str().map(String::from)).collect();
    blocks
        .into_iter()
        .enumerate()
        .filter(|(i, b)| {
            if *i >= last {
                return true;
            }
            match b["type"].as_str().unwrap_or("") {
                "text" | "fallback" => true,
                "server_tool_use" => b["id"].as_str().is_some_and(|id| result_ids.iter().any(|r| r == id)),
                t if t.ends_with("_tool_result") => true,
                _ => false,
            }
        })
        .map(|(_, b)| b)
        .collect()
}

// ---------------------------------------------------------------- OpenAI-compatible

/// The conversation in Chat Completions format, translated one message at a time as it
/// is serialized, so no translated copy of the whole history is ever held in memory.
struct OpenAiMessages<'a> {
    system: &'a str,
    messages: &'a [Value],
    hide_images: bool,
}

impl serde::Serialize for OpenAiMessages<'_> {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = ser.serialize_seq(None)?;
        seq.serialize_element(&json!({"role": "system", "content": self.system}))?;
        let l = crate::scratch::Loader::new(self.messages, self.hide_images);
        for m in self.messages {
            for x in translate_message(&l.load(m)) {
                seq.serialize_element(&x)?;
            }
        }
        seq.end()
    }
}

#[cfg(test)]
fn to_openai_messages(system: &str, messages: &[Value]) -> Vec<Value> {
    serde_json::from_str(&serde_json::to_string(&OpenAiMessages { system, messages, hide_images: false }).unwrap()).unwrap()
}

fn translate_message(m: &Value) -> Vec<Value> {
    let mut out = vec![];
    {
        let role = m["role"].as_str().unwrap_or("user");
        let single;
        let blocks: &[Value] = match &m["content"] {
            Value::String(s) => {
                single = [json!({"type": "text", "text": s})];
                &single
            }
            Value::Array(a) => a,
            _ => &[],
        };
        if role == "assistant" {
            let text: String = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
            let calls: Vec<Value> = blocks
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .map(|b| {
                    json!({"id": b["id"], "type": "function",
                           "function": {"name": b["name"], "arguments": b["input"].to_string()}})
                })
                .collect();
            if text.is_empty() && calls.is_empty() {
                return out;
            }
            let mut msg = json!({"role": "assistant", "content": text});
            if !calls.is_empty() {
                msg["tool_calls"] = Value::Array(calls);
            }
            out.push(msg);
        } else {
            let mut text = String::new();
            let mut images = vec![];
            let mut image = |b: &Value| {
                if let (Some(t), Some(d)) = (b["source"]["media_type"].as_str(), b["source"]["data"].as_str()) {
                    images.push(json!({"type": "image_url", "image_url": {"url": format!("data:{t};base64,{d}")}}));
                }
            };
            for b in blocks {
                match b["type"].as_str().unwrap_or("") {
                    "tool_result" => {
                        let content = match &b["content"] {
                            Value::String(s) => s.clone(),
                            Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
                            _ => String::new(),
                        };
                        out.push(json!({"role": "tool", "tool_call_id": b["tool_use_id"], "content": content}));
                        // tool messages are text only: the images follow in a user message
                        b["content"].as_array().into_iter().flatten().for_each(&mut image);
                    }
                    "text" => {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str(b["text"].as_str().unwrap_or(""));
                    }
                    "image" => image(b),
                    _ => {}
                }
            }
            if !images.is_empty() {
                if text.is_empty() {
                    text.push_str("[The image from the tool result above.]");
                }
                images.push(json!({"type": "text", "text": text}));
                out.push(json!({"role": "user", "content": images}));
            } else if !text.is_empty() {
                out.push(json!({"role": "user", "content": text}));
            }
        }
    }
    out
}

fn openai(req: &Req, hide_images: bool, sink: &mut dyn Sink) -> Result<Turn, LlmErr> {
    let p = req.provider;
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| json!({"type": "function", "function": {"name": t["name"], "description": t["description"], "parameters": t["input_schema"]}}))
        .collect();
    let mut body = json!({
        "model": req.model,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        if req.no_tools {
            body["tool_choice"] = json!("none");
        }
    }
    if let Some(e) = req.effort {
        let m = req.model;
        if p.name == "openai" && (m.starts_with('o') || m.starts_with("gpt-5")) {
            body["reasoning_effort"] = json!(match e {
                "max" | "xhigh" => "high",
                "none" => "low",
                e => e,
            });
        }
        if e == "none" {
            // ask for no thinking where there's a known way to
            if p.name == "openrouter" {
                body["reasoning"] = json!({"enabled": false});
            } else if p.custom || p.api_key().is_none() || p.name == "llamacpp" || p.name == "ollama" {
                // llama.cpp / vLLM chat templates (Qwen, DeepSeek, GLM…)
                body["chat_template_kwargs"] = json!({"enable_thinking": false});
            }
        }
    }
    if let Some(Value::Object(x)) = &p.extra_body {
        for (k, v) in x {
            body[k] = v.clone();
        }
    }
    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    if let Some(k) = p.api_key() {
        headers.push(("authorization".into(), format!("Bearer {k}")));
    } else if p.key_env.is_some() {
        return Err(LlmErr::Fatal(format!("no API key: set {}", p.key_env.as_deref().unwrap_or(""))));
    }
    headers.extend(p.headers.iter().cloned());
    let url = format!("{}/chat/completions", p.base_url);

    use std::cell::RefCell;
    #[derive(Default)]
    struct St {
        text: String,
        calls: Vec<(String, String, String)>, // id, name, args
        finish: Option<String>,
        usage: Usage,
        model: String,
        any: bool,
        gpu_secs: f64,
    }
    let st = RefCell::new(St::default());
    let on_line = |line: &str, sink: &mut dyn Sink| -> Result<bool, Attempt> {
        let Some(data) = line.strip_prefix("data:") else { return Ok(false) };
        let data = data.trim();
        if data == "[DONE]" {
            return Ok(true);
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { return Ok(false) };
        let mut s = st.borrow_mut();
        if let Some(e) = v.get("error") {
            let msg = e["message"].as_str().map(String::from).unwrap_or_else(|| e.to_string());
            return Err(if s.any { Attempt::Stop(LlmErr::Fatal(msg)) } else { Attempt::Retry { after: None, msg } });
        }
        if let Some(m) = v["model"].as_str() {
            s.model = m.to_string();
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            let prompt = u["prompt_tokens"].as_u64().unwrap_or(0);
            // OpenAI-style cached_tokens, or DeepSeek's prompt_cache_hit_tokens
            let cached = u
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(|c| c.as_u64())
                .or_else(|| u["prompt_cache_hit_tokens"].as_u64())
                .unwrap_or(0);
            let cache_write = u.pointer("/prompt_tokens_details/cache_write_tokens").and_then(|c| c.as_u64()).unwrap_or(0);
            s.usage = Usage {
                input: prompt.saturating_sub(cached + cache_write),
                cache_read: cached,
                output: u["completion_tokens"].as_u64().unwrap_or(0),
                cache_write,
                searches: 0,
                reported: u["cost"].as_f64(),
                secs: 0.0,
            };
        }
        if let Some(t) = v.get("timings").filter(|t| t.is_object()) {
            let ms = t["prompt_ms"].as_f64().unwrap_or(0.0) + t["predicted_ms"].as_f64().unwrap_or(0.0);
            if ms > 0.0 {
                s.gpu_secs += ms / 1000.0;
            }
        }
        let Some(ch) = v["choices"].get(0) else { return Ok(false) };
        let d = &ch["delta"];
        for key in ["reasoning_content", "reasoning"] {
            if let Some(t) = d[key].as_str().filter(|t| !t.is_empty()) {
                s.any = true;
                sink.thinking(t);
            }
        }
        if let Some(t) = d["content"].as_str().filter(|t| !t.is_empty()) {
            s.any = true;
            s.text.push_str(t);
            sink.text(t);
        }
        if let Some(tcs) = d["tool_calls"].as_array() {
            for tc in tcs {
                s.any = true;
                let i = tc["index"].as_u64().unwrap_or(s.calls.len().saturating_sub(1) as u64) as usize;
                while s.calls.len() <= i {
                    s.calls.push(Default::default());
                }
                if let Some(id) = tc["id"].as_str().filter(|x| !x.is_empty()) {
                    s.calls[i].0 = id.to_string();
                }
                if let Some(n) = tc.pointer("/function/name").and_then(|x| x.as_str()).filter(|x| !x.is_empty()) {
                    s.calls[i].1.push_str(n);
                    sink.status(&format!("preparing {n}"));
                }
                match tc.pointer("/function/arguments") {
                    Some(Value::String(a)) => s.calls[i].2.push_str(a),
                    Some(o @ Value::Object(_)) => s.calls[i].2 = o.to_string(),
                    _ => {}
                }
                let (id, name, args) = &s.calls[i];
                sink.tool_input(&call_id(id, i), name, args);
            }
        }
        if let Some(f) = ch["finish_reason"].as_str() {
            s.finish = Some(f.to_string());
        }
        Ok(false)
    };
    let body = with_messages(body, &OpenAiMessages { system: req.system, messages: req.messages, hide_images });
    stream(&url, &headers, body, req.cancel, sink, on_line, || (), || *st.borrow_mut() = St::default())?;
    sink.block_end();
    let s = st.into_inner();
    let mut content = vec![];
    if !s.text.is_empty() {
        content.push(json!({"type": "text", "text": s.text}));
    }
    let mut invalid = vec![];
    for (n, (id, name, args)) in s.calls.into_iter().enumerate() {
        if name.is_empty() {
            continue;
        }
        let id = call_id(&id, n);
        let input = match strict_input(&args) {
            Ok(v) => v,
            Err(()) => {
                invalid.push((id.clone(), args));
                json!({})
            }
        };
        content.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
    }
    let has_calls = content.iter().any(|b| b["type"] == "tool_use");
    let stop = if has_calls {
        Stop::ToolUse
    } else {
        match s.finish.as_deref() {
            Some("length") => Stop::MaxTokens,
            Some("content_filter") => Stop::Refusal("content filter".into()),
            _ => Stop::EndTurn,
        }
    };
    let mut usage = s.usage;
    usage.secs = s.gpu_secs;
    Ok(Turn { content, stop, usage, model: s.model, invalid })
}

// ---------------------------------------------------------------- model listing

pub struct ModelInfo {
    pub id: String,
    pub ctx: Option<u64>,
    pub loaded: bool,
}

/// List a provider's models. For llama.cpp's router this includes each model's
/// context size (from its --ctx-size launch argument) and whether it's loaded.
pub fn list_models(p: &Provider, timeout_secs: u64) -> Result<Vec<ModelInfo>, String> {
    let (url, headers) = match p.kind {
        Kind::Anthropic => (
            format!("{}/v1/models?limit=100", anthropic_base(p)),
            anthropic_headers(p).map_err(|e| match e {
                LlmErr::Fatal(m) => m,
                LlmErr::Interrupted => "interrupted".into(),
            })?,
        ),
        Kind::OpenAi => {
            let mut h = vec![];
            if let Some(k) = p.api_key() {
                h.push(("authorization".to_string(), format!("Bearer {k}")));
            }
            h.extend(p.headers.iter().filter(|(_, v)| !v.contains("{session}")).cloned());
            (p.models_url.clone().unwrap_or_else(|| format!("{}/models", p.base_url)), h)
        }
    };
    let mut r = http().get(&url).timeout(Duration::from_secs(timeout_secs));
    for (k, v) in &headers {
        r = r.set(k, v);
    }
    let v: Value = match r.call() {
        Ok(resp) => resp.into_string().map_err(|e| e.to_string()).and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?,
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            return Err(format!("HTTP {code}: {}", crate::term::clip(&body, 200)));
        }
        Err(e) => return Err(e.to_string()),
    };
    let empty = vec![];
    let list = v["data"].as_array().or(v["models"].as_array()).unwrap_or(&empty);
    let mut out: Vec<ModelInfo> = list
        .iter()
        .filter_map(|m| {
            let id = m["id"].as_str().or(m["name"].as_str())?.to_string();
            let args: Vec<&str> = m.pointer("/status/args").and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
            let ctx = args
                .iter()
                .position(|a| *a == "--ctx-size" || *a == "-c")
                .and_then(|i| args.get(i + 1))
                .and_then(|c| c.parse().ok())
                .filter(|c: &u64| *c > 0)
                .or_else(|| m["max_input_tokens"].as_u64())
                .or_else(|| m["context_length"].as_u64());
            let loaded = m.pointer("/status/value").and_then(|s| s.as_str()) == Some("loaded");
            Some(ModelInfo { id, ctx, loaded })
        })
        .collect();
    if p.kind == Kind::OpenAi {
        out.sort_by(|a, b| b.loaded.cmp(&a.loaded).then(a.id.to_lowercase().cmp(&b.id.to_lowercase())));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_translation() {
        let msgs = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "x"},
                {"type": "text", "text": "running"},
                {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "ls"}}]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "a.txt"},
                {"type": "text", "text": "next"}]}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "only"}]}),
        ];
        let out = to_openai_messages("sys", &msgs);
        assert_eq!(out, vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "running", "tool_calls": [
                {"id": "t1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"ls\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "t1", "content": "a.txt"}),
            json!({"role": "user", "content": "next"}),
        ]);
        let img = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}});
        let url = json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}});
        let out = to_openai_messages("", &[
            json!({"role": "user", "content": [img, {"type": "text", "text": "what's this?"}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "shot.png"}, img]}]}),
        ]);
        assert_eq!(out[1..], [
            json!({"role": "user", "content": [url, {"type": "text", "text": "what's this?"}]}),
            json!({"role": "tool", "tool_call_id": "t1", "content": "shot.png"}),
            json!({"role": "user", "content": [url, {"type": "text", "text": "[The image from the tool result above.]"}]}),
        ]);
        let body = with_messages(json!({"model": "m"}), &OpenAiMessages { system: "s", messages: &msgs[..1], hide_images: false });
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(),
            json!({"model": "m", "messages": [{"role": "system", "content": "s"}, {"role": "user", "content": "hi"}]}));
    }
}
