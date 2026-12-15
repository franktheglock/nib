//! What a request cost.
//!
//! * Anthropic: built-in table copied from platform.claude.com/docs/en/about-claude/pricing.
//! * OpenAI, Gemini, xAI, Mistral, DeepSeek, Groq (and other hosted APIs): live per-provider
//!   prices from OpenRouter's public catalog (`/api/v1/models/{id}/endpoints` lists every host's
//!   own price, including long-prompt tiers and DeepSeek's off-peak hours). Cached on disk.
//! * OpenRouter: the exact `usage.cost` each response reports.
//! * llama.cpp / Ollama / keyless custom servers: free.
//!
//! Prices use OpenRouter's shape: a JSON object of USD-per-token strings
//! (`prompt`, `completion`, `input_cache_read`, `input_cache_write`, `web_search`) plus
//! optional `overrides` keyed by `min_prompt_tokens` or UTC day/time.

use crate::config::{self, Kind, Provider};
use crate::llm::Usage;
use serde_json::{json, Value};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const OR: &str = "https://openrouter.ai/api/v1";
const LIST_TTL: u64 = 24 * 3600;
const ENDPOINT_TTL: u64 = 24 * 3600;

#[derive(Clone, Debug)]
pub enum Priced {
    /// Per-token rates, and where they came from.
    Rates { rates: Value, source: String },
    /// The provider reports each request's cost itself (OpenRouter); list price as a fallback.
    Reported(Option<Value>),
    /// Local model with power draw and electricity price configured (/power).
    Energy { watts: f64, usd_per_kwh: f64 },
    /// Local model, no power settings.
    Free,
    /// A flat-rate plan: nothing per request. Holds the model's pay-as-you-go price, if
    /// known, to show what the plan saved.
    Subscription(Option<Box<Priced>>),
    Unknown(String),
}

impl Priced {
    pub fn cost(&self, u: &Usage) -> Option<f64> {
        match self {
            Priced::Rates { rates, .. } => Some(cost(rates, u)),
            Priced::Reported(list) => u.reported.or_else(|| list.as_ref().map(|r| cost(r, u))),
            Priced::Energy { watts, usd_per_kwh } => Some(watts * u.secs / 3600.0 / 1000.0 * usd_per_kwh),
            Priced::Free | Priced::Subscription(_) => Some(0.0),
            Priced::Unknown(_) => None,
        }
    }

    /// For a subscription: what a request would have cost at pay-as-you-go prices.
    pub fn list_cost(&self, u: &Usage) -> Option<f64> {
        match self {
            Priced::Subscription(Some(list)) => list.cost(u),
            _ => None,
        }
    }

    /// One-line description for /cost.
    pub fn describe(&self) -> String {
        match self {
            Priced::Rates { rates, source } => {
                let m = |k: &str| num(&rates[k]) * 1e6;
                let mut s = format!("${} in · ${} out", money(m("prompt")), money(m("completion")));
                if rates.get("input_cache_read").is_some() {
                    s.push_str(&format!(" · ${} cached", money(m("input_cache_read"))));
                }
                s.push_str(" per 1M tokens");
                if rates["overrides"].as_array().is_some_and(|o| !o.is_empty()) {
                    s.push_str(" (varies with prompt size or time of day)");
                }
                format!("{s}\nsource: {source}")
            }
            Priced::Reported(_) => "billed per request as reported by OpenRouter".into(),
            Priced::Energy { watts, usd_per_kwh } => format!(
                "electricity: {watts} W while generating × ${usd_per_kwh}/kWh = ${}/hour of generation",
                money(watts / 1000.0 * usd_per_kwh)
            ),
            Priced::Free => "free (local model) — set /power to count electricity".into(),
            Priced::Subscription(Some(list)) => format!("covered by your subscription; at pay-as-you-go prices: {}", list.describe()),
            Priced::Subscription(None) => "covered by your subscription (no pay-as-you-go price found for this model)".into(),
            Priced::Unknown(why) => format!("unknown: {why}"),
        }
    }
}

fn money(x: f64) -> String {
    let s = if x >= 1.0 { format!("{x:.2}") } else { format!("{x:.4}") };
    let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    if s.is_empty() { "0".into() } else { s }
}

fn num(v: &Value) -> f64 {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).unwrap_or(0.0)
}

/// Seconds since the epoch, and (weekday 0=sunday, hhmm) in UTC.
fn now() -> (u64, usize, u64) {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let day = t / 86400;
    let secs = t % 86400;
    (t, ((day + 4) % 7) as usize, (secs / 3600) * 100 + (secs % 3600) / 60)
}

const DAYS: [&str; 7] = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];

/// Pick the override that applies to this request, if any.
fn effective<'a>(rates: &'a Value, prompt_tokens: u64, weekday: usize, hhmm: u64) -> &'a Value {
    let Some(ovs) = rates["overrides"].as_array() else { return rates };
    let mut best: Option<&Value> = None;
    for o in ovs {
        if let Some(min) = o["min_prompt_tokens"].as_u64() {
            if prompt_tokens < min {
                continue;
            }
            // the highest threshold that applies wins
            if best.and_then(|b| b["min_prompt_tokens"].as_u64()).is_some_and(|b| b > min) {
                continue;
            }
            best = Some(o);
            continue;
        }
        if let Some(days) = o["utc_days"].as_array() {
            if !days.iter().any(|d| d.as_str() == Some(DAYS[weekday])) {
                continue;
            }
        }
        if let (Some(a), Some(b)) = (o["utc_start"].as_u64(), o["utc_end"].as_u64()) {
            let inside = if a < b { hhmm >= a && hhmm < b } else { hhmm >= a || hhmm < b };
            if !inside {
                continue;
            }
        }
        if best.is_none() {
            best = Some(o);
        }
    }
    best.unwrap_or(rates)
}

pub fn cost(rates: &Value, u: &Usage) -> f64 {
    let (_, wd, hm) = now();
    let r = effective(rates, u.input + u.cache_read + u.cache_write, wd, hm);
    let get = |k: &str| r.get(k).or_else(|| rates.get(k)).map(num);
    let input = get("prompt").unwrap_or(0.0);
    let read = get("input_cache_read").unwrap_or(input);
    let write = get("input_cache_write").filter(|w| *w > 0.0).unwrap_or(input);
    let out = get("completion").unwrap_or(0.0);
    let search = get("web_search").unwrap_or(0.0);
    u.input as f64 * input + u.cache_read as f64 * read + u.cache_write as f64 * write + u.output as f64 * out
        + u.searches as f64 * search
}

// ---------------------------------------------------------------- Anthropic (official)

/// $/MTok: (model prefix, input, output, cache read). 5-minute cache writes are 1.25× input;
/// web search is $10 per 1,000 searches.
const ANTHROPIC: &[(&str, f64, f64, f64)] = &[
    ("claude-fable-5-2", 8.0, 40.0, 0.20),
    ("claude-mythos-5-2", 8.0, 40.0, 0.20),
    ("claude-fable-5-1", 10.0, 50.0, 0.25),
    ("claude-mythos-5-1", 10.0, 50.0, 0.25),
    ("claude-fable-5", 10.0, 50.0, 1.0),
    ("claude-mythos-5", 10.0, 50.0, 1.0),
    ("claude-opus-5-5", 4.0, 20.0, 0.20),
    ("claude-opus-5", 5.0, 25.0, 0.50),
    ("claude-opus-4-8", 5.0, 25.0, 0.50),
    ("claude-opus-4-7", 5.0, 25.0, 0.50),
    ("claude-opus-4-6", 5.0, 25.0, 0.50),
    ("claude-opus-4-5", 5.0, 25.0, 0.50),
    ("claude-opus-4", 15.0, 75.0, 1.50),
    ("claude-sonnet-5-5", 2.0, 10.0, 0.10),
    ("claude-sonnet-5", 2.0, 10.0, 0.20),
    ("claude-sonnet-4", 3.0, 15.0, 0.30),
    ("claude-haiku-5-5", 0.10, 0.50, 0.01),
    ("claude-haiku-4-5", 1.0, 5.0, 0.10),
];

pub fn anthropic(model: &str) -> Option<Value> {
    let (_, i, o, c) = ANTHROPIC.iter().find(|(p, ..)| model.starts_with(p))?;
    let t = |x: f64| json!(format!("{}", x / 1e6));
    let mut r = json!({
        "prompt": t(*i), "completion": t(*o), "input_cache_read": t(*c),
        "input_cache_write": t(i * 1.25), "web_search": "0.01",
    });
    if model.starts_with("claude-haiku-5-5") {
        // prompts over 100k tokens are billed at 5×
        r["overrides"] = json!([{
            "min_prompt_tokens": 100_001,
            "prompt": t(i * 5.0), "completion": t(o * 5.0), "input_cache_read": t(c * 5.0), "input_cache_write": t(i * 6.25),
        }]);
    }
    Some(r)
}

// ---------------------------------------------------------------- OpenRouter catalog

fn cache_path(name: &str) -> std::path::PathBuf {
    config::data_dir().join(name)
}

fn get_json(url: &str, timeout: u64) -> Result<Value, String> {
    let resp = crate::llm::http().get(url).timeout(Duration::from_secs(timeout)).call().map_err(|e| e.to_string())?;
    let s = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&s).map_err(|e| e.to_string())
}

/// The catalog: [{id, created, pricing, ctx}], refreshed daily. The ~2 MB response is
/// parsed as it streams in, keeping only these fields, so it never sits in memory whole.
fn catalog() -> Result<Vec<Value>, String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        id: String,
        #[serde(default)]
        created: u64,
        #[serde(default)]
        pricing: Value,
        #[serde(default)]
        context_length: Option<u64>,
    }
    #[derive(serde::Deserialize)]
    struct Cat {
        data: Vec<Entry>,
    }
    let path = cache_path("openrouter-models-v2.json");
    let (t, ..) = now();
    let cached: Option<Value> = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok());
    if let Some(c) = &cached {
        if t.saturating_sub(c["fetched"].as_u64().unwrap_or(0)) < LIST_TTL {
            return Ok(c["models"].as_array().cloned().unwrap_or_default());
        }
    }
    let fetched = crate::llm::http()
        .get(&format!("{OR}/models"))
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|e| e.to_string())
        .and_then(|r| serde_json::from_reader::<_, Cat>(std::io::BufReader::new(r.into_reader())).map_err(|e| e.to_string()));
    match fetched {
        Ok(cat) => {
            let models: Vec<Value> = cat
                .data
                .into_iter()
                .map(|m| json!({"id": m.id, "created": m.created, "pricing": m.pricing, "ctx": m.context_length}))
                .collect();
            let _ = std::fs::create_dir_all(config::data_dir());
            let _ = std::fs::write(&path, json!({"fetched": t, "models": models}).to_string());
            Ok(models)
        }
        // stale beats nothing
        Err(e) => cached.and_then(|c| c["models"].as_array().cloned()).ok_or(e),
    }
}

/// OpenRouter's namespace for a provider's own models, and the endpoint tag of its first-party host.
fn namespace(p: &Provider) -> (Option<&'static str>, Option<&'static str>) {
    match p.name.as_str() {
        "openai" => (Some("openai"), Some("openai")),
        "gemini" => (Some("google"), Some("google-ai-studio")),
        "xai" => (Some("x-ai"), Some("xai")),
        "mistral" => (Some("mistralai"), Some("mistral")),
        "deepseek" => (Some("deepseek"), Some("deepseek")),
        "groq" => (None, Some("groq")),
        "anthropic" => (Some("anthropic"), Some("anthropic")),
        _ => (None, None),
    }
}

fn norm(s: &str) -> String {
    s.to_lowercase().replace(['.', '_'], "-")
}

/// Catalog entries that could be a provider's model id, best first.
fn candidates<'a>(models: &'a [Value], p: &Provider, model: &str) -> Vec<&'a Value> {
    let model = model.trim_start_matches("models/");
    let latest = model.ends_with("-latest");
    let model = model.strip_suffix("-latest").unwrap_or(model);
    let (ns, _) = namespace(p);
    let want = norm(model);
    let id = |m: &'a Value| m["id"].as_str().unwrap_or("");
    let name = |m: &'a Value| norm(id(m).rsplit('/').next().unwrap_or(""));
    // DeepSeek's "deepseek-flash" (and the retired names it now serves) is its newest V*-Flash
    if p.name == "deepseek" && ["deepseek-flash", "deepseek-chat", "deepseek-reasoner", "deepseek-v4-flash"].contains(&want.as_str()) {
        let mut v: Vec<&'a Value> = models
            .iter()
            .filter(|m| !id(m).contains(':') && id(m).starts_with("deepseek/"))
            .filter(|m| name(m).starts_with("deepseek-v") && name(m).contains("-flash") && !name(m).contains("vision"))
            .collect();
        v.sort_by_key(|m| std::cmp::Reverse(m["created"].as_u64().unwrap_or(0)));
        return v;
    }
    // skip OpenRouter-only variants (":free", ":batch", …) unless asked for one
    let plain = |m: &&'a Value| model.contains(':') || !id(m).contains(':');
    let in_ns = |m: &&'a Value| ns.is_none_or(|n| id(m).starts_with(&format!("{n}/")));
    let newest = |mut v: Vec<&'a Value>| {
        v.sort_by_key(|m| std::cmp::Reverse(m["created"].as_u64().unwrap_or(0)));
        v
    };
    let mut out: Vec<&'a Value> = vec![];
    // 1. exact full id (groq & co. use "openai/gpt-oss-120b")
    out.extend(models.iter().filter(plain).filter(|m| norm(id(m)) == want));
    // 2. exact name in the provider's namespace (not for "-latest" aliases)
    if !latest {
        out.extend(models.iter().filter(plain).filter(in_ns).filter(|m| name(m) == want));
    }
    // 3. newest models whose name extends ours ("deepseek-v4.1-flash" → "…-1017")
    let ext = if want.ends_with('-') || want.ends_with("-v") { want.clone() } else { format!("{want}-") };
    out.extend(newest(models.iter().filter(plain).filter(in_ns).filter(|m| name(m).starts_with(&ext) && !name(m).contains("image")).collect()));
    let mut seen = std::collections::HashSet::new();
    out.retain(|m| seen.insert(id(m).to_string()));
    out
}

#[cfg(test)]
fn resolve<'a>(models: &'a [Value], p: &Provider, model: &str) -> Option<&'a Value> {
    candidates(models, p, model).into_iter().next()
}

/// The first-party endpoint: exact tag ("xai"), else a regional one ("mistral/eu"),
/// never a priority/flex tier.
fn first_party<'a>(eps: &'a [Value], tag: &str) -> Option<&'a Value> {
    let t = |e: &&'a Value| e["tag"].as_str().unwrap_or("").to_string();
    eps.iter().find(|e| t(e) == tag).or_else(|| {
        eps.iter().find(|e| {
            let tg = t(e);
            tg.split('/').next() == Some(tag) && !["priority", "flex", "spot", "batch"].iter().any(|x| tg.contains(x))
        })
    })
}

/// Per-host prices for one model, cached daily.
fn endpoints(or_id: &str) -> Result<Vec<Value>, String> {
    let path = cache_path("openrouter-endpoints.json");
    let (t, ..) = now();
    let mut all: Value = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
    if let Some(e) = all.get(or_id) {
        if t.saturating_sub(e["fetched"].as_u64().unwrap_or(0)) < ENDPOINT_TTL {
            return Ok(e["endpoints"].as_array().cloned().unwrap_or_default());
        }
    }
    let v = get_json(&format!("{OR}/models/{or_id}/endpoints"), 15)?;
    let eps: Vec<Value> = v.pointer("/data/endpoints")
        .and_then(|e| e.as_array())
        .map(|a| a.iter().map(|e| json!({"tag": e["tag"], "provider": e["provider_name"], "pricing": e["pricing"]})).collect())
        .unwrap_or_default();
    if !all.is_object() {
        all = json!({});
    }
    all[or_id] = json!({"fetched": t, "endpoints": eps});
    let _ = std::fs::write(&path, all.to_string());
    Ok(eps)
}

fn strip_meta(mut p: Value) -> Value {
    if let Some(o) = p.as_object_mut() {
        o.remove("discount");
    }
    p
}

/// A hosted model's context window, from OpenRouter's catalog (cached daily).
pub fn context(p: &Provider, model: &str) -> Option<u64> {
    let models = catalog().ok()?;
    let hit = if p.name == "openrouter" || p.base_url.contains("openrouter.ai") {
        models.iter().find(|m| m["id"].as_str() == Some(model))
    } else {
        candidates(&models, p, model).first().copied()
    };
    hit.and_then(|m| m["ctx"].as_u64()).filter(|c| *c > 0)
}

/// Models running on the user's own hardware.
pub fn is_local(p: &Provider) -> bool {
    let lan = ["localhost", "127.0.0.1", "192.168.", "10.", "172.", "[::1]", ".local"].iter().any(|h| p.base_url.contains(h));
    p.name == "ollama" || p.name == "llamacpp" || (p.custom && (lan || p.api_key().is_none()))
}

/// Work out how `provider:model` is billed. Does network I/O (cached); call off the UI thread.
pub fn lookup(p: &Provider, model: &str, usd_per_kwh: Option<f64>) -> Priced {
    if p.subscription {
        // what the same model costs when paid per token, to show what the plan is worth
        let list = match anthropic(model.rsplit('/').next().unwrap_or(model)) {
            Some(rates) => Priced::Rates { rates, source: "Anthropic price list (built in)".into() },
            None => {
                let mut q = p.clone();
                q.subscription = false;
                lookup(&q, model, None)
            }
        };
        return Priced::Subscription(matches!(list, Priced::Rates { .. }).then(|| Box::new(list)));
    }
    if p.kind == Kind::Anthropic && p.base_url.contains("api.anthropic.com") {
        return match anthropic(model) {
            Some(rates) => Priced::Rates { rates, source: "Anthropic price list (built in)".into() },
            None => Priced::Unknown(format!("{model} isn't in the built-in Anthropic price list")),
        };
    }
    if p.name == "openrouter" || p.base_url.contains("openrouter.ai") {
        let list = catalog().ok().and_then(|ms| ms.into_iter().find(|m| m["id"].as_str() == Some(model))).map(|m| strip_meta(m["pricing"].clone()));
        return Priced::Reported(list);
    }
    if is_local(p) {
        return match (p.watts, usd_per_kwh) {
            (Some(watts), Some(usd_per_kwh)) => Priced::Energy { watts, usd_per_kwh },
            _ => Priced::Free,
        };
    }
    let models = match catalog() {
        Ok(m) => m,
        Err(e) => return Priced::Unknown(format!("couldn't fetch prices from openrouter.ai: {}", crate::term::clip(&e, 80))),
    };
    let cands = candidates(&models, p, model);
    let Some(entry) = cands.first().copied() else {
        return Priced::Unknown(format!("{model} isn't in OpenRouter's price catalog"));
    };
    let or_id = entry["id"].as_str().unwrap_or("").to_string();
    let (_, tag) = namespace(p);
    if let Some(tag) = tag {
        // the best match, or failing that a close relative served by the provider itself
        for c in cands.iter().take(3) {
            let cid = c["id"].as_str().unwrap_or("");
            if let Ok(eps) = endpoints(cid) {
                if let Some(e) = first_party(&eps, tag) {
                    return Priced::Rates {
                        rates: strip_meta(e["pricing"].clone()),
                        source: format!("{}'s own price for {cid}, via openrouter.ai (refreshed daily)", e["provider"].as_str().unwrap_or(tag)),
                    };
                }
            }
        }
    }
    Priced::Rates {
        rates: strip_meta(entry["pricing"].clone()),
        source: format!("openrouter.ai list price for {or_id}; {}'s own price may differ", p.name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(input: u64, output: u64) -> Usage {
        Usage { input, output, ..Default::default() }
    }

    #[test]
    fn anthropic_prices() {
        let r = anthropic("claude-opus-5-5").unwrap();
        // 1M in + 1M out = $4 + $20
        assert!((cost(&r, &u(1_000_000, 1_000_000)) - 24.0).abs() < 1e-9);
        let c = Usage { cache_read: 1_000_000, cache_write: 1_000_000, ..Default::default() };
        assert!((cost(&r, &c) - (0.20 + 5.0)).abs() < 1e-9);
        assert!(anthropic("claude-opus-4-1-20250805").is_some_and(|r| num(&r["prompt"]) == 15e-6));
        assert!(anthropic("claude-opus-4-6").is_some_and(|r| num(&r["prompt"]) == 5e-6));
        // Haiku 5.5 long prompts cost 5×
        let h = anthropic("claude-haiku-5-5").unwrap();
        assert!((cost(&h, &u(100_000, 0)) - 0.01).abs() < 1e-9);
        assert!((cost(&h, &u(200_000, 0)) - 0.10).abs() < 1e-9);
    }

    #[test]
    fn subscriptions_cost_nothing_but_know_the_list_price() {
        let rates = serde_json::json!({"prompt": "0.000003", "completion": "0.000015"});
        let p = Priced::Subscription(Some(Box::new(Priced::Rates { rates, source: String::new() })));
        let u = Usage { input: 1_000_000, output: 100_000, ..Default::default() };
        assert_eq!(p.cost(&u), Some(0.0));
        let list = p.list_cost(&u).unwrap();
        assert!((list - 4.5).abs() < 1e-9, "{list}");
        assert_eq!(Priced::Subscription(None).list_cost(&u), None);
    }

    #[test]
    fn energy() {
        // 300 W for 60 s at $0.20/kWh = 0.005 kWh = $0.001
        let p = Priced::Energy { watts: 300.0, usd_per_kwh: 0.20 };
        let u = Usage { secs: 60.0, ..Default::default() };
        assert!((p.cost(&u).unwrap() - 0.001).abs() < 1e-12);
    }

    #[test]
    fn overrides() {
        let r = json!({"prompt": "0.000002", "completion": "0.000006", "overrides": [
            {"min_prompt_tokens": 200000, "prompt": "0.000004", "completion": "0.000012"}]});
        assert_eq!(effective(&r, 100, 1, 1200)["prompt"], "0.000002");
        assert_eq!(effective(&r, 250_000, 1, 1200)["prompt"], "0.000004");
        let d = json!({"prompt": "1", "overrides": [
            {"utc_days": ["saturday", "sunday"], "prompt": "1"},
            {"utc_start": 100, "utc_end": 400, "utc_days": ["monday","tuesday","wednesday","thursday","friday"], "prompt": "2"},
            {"utc_start": 1000, "utc_end": 0, "utc_days": ["monday","tuesday","wednesday","thursday","friday"], "prompt": "3"}]});
        assert_eq!(effective(&d, 0, 6, 200)["prompt"], "1"); // saturday
        assert_eq!(effective(&d, 0, 2, 200)["prompt"], "2"); // tuesday 02:00
        assert_eq!(effective(&d, 0, 2, 2300)["prompt"], "3"); // tuesday 23:00, wraps midnight
        assert_eq!(effective(&d, 0, 2, 500)["prompt"], "1"); // no override
    }

    #[test]
    fn resolves_ids() {
        let models: Vec<Value> = ["google/gemini-3-flash-preview:batch", "openai/gpt-5.5", "openai/gpt-oss-120b", "x-ai/grok-4.7", "deepseek/deepseek-v4.1-flash-0910",
            "deepseek/deepseek-v4.1-flash-1017", "google/gemini-3-flash", "mistralai/devstral-2512", "deepseek/deepseek-v4-pro"]
            .iter()
            .enumerate()
            .map(|(i, id)| json!({"id": id, "created": i}))
            .collect();
        let prov = |n: &str| Provider {
            name: n.into(), kind: Kind::OpenAi, base_url: String::new(), key_env: None, key: None,
            default_model: None, headers: vec![], extra_body: None, custom: false, watts: None,
            models_url: None, subscription: false,
        };
        let id = |p: &str, m: &str| resolve(&models, &prov(p), m).map(|v| v["id"].as_str().unwrap().to_string());
        assert_eq!(id("openai", "gpt-5.5").as_deref(), Some("openai/gpt-5.5"));
        assert_eq!(id("groq", "openai/gpt-oss-120b").as_deref(), Some("openai/gpt-oss-120b"));
        assert_eq!(id("xai", "grok-4.7").as_deref(), Some("x-ai/grok-4.7"));
        assert_eq!(id("deepseek", "deepseek-v4.1-flash").as_deref(), Some("deepseek/deepseek-v4.1-flash-1017"));
        assert_eq!(id("gemini", "models/gemini-3-flash").as_deref(), Some("google/gemini-3-flash"));
        assert_eq!(id("gemini", "gemini-3-flash-preview").as_deref(), None);
        assert_eq!(id("deepseek", "deepseek-flash").as_deref(), Some("deepseek/deepseek-v4.1-flash-1017"));
        assert_eq!(id("deepseek", "deepseek-chat").as_deref(), Some("deepseek/deepseek-v4.1-flash-1017"));
        assert_eq!(id("deepseek", "deepseek-v4-pro").as_deref(), Some("deepseek/deepseek-v4-pro"));
        assert_eq!(id("mistral", "devstral-latest").as_deref(), Some("mistralai/devstral-2512"));
        assert_eq!(id("mistral", "devstral-2512").as_deref(), Some("mistralai/devstral-2512"));
        assert_eq!(id("openai", "grok-4.7"), None);
    }
}

#[cfg(test)]
mod live {
    use super::*;

    /// cargo test live_prices -- --ignored --nocapture
    #[test]
    #[ignore]
    fn live_prices() {
        let cfg = crate::config::Config::load().unwrap();
        for (prov, model) in [
            ("anthropic", "claude-opus-5-5"),
            ("openai", "gpt-5.5"),
            ("openai", "gpt-5-mini"),
            ("gemini", "models/gemini-3-flash"),
            ("xai", "grok-4.7"),
            ("mistral", "devstral-2512"),
            ("mistral", "mistral-large-latest"),
            ("deepseek", "deepseek-v4.1-flash"),
            ("groq", "openai/gpt-oss-120b"),
            ("openrouter", "anthropic/claude-opus-5.5"),
            ("llamacpp", "Ornith"),
        ] {
            let p = cfg.provider(prov).unwrap();
            let pr = lookup(p, model, None);
            let u = Usage { input: 10_000, output: 1_000, cache_read: 50_000, ..Default::default() };
            println!("{prov}:{model}\n   {}\n   10k in + 50k cached + 1k out = {:?}", pr.describe().replace('\n', "\n   "), pr.cost(&u));
        }
    }
}
