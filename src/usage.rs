//! `/usage`: how much of a subscription plan's limits you've used.
//!
//! Each plan nib can read is one entry in PLANS: the provider's name and a function that
//! fetches its limit windows. To support another plan, write its fetch function (turn the
//! plan's own usage API into `Window`s) and add it to the list.

use crate::config::Provider;
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One limit, e.g. "5-hour: 31% used, resets in 2h 14m".
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub label: String,
    /// 0–100
    pub percent: f64,
    /// When it starts over (unix seconds), if known.
    pub resets: Option<u64>,
    /// Set when the plan says something other than "ok" (e.g. "limited").
    pub status: Option<String>,
}

type Fetch = fn(&Provider, &str) -> Result<Vec<Window>, String>;

/// Plans whose usage nib can show: (provider, fetch with the provider's key).
const PLANS: &[(&str, Fetch)] = &[("opencode-go", opencode_go)];

pub fn supported(provider: &str) -> bool {
    PLANS.iter().any(|(n, _)| *n == provider)
}

/// The plan's limits, using the provider's key.
pub fn fetch(p: &Provider) -> Result<Vec<Window>, String> {
    let (_, f) = PLANS.iter().find(|(n, _)| *n == p.name).ok_or_else(|| format!("nib can't read {}'s usage yet", p.name))?;
    let key = p.api_key().ok_or_else(|| format!("no key for {} (/login)", p.name))?;
    f(p, &key)
}

fn get_json(url: &str, key: &str) -> Result<Value, String> {
    let resp = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("nib/", env!("CARGO_PKG_VERSION")))
        .build()
        .get(url)
        .set("authorization", &format!("Bearer {key}"))
        .call();
    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(401 | 403, _)) => return Err("the key was refused; /login again".into()),
        Err(ureq::Error::Status(code, r)) => {
            let body: String = r.into_string().unwrap_or_default().chars().take(200).collect();
            return Err(format!("HTTP {code} {}", body.trim()));
        }
        Err(e) => return Err(e.to_string()),
    };
    let s = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&s).map_err(|_| "the usage service answered in a form nib doesn't know".into())
}

// ---------------------------------------------------------------- plans

/// OpenCode Go: {"usage": {"rolling"|"weekly"|"monthly": {"status", "percent", "resetsAt"}}}
fn opencode_go(_: &Provider, key: &str) -> Result<Vec<Window>, String> {
    let v = get_json("https://opencode.ai/inference/go/v1/usage", key)?;
    opencode_go_windows(&v)
}

fn opencode_go_windows(v: &Value) -> Result<Vec<Window>, String> {
    let u = &v["usage"];
    let mut out = vec![];
    for (k, label) in [("rolling", "5-hour"), ("weekly", "Weekly"), ("monthly", "Monthly")] {
        let w = &u[k];
        let Some(percent) = w["percent"].as_f64() else { continue };
        let status = w["status"].as_str().filter(|s| *s != "ok").map(String::from);
        out.push(Window { label: label.into(), percent, resets: w["resetsAt"].as_str().and_then(parse_time), status });
    }
    if out.is_empty() {
        return Err("the usage service answered in a form nib doesn't know".into());
    }
    Ok(out)
}

// ---------------------------------------------------------------- display

/// "2026-12-05T10:01:18.077Z" (or with +hh:mm) → unix seconds
pub fn parse_time(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let tz_at = rest.find(['Z', '+']).or_else(|| rest.rfind('-')).unwrap_or(rest.len());
    let (time, tz) = rest.split_at(tz_at);
    let mut t = time.split(':');
    let h: i64 = t.next()?.parse().ok()?;
    let mi: i64 = t.next()?.parse().ok()?;
    let sec: f64 = t.next().unwrap_or("0").parse().ok()?;
    let offset = match tz.get(..1) {
        Some(sign @ ("+" | "-")) => {
            let (oh, om) = tz[1..].split_once(':').unwrap_or((&tz[1..], "0"));
            let o = oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60;
            if sign == "+" {
                o
            } else {
                -o
            }
        }
        _ => 0,
    };
    // days since 1970-01-01 (Howard Hinnant's algorithm)
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let t = days * 86400 + h * 3600 + mi * 60 + sec as i64 - offset;
    u64::try_from(t).ok()
}

fn until(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    match (d, h) {
        (0, 0) => format!("{}m", m.max(1)),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// Lines for the /usage panel, with colored meters.
pub fn render(windows: &[Window], now: u64) -> String {
    let mut s = String::new();
    for w in windows {
        let pct = w.percent.clamp(0.0, 100.0);
        let filled = ((pct / 100.0) * 24.0).round() as usize;
        let color = if w.status.is_some() || pct >= 90.0 {
            31
        } else if pct >= 70.0 {
            33
        } else {
            32
        };
        let bar = format!("\x1b[{color}m{}\x1b[2m{}\x1b[0m", "█".repeat(filled), "░".repeat(24 - filled));
        let reset = match w.resets {
            Some(t) if t > now => format!("resets in {}", until(t - now)),
            Some(_) => "resetting now".to_string(),
            None => String::new(),
        };
        let status = w.status.as_ref().map(|s| format!("  \x1b[31m{s}\x1b[0m")).unwrap_or_default();
        s.push_str(&format!("  {:<8} {bar} {:>3.0}%  \x1b[2m{reset}\x1b[0m{status}\n", w.label, w.percent));
    }
    s
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn times() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-12-05T10:01:18.077Z"), Some(1796464878));
        assert_eq!(parse_time("2026-12-05T11:01:18+01:00"), Some(1796464878));
        assert_eq!(until(2 * 3600 + 14 * 60), "2h 14m");
        assert_eq!(until(3 * 86400 + 3600), "3d 1h");
    }

    #[test]
    fn opencode_go_shape() {
        let v = json!({"usage": {
            "rolling": {"status": "ok", "percent": 31, "resetsAt": "2026-12-05T10:01:18.077Z"},
            "weekly": {"status": "ok", "percent": 5, "resetsAt": "2026-12-07T00:00:00.000Z"},
            "monthly": {"status": "limited", "percent": 100, "resetsAt": "2027-01-02T19:53:16.000Z"}}});
        let w = opencode_go_windows(&v).unwrap();
        assert_eq!(w.len(), 3);
        assert_eq!(w[0].label, "5-hour");
        assert_eq!(w[0].percent, 31.0);
        assert_eq!(w[2].status.as_deref(), Some("limited"));
        assert!(opencode_go_windows(&json!({})).is_err());
        assert!(supported("opencode-go") && !supported("openai"));
        let r = render(&w, 1796464878 - 3600);
        assert!(r.contains("5-hour") && r.contains("resets in 1h 0m"));
    }
}
