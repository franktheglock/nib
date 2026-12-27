//! Providers, models, prices, the config file (~/.config/nib/config.json)
//! and stored logins (~/.config/nib/credentials.json).

use serde_json::{json, Map, Value};
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Anthropic,
    OpenAi,
}

#[derive(Clone, Debug)]
pub struct Provider {
    pub name: String,
    pub kind: Kind,
    pub base_url: String,
    pub key_env: Option<String>,
    pub key: Option<String>,
    pub default_model: Option<String>,
    pub headers: Vec<(String, String)>,
    pub extra_body: Option<Value>,
    /// Added by the user (config file or /connect) rather than built in.
    pub custom: bool,
    /// GPU power draw while generating, for local models.
    pub watts: Option<f64>,
    /// Where the model list lives, if not at <base_url>/models.
    pub models_url: Option<String>,
    /// A flat-rate plan rather than pay-per-token (requests aren't costed).
    pub subscription: bool,
}

impl Provider {
    pub fn api_key(&self) -> Option<String> {
        if let Some(k) = &self.key {
            return Some(k.clone());
        }
        let env = self.key_env.as_ref()?;
        std::env::var(env).ok().filter(|v| !v.is_empty())
    }

    /// Where the key comes from, for display.
    pub fn key_source(&self) -> &'static str {
        if self.key.is_some() {
            "logged in"
        } else if self.api_key().is_some() {
            "from environment"
        } else if self.key_env.is_none() {
            "key optional"
        } else {
            "not set"
        }
    }

    pub fn usable(&self) -> bool {
        // keyless providers (llama.cpp, Ollama, LAN servers) are always usable
        self.api_key().is_some() || self.key_env.is_none()
    }
}

const BUILTIN: &[(&str, Kind, &str, &str, &str)] = &[
    ("anthropic", Kind::Anthropic, "https://api.anthropic.com", "ANTHROPIC_API_KEY", "claude-opus-5-5"),
    ("openai", Kind::OpenAi, "https://api.openai.com/v1", "OPENAI_API_KEY", ""),
    ("openrouter", Kind::OpenAi, "https://openrouter.ai/api/v1", "OPENROUTER_API_KEY", ""),
    ("gemini", Kind::OpenAi, "https://generativelanguage.googleapis.com/v1beta/openai", "GEMINI_API_KEY", ""),
    ("groq", Kind::OpenAi, "https://api.groq.com/openai/v1", "GROQ_API_KEY", ""),
    ("deepseek", Kind::OpenAi, "https://api.deepseek.com/v1", "DEEPSEEK_API_KEY", "deepseek-flash"),
    ("xai", Kind::OpenAi, "https://api.x.ai/v1", "XAI_API_KEY", ""),
    ("mistral", Kind::OpenAi, "https://api.mistral.ai/v1", "MISTRAL_API_KEY", ""),
    ("ollama", Kind::OpenAi, "http://localhost:11434/v1", "", ""),
    ("llamacpp", Kind::OpenAi, "http://localhost:8080/v1", "", ""),
    ("opencode-go", Kind::OpenAi, "https://opencode.ai/inference/go/openai/v1", "OPENCODE_API_KEY", ""),
];

/// Subscriptions /login offers: (provider, plan name, what it is, where to get a key).
pub const SUBSCRIPTIONS: &[(&str, &str, &str, &str)] = &[(
    "opencode-go",
    "OpenCode Go",
    "low-cost monthly plan for open coding models",
    "opencode.ai/console → Account → Personal API keys",
)];

/// Extra setup for built-in providers that need more than a URL and a key.
fn builtin_extras(p: &mut Provider) {
    if p.name == "opencode-go" {
        // Go routes and caches by conversation: one stable id per session
        p.headers.push(("x-opencode-session".into(), "ses_{session}".into()));
        p.models_url = Some("https://opencode.ai/inference/go/v1/models".into());
        p.subscription = true;
    }
}

pub struct Config {
    pub providers: Vec<Provider>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub web_tools: bool,
    pub show_thinking: bool,
    pub max_tokens: u64,
    pub context_window: Option<u64>,
    pub allow: Vec<String>,
    pub mode: Option<String>,
    /// The model auto mode asks whether a tool call is safe (provider:model); None = the one in use.
    pub auto_model: Option<String>,
    /// Electricity price, for costing local models by energy use.
    pub usd_per_kwh: Option<f64>,
    /// Auto-compact threshold as a fraction; None = off. Default 0.8.
    pub autocompact: Option<f64>,
    /// Web search provider for the client-side web_search tool; None/"auto" = pick one.
    pub search: Option<String>,
    pub searxng_url: Option<String>,
    /// Color theme; None until the user picks one (nib asks on first start).
    pub theme: Option<String>,
    /// Name the terminal tab after the conversation (with a spinner while working).
    pub terminal_title: bool,
    /// After each turn, suggest what the user might type next.
    pub suggestions: bool,
    /// Look for a newer nib once a day.
    pub update_check: bool,
}

/// A key stored with /login (also used for search providers).
pub fn credential(name: &str) -> Option<String> {
    read_json("credentials.json").ok()?.get(name)?.as_str().map(String::from).filter(|k| !k.trim().is_empty())
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("nib")
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local").join("share"))
        .join("nib")
}

pub fn read_json(name: &str) -> Result<Value, String> {
    let path = config_dir().join(name);
    match std::fs::read_to_string(&path) {
        Ok(s) if s.trim().is_empty() => Ok(json!({})),
        Ok(s) => serde_json::from_str(&s).map_err(|e| format!("{}: {e}", path.display())),
        Err(_) => Ok(json!({})),
    }
}

fn write_json(name: &str, v: &Value, private: bool) -> Result<(), String> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(name);
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    std::fs::write(&path, text + "\n").map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = private;
    Ok(())
}

/// Read-modify-write the config file, keeping everything else in it.
pub fn edit_config(f: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
    let mut v = read_json("config.json")?;
    if !v.is_object() {
        v = json!({});
    }
    f(v.as_object_mut().unwrap());
    write_json("config.json", &v, false)
}

/// Store (Some) or forget (None) a provider's API key.
pub fn save_credential(provider: &str, key: Option<&str>) -> Result<(), String> {
    let mut v = read_json("credentials.json")?;
    if !v.is_object() {
        v = json!({});
    }
    let m = v.as_object_mut().unwrap();
    match key {
        Some(k) => {
            m.insert(provider.to_string(), json!(k));
        }
        None => {
            m.remove(provider);
        }
    }
    write_json("credentials.json", &v, true)
}

impl Config {
    pub fn load() -> Result<Config, String> {
        let mut providers: Vec<Provider> = BUILTIN
            .iter()
            .map(|(n, k, u, e, m)| Provider {
                name: n.to_string(),
                kind: *k,
                base_url: u.to_string(),
                key_env: (!e.is_empty()).then(|| e.to_string()),
                key: None,
                default_model: (!m.is_empty()).then(|| m.to_string()),
                headers: vec![],
                extra_body: None,
                custom: false,
                watts: None,
                models_url: None,
                subscription: false,
            })
            .map(|mut p| {
                builtin_extras(&mut p);
                p
            })
            .collect();
        let raw = read_json("config.json")?;
        if let Some(ps) = raw.get("providers").and_then(|v| v.as_object()) {
            for (name, p) in ps {
                let existing = providers.iter().position(|x| &x.name == name);
                let mut prov = match existing {
                    Some(i) => providers[i].clone(),
                    None => Provider {
                        name: name.clone(),
                        kind: Kind::OpenAi,
                        base_url: String::new(),
                        key_env: None,
                        key: None,
                        default_model: None,
                        headers: vec![],
                        extra_body: None,
                        custom: true,
                        watts: None,
                        models_url: None,
                        subscription: false,
                    },
                };
                if let Some(k) = p.get("kind").and_then(|v| v.as_str()) {
                    prov.kind = if k == "anthropic" { Kind::Anthropic } else { Kind::OpenAi };
                }
                if let Some(u) = p.get("base_url").and_then(|v| v.as_str()) {
                    prov.base_url = u.trim_end_matches('/').to_string();
                    prov.custom = true;
                }
                if let Some(e) = p.get("api_key_env").and_then(|v| v.as_str()) {
                    prov.key_env = Some(e.to_string());
                }
                if let Some(k) = p.get("api_key").and_then(|v| v.as_str()) {
                    prov.key = Some(k.to_string());
                }
                if let Some(m) = p.get("model").and_then(|v| v.as_str()) {
                    prov.default_model = Some(m.to_string());
                }
                if let Some(h) = p.get("headers").and_then(|v| v.as_object()) {
                    for (k, v) in h.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))) {
                        prov.headers.retain(|(x, _)| !x.eq_ignore_ascii_case(&k));
                        prov.headers.push((k, v));
                    }
                }
                if let Some(u) = p.get("models_url").and_then(|v| v.as_str()) {
                    prov.models_url = Some(u.to_string());
                }
                if let Some(b) = p.get("subscription").and_then(|v| v.as_bool()) {
                    prov.subscription = b;
                }
                if let Some(w) = p.get("watts").and_then(|v| v.as_f64()) {
                    prov.watts = Some(w);
                }
                if let Some(x) = p.get("extra_body") {
                    prov.extra_body = Some(x.clone());
                }
                if prov.base_url.is_empty() {
                    return Err(format!("provider '{name}' in config.json needs a base_url"));
                }
                match existing {
                    Some(i) => providers[i] = prov,
                    None => providers.push(prov),
                }
            }
        }
        // Logins made with /login win over config and environment.
        if let Some(creds) = read_json("credentials.json").ok().and_then(|v| v.as_object().cloned()) {
            for p in providers.iter_mut() {
                if let Some(k) = creds.get(&p.name).and_then(|v| v.as_str()) {
                    p.key = Some(k.to_string());
                }
            }
        }
        let s = |k: &str| raw.get(k).and_then(|v| v.as_str()).map(String::from);
        Ok(Config {
            providers,
            model: std::env::var("NIB_MODEL").ok().or_else(|| s("model")),
            effort: s("effort"),
            web_tools: raw.get("web_tools").and_then(|v| v.as_bool()).unwrap_or(true),
            show_thinking: raw.get("show_thinking").and_then(|v| v.as_bool()).unwrap_or(true),
            max_tokens: raw.get("max_tokens").and_then(|v| v.as_u64()).unwrap_or(64000),
            context_window: raw.get("context_window").and_then(|v| v.as_u64()),
            allow: raw
                .get("allow")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default(),
            mode: s("mode"),
            auto_model: s("auto_model").filter(|m| !m.is_empty() && m != "same"),
            usd_per_kwh: raw.get("usd_per_kwh").and_then(|v| v.as_f64()),
            search: s("search"),
            searxng_url: s("searxng_url"),
            theme: s("theme"),
            terminal_title: raw.get("terminal_title").and_then(|v| v.as_bool()).unwrap_or(true),
            suggestions: raw.get("suggestions").and_then(|v| v.as_bool()).unwrap_or(true),
            update_check: raw.get("update_check").and_then(|v| v.as_bool()).unwrap_or(true),
            autocompact: match raw.get("autocompact") {
                Some(Value::Bool(false)) => None,
                Some(v) => v.as_f64().filter(|p| *p >= 10.0 && *p <= 99.0).map(|p| p / 100.0).or(Some(0.8)),
                None => Some(0.8),
            },
        })
    }

    pub fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }

    /// Resolve "provider:model", a bare model name (provider guessed), or a bare provider name.
    pub fn resolve(&self, spec: &str, current: Option<&str>) -> Result<(Provider, String), String> {
        let spec = spec.trim();
        if let Some((p, m)) = spec.split_once(':') {
            if let Some(prov) = self.provider(p) {
                let model = if m.is_empty() { prov.default_model.clone().ok_or("no model given")? } else { m.to_string() };
                return Ok((prov.clone(), model));
            }
        }
        if let Some(prov) = self.provider(spec) {
            let m = prov.default_model.clone().ok_or_else(|| {
                format!("provider '{spec}' has no default model; use {spec}:<model> or pick one with /model")
            })?;
            return Ok((prov.clone(), m));
        }
        let guess = if spec.starts_with("claude") {
            "anthropic"
        } else if spec.starts_with("gpt") || spec.starts_with("o1") || spec.starts_with("o3") || spec.starts_with("o4") {
            "openai"
        } else if spec.starts_with("gemini") {
            "gemini"
        } else if spec.starts_with("grok") {
            "xai"
        } else if spec.starts_with("deepseek") {
            "deepseek"
        } else {
            current.ok_or_else(|| format!("can't tell which provider serves '{spec}'; use provider:model"))?
        };
        let prov = self.provider(guess).ok_or_else(|| format!("unknown provider {guess}"))?;
        Ok((prov.clone(), spec.to_string()))
    }

    /// The configured model, else the first usable provider's default, else Claude (so /login can fix it).
    pub fn default_model(&self) -> (Provider, String) {
        if let Some(m) = &self.model {
            if let Ok(r) = self.resolve(m, None) {
                return r;
            }
        }
        for p in &self.providers {
            if p.usable() {
                if let Some(m) = &p.default_model {
                    return (p.clone(), m.clone());
                }
            }
        }
        (self.providers[0].clone(), "claude-opus-5-5".into())
    }
}

/// Claude models that take adaptive thinking + effort (4.6 and later).
pub fn claude_modern(model: &str) -> bool {
    let m = model;
    !(m.contains("claude-3") || m.contains("-4-5") || m.contains("-4-1") || m.contains("-4-0") || m.ends_with("-4")
        || m.contains("sonnet-4-2") || m.contains("opus-4-2"))
}

/// Models that accept the server-side refusal fallback (`fallbacks: "default"`).
pub fn claude_fallback_ok(model: &str) -> bool {
    ["claude-fable-5-2", "claude-fable-5-1", "claude-opus-5-5", "claude-opus-5", "claude-sonnet-5-5"]
        .iter()
        .any(|m| model == *m)
}

pub fn context_window(kind: Kind, model: &str) -> u64 {
    match kind {
        Kind::Anthropic if model.contains("haiku-4-5") || !claude_modern(model) => 200_000,
        Kind::Anthropic => 1_000_000,
        Kind::OpenAi if model.contains("gemini") => 1_000_000,
        Kind::OpenAi => 128_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_go_is_a_subscription_with_a_session_header() {
        let mut p = Provider {
            name: "opencode-go".into(),
            kind: Kind::OpenAi,
            base_url: String::new(),
            key_env: Some("OPENCODE_API_KEY".into()),
            key: None,
            default_model: None,
            headers: vec![],
            extra_body: None,
            custom: false,
            watts: None,
            models_url: None,
            subscription: false,
        };
        builtin_extras(&mut p);
        assert!(p.subscription);
        assert!(p.headers.iter().any(|(k, v)| k == "x-opencode-session" && v == "ses_{session}"));
        assert_eq!(p.models_url.as_deref(), Some("https://opencode.ai/inference/go/v1/models"));
        assert!(SUBSCRIPTIONS.iter().any(|s| s.0 == "opencode-go"));
    }

    #[test]
    fn keyless_servers_say_the_key_is_optional() {
        let p = Provider {
            name: "llamacpp".into(),
            kind: Kind::OpenAi,
            base_url: "http://localhost:8080/v1".into(),
            key_env: None,
            key: None,
            default_model: None,
            headers: vec![],
            extra_body: None,
            custom: false,
            watts: None,
            models_url: None,
            subscription: false,
        };
        assert_eq!(p.key_source(), "key optional");
        assert!(p.usable());
    }
}
