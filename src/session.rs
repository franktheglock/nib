//! Conversation persistence under ~/.local/share/nib/sessions.

use crate::config::data_dir;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Session {
    pub id: String,
    pub cwd: String,
    pub model: String,
    pub created: u64,
    pub cost: f64,
    /// What a subscription's requests would have cost at pay-as-you-go prices.
    pub list_cost: f64,
    pub messages: Vec<Value>,
}

pub struct Meta {
    pub id: String,
    pub title: String,
    pub updated: u64,
    pub turns: usize,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn dir() -> PathBuf {
    data_dir().join("sessions")
}

/// First line of the first real user text: the session's title.
fn title(messages: &[Value]) -> String {
    for m in messages.iter().filter(|m| m["role"] == "user") {
        let text = match &m["content"] {
            Value::String(s) => Some(s.as_str()),
            Value::Array(a) => a.iter().find(|b| b["type"] == "text").and_then(|b| b["text"].as_str()),
            _ => None,
        };
        if let Some(t) = text.map(str::trim).filter(|t| !t.is_empty() && !t.starts_with('<')) {
            return crate::term::clip(t, 70);
        }
    }
    "(empty)".into()
}

impl Session {
    pub fn new(cwd: &str, model: &str) -> Session {
        let t = now();
        Session {
            id: format!("{t}-{:04x}", std::process::id() & 0xffff),
            cwd: cwd.into(),
            model: model.into(),
            created: t,
            cost: 0.0,
            list_cost: 0.0,
            messages: vec![],
        }
    }

    pub fn save(&self) {
        if self.messages.is_empty() {
            return;
        }
        let head = json!({
            "id": self.id, "cwd": self.cwd, "model": self.model, "created": self.created,
            "updated": now(), "cost": self.cost, "list_cost": self.list_cost, "title": title(&self.messages),
        })
        .to_string();
        let _ = std::fs::create_dir_all(dir());
        let tmp = dir().join(format!("{}.json.tmp", self.id));
        // streamed to disk: never holds a second copy of the conversation in memory
        let write = || -> std::io::Result<()> {
            let mut w = BufWriter::new(std::fs::File::create(&tmp)?);
            w.write_all(head[..head.len() - 1].as_bytes())?;
            w.write_all(b",\"messages\":")?;
            serde_json::to_writer(&mut w, &self.messages)?;
            w.write_all(b"}")?;
            w.flush()
        };
        if write().is_ok() {
            let _ = std::fs::rename(&tmp, dir().join(format!("{}.json", self.id)));
        }
    }

    pub fn load(id: &str) -> Result<Session, String> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            cwd: String,
            #[serde(default)]
            model: String,
            #[serde(default)]
            created: u64,
            #[serde(default)]
            cost: f64,
            #[serde(default)]
            list_cost: f64,
            #[serde(default)]
            messages: Vec<Value>,
        }
        let path = dir().join(format!("{id}.json"));
        let f = std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let v: File = serde_json::from_reader(BufReader::new(f)).map_err(|e| e.to_string())?;
        Ok(Session { id: id.into(), cwd: v.cwd, model: v.model, created: v.created, cost: v.cost, list_cost: v.list_cost, messages: v.messages })
    }
}

/// Sessions for a directory, most recent first.
pub fn list(cwd: &str) -> Vec<Meta> {
    let Ok(rd) = std::fs::read_dir(dir()) else { return vec![] };
    let mut out: Vec<Meta> = rd
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            // Only the header and each message's role are kept while reading.
            #[derive(Deserialize)]
            struct Role {
                #[serde(default)]
                role: String,
            }
            #[derive(Deserialize)]
            struct Head {
                id: String,
                cwd: String,
                #[serde(default)]
                title: String,
                #[serde(default)]
                updated: u64,
                #[serde(default)]
                messages: Vec<Role>,
            }
            let h: Head = serde_json::from_reader(BufReader::new(std::fs::File::open(e.path()).ok()?)).ok()?;
            if h.cwd != cwd {
                return None;
            }
            let turns = h.messages.iter().filter(|m| m.role == "user").count();
            Some(Meta { id: h.id, title: h.title, updated: h.updated, turns })
        })
        .collect();
    out.sort_by(|a, b| b.updated.cmp(&a.updated));
    out
}

pub fn ago(t: u64) -> String {
    let d = now().saturating_sub(t);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

/// Civil date (UTC) for the system prompt, without pulling in a date crate.
pub fn today() -> String {
    let days = (now() / 86400) as i64;
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}
