//! Client-side web tools for models without built-in search: `web_search` through one of
//! several search providers, and `web_fetch` (a page as readable text).

use crate::config;
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

/// (name, env var for the key, sign-up page, what it is). Order = auto-pick preference.
pub const PROVIDERS: &[(&str, &str, &str, &str)] = &[
    ("brave", "BRAVE_API_KEY", "api-dashboard.search.brave.com", "Brave Search, own index"),
    ("tinyfish", "TINYFISH_API_KEY", "agent.tinyfish.ai/api-keys", "free up to 12k searches/day; also rescues blocked pages"),
    ("tavily", "TAVILY_API_KEY", "app.tavily.com", "search built for agents, page extracts"),
    ("exa", "EXA_API_KEY", "dashboard.exa.ai", "neural search, page highlights"),
    ("perplexity", "PERPLEXITY_API_KEY", "perplexity.ai/account/api", "Perplexity's ranked web results"),
    ("serper", "SERPER_API_KEY", "serper.dev", "Google results"),
    ("jina", "JINA_API_KEY", "jina.ai", "Jina search"),
    ("searxng", "", "", "your own SearXNG instance, no key (/search searxng http://host:8888)"),
    ("duckduckgo", "", "", "no key needed, but rate-limited and may block automated use"),
];

pub fn is_provider(name: &str) -> bool {
    PROVIDERS.iter().any(|p| p.0 == name)
}

pub fn needs_key(name: &str) -> bool {
    PROVIDERS.iter().any(|p| p.0 == name && !p.1.is_empty())
}

pub fn signup(name: &str) -> &'static str {
    PROVIDERS.iter().find(|p| p.0 == name).map(|p| p.2).unwrap_or("")
}

pub fn key(name: &str) -> Option<String> {
    let env = PROVIDERS.iter().find(|p| p.0 == name).map(|p| p.1).unwrap_or("");
    config::credential(name).or_else(|| if env.is_empty() { None } else { std::env::var(env).ok().filter(|k| !k.trim().is_empty()) })
}

/// Which provider `web_search` uses: the configured one, or the first with a key,
/// then a configured SearXNG, then DuckDuckGo.
pub fn resolve(choice: Option<&str>, searxng: Option<&str>) -> String {
    match choice {
        Some(c) if c != "auto" => c.to_string(),
        _ => PROVIDERS
            .iter()
            .find(|p| !p.1.is_empty() && key(p.0).is_some())
            .map(|p| p.0.to_string())
            .unwrap_or_else(|| if searxng.is_some() { "searxng".into() } else { "duckduckgo".into() }),
    }
}

pub fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "web_search",
            "description": "Search the web. Returns titles, URLs and snippets. Use it for current information, documentation, \
error messages and anything you're unsure about; then web_fetch the most relevant pages to read them.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "The search query"},
                    "count": {"type": "integer", "description": "Number of results (default 8, max 20)"}
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": "web_fetch",
            "description": "Fetch a URL and return it as readable text (HTML is converted to text with links kept). \
Long pages are cut at max_chars; pass start to read further.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http(s) URL"},
                    "start": {"type": "integer", "description": "Character offset to start from (default 0)"},
                    "max_chars": {"type": "integer", "description": "Maximum characters to return (default 20000)"}
                },
                "required": ["url"]
            }
        }),
    ]
}

pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout(Duration::from_secs(45))
        .user_agent(concat!("Mozilla/5.0 (compatible; nib/", env!("CARGO_PKG_VERSION"), ")"))
        .build()
}

fn body(r: Result<ureq::Response, ureq::Error>) -> Result<String, String> {
    match r {
        Ok(resp) => {
            let mut s = String::new();
            resp.into_reader().take(4_000_000).read_to_string(&mut s).map_err(|e| e.to_string())?;
            Ok(s)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let t = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {code}: {}", crate::term::clip(t.trim(), 300)))
        }
        Err(e) => Err(e.to_string()),
    }
}

fn post(url: &str, headers: &[(&str, &str)], payload: Value) -> Result<Value, String> {
    let mut r = agent().post(url).set("Content-Type", "application/json").set("Accept", "application/json");
    for (k, v) in headers {
        r = r.set(k, v);
    }
    let s = body(r.send_string(&payload.to_string()))?;
    serde_json::from_str(&s).map_err(|e| format!("bad JSON from {url}: {e}"))
}

fn get(url: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    let mut r = agent().get(url);
    for (k, v) in headers {
        r = r.set(k, v);
    }
    body(r.call())
}

pub fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn urldecode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() => {
                let hex = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
                out.push(hex(b[i + 1]) << 4 | hex(b[i + 2]));
                i += 3;
                continue;
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hits(arr: Option<&Value>, title: &str, url: &str, snippet: &[&str]) -> Vec<Hit> {
    arr.and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .map(|r| {
                    let text = |k: &str| match &r[k] {
                        Value::String(s) => s.clone(),
                        Value::Array(xs) => xs.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" … "),
                        _ => String::new(),
                    };
                    Hit {
                        title: text(title),
                        url: text(url),
                        snippet: snippet.iter().map(|k| text(k)).find(|s| !s.is_empty()).unwrap_or_default(),
                    }
                })
                .filter(|h| !h.url.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn search(provider: &str, searxng: Option<&str>, query: &str, count: usize) -> Result<Vec<Hit>, String> {
    let k = || key(provider).ok_or_else(|| format!("no {provider} API key: run /login {provider}, or /search to pick another provider"));
    let q = urlencode(query);
    let mut out = match provider {
        "brave" => {
            let key = k()?;
            let s = get(&format!("https://api.search.brave.com/res/v1/web/search?q={q}&count={count}"), &[("X-Subscription-Token", &key), ("Accept", "application/json")])?;
            let v: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
            hits(v.pointer("/web/results"), "title", "url", &["description"])
        }
        "tinyfish" => {
            let key = k()?;
            let s = get(&format!("https://api.search.tinyfish.ai?query={q}"), &[("X-API-Key", &key), ("Accept", "application/json")])?;
            let v: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
            hits(v.get("results"), "title", "url", &["snippet"])
        }
        "tavily" => {
            let v = post("https://api.tavily.com/search", &[("Authorization", &format!("Bearer {}", k()?))], json!({"query": query, "max_results": count}))?;
            hits(v.get("results"), "title", "url", &["content"])
        }
        "exa" => {
            let v = post(
                "https://api.exa.ai/search",
                &[("x-api-key", &k()?)],
                json!({"query": query, "numResults": count, "contents": {"highlights": true}}),
            )?;
            hits(v.get("results"), "title", "url", &["highlights", "summary", "text"])
        }
        "perplexity" => {
            let v = post("https://api.perplexity.ai/search", &[("Authorization", &format!("Bearer {}", k()?))], json!({"query": query, "max_results": count}))?;
            hits(v.get("results"), "title", "url", &["snippet"])
        }
        "serper" => {
            let v = post("https://google.serper.dev/search", &[("X-API-KEY", &k()?)], json!({"q": query, "num": count}))?;
            hits(v.get("organic"), "title", "link", &["snippet"])
        }
        "jina" => {
            let key = k()?;
            let s = get(&format!("https://s.jina.ai/?q={q}"), &[("Authorization", &format!("Bearer {key}")), ("Accept", "application/json"), ("X-Respond-With", "no-content")])?;
            let v: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
            hits(v.get("data"), "title", "url", &["description", "content"])
        }
        "searxng" => {
            let base = searxng.ok_or("no SearXNG URL set: /search searxng http://host:port")?.trim_end_matches('/');
            let s = get(&format!("{base}/search?q={q}&format=json"), &[("Accept", "application/json")])
                .map_err(|e| if e.starts_with("HTTP 403") { format!("{e} (enable the json format under search.formats in SearXNG's settings.yml)") } else { e })?;
            let v: Value = serde_json::from_str(&s).map_err(|e| e.to_string())?;
            hits(v.get("results"), "title", "url", &["content"])
        }
        "duckduckgo" => duckduckgo(&q)?,
        other => return Err(format!("unknown search provider {other}")),
    };
    out.truncate(count);
    Ok(out)
}

fn duckduckgo(q: &str) -> Result<Vec<Hit>, String> {
    let html = get(&format!("https://html.duckduckgo.com/html/?q={q}"), &[])?;
    let mut out = vec![];
    for chunk in html.split("class=\"result__a\"").skip(1) {
        let Some(h) = chunk.find("href=\"") else { continue };
        let rest = &chunk[h + 6..];
        let href = &rest[..rest.find('"').unwrap_or(0)];
        let href = href.replace("&amp;", "&");
        let url = match href.find("uddg=") {
            Some(i) => urldecode(href[i + 5..].split('&').next().unwrap_or("")),
            None if href.starts_with("http") => href.clone(),
            None => continue,
        };
        if url.contains("duckduckgo.com/y.js") {
            continue; // ad
        }
        let title_html = rest.split_once('>').map(|x| x.1).unwrap_or("");
        let title = html_to_text(&title_html[..title_html.find("</a>").unwrap_or(title_html.len())], "");
        let snippet = chunk
            .find("result__snippet")
            .and_then(|i| chunk[i..].split_once('>'))
            .map(|(_, s)| html_to_text(&s[..s.find("</a>").or(s.find("</td>")).or(s.find("</div>")).unwrap_or(s.len())], ""))
            .unwrap_or_default();
        out.push(Hit { title: title.trim().to_string(), url, snippet: snippet.trim().to_string() });
    }
    if out.is_empty() && (html.contains("anomaly") || html.contains("challenge")) {
        return Err("DuckDuckGo blocked the request as automated. Set up a search provider with /search.".into());
    }
    Ok(out)
}

pub fn format_hits(hits: &[Hit]) -> String {
    if hits.is_empty() {
        return "No results.".into();
    }
    let mut s = String::new();
    for (i, h) in hits.iter().enumerate() {
        s.push_str(&format!("{}. {}\n   {}\n", i + 1, h.title.trim(), h.url));
        let snip: String = h.snippet.split_whitespace().collect::<Vec<_>>().join(" ");
        if !snip.is_empty() {
            s.push_str(&format!("   {}\n", crate::term::clip(&snip, 600)));
        }
    }
    s
}

/// Fetch a page; returns (final URL, title, text). With a TinyFish key, pages that block
/// plain requests or only render with JavaScript are retried through TinyFetch.
pub fn fetch(url: &str) -> Result<(String, String, String), String> {
    let direct = fetch_direct(url);
    let thin = matches!(&direct, Ok((_, _, t)) if t.trim().len() < 300);
    if direct.is_err() || thin {
        if let Some(key) = key("tinyfish") {
            if let Ok(r) = tinyfetch(url, &key) {
                if !thin || r.2.trim().len() > direct.as_ref().map(|d| d.2.trim().len()).unwrap_or(0) {
                    return Ok(r);
                }
            }
        }
    }
    direct
}

fn tinyfetch(url: &str, key: &str) -> Result<(String, String, String), String> {
    let v = post("https://api.fetch.tinyfish.ai", &[("X-API-Key", key)], json!({"urls": [url], "format": "markdown", "links": false}))?;
    let r = v.pointer("/results/0").ok_or_else(|| {
        let e = v.pointer("/errors/0/error").and_then(|e| e.as_str()).unwrap_or("no result");
        format!("TinyFetch: {e}")
    })?;
    let text = r["text"].as_str().unwrap_or("").to_string();
    let final_url = r["final_url"].as_str().or(r["url"].as_str()).unwrap_or(url).to_string();
    Ok((final_url, r["title"].as_str().unwrap_or("").to_string(), text))
}

fn fetch_direct(url: &str) -> Result<(String, String, String), String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("only http(s) URLs can be fetched".into());
    }
    let resp = match agent().get(url).set("Accept", "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5").call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let t = r.into_string().unwrap_or_default();
            let text = html_to_text(&t, url);
            return Err(format!("HTTP {code}: {}", crate::term::clip(text.trim(), 400)));
        }
        Err(e) => return Err(e.to_string()),
    };
    let final_url = resp.get_url().to_string();
    let ctype = resp.content_type().to_ascii_lowercase();
    let mut bytes = vec![];
    resp.into_reader().take(5_000_000).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let textual = ctype.starts_with("text/") || ctype.contains("json") || ctype.contains("xml") || ctype.contains("javascript");
    if !textual && bytes.iter().take(4096).any(|b| *b == 0) {
        return Err(format!("{final_url} is {ctype} ({} bytes), not text", bytes.len()));
    }
    let raw = String::from_utf8_lossy(&bytes);
    if ctype.contains("html") || (ctype.is_empty() && raw.trim_start().starts_with('<')) {
        let title = extract_title(&raw);
        Ok((final_url.clone(), title, html_to_text(&raw, &final_url)))
    } else {
        Ok((final_url, String::new(), raw.into_owned()))
    }
}

fn extract_title(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(i) = lower.find("<title") else { return String::new() };
    let Some(j) = lower[i..].find('>') else { return String::new() };
    let start = i + j + 1;
    let end = lower[start..].find("</title").map(|e| start + e).unwrap_or(start);
    decode_entities(html[start..end].trim())
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[..rest.len().min(12)].find(';');
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "hellip" => Some('…'),
                "copy" => Some('©'),
                "rsquo" | "lsquo" => Some('\''),
                "rdquo" | "ldquo" => Some('"'),
                n if n.starts_with("#x") || n.starts_with("#X") => u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32),
                n if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            c.map(|c| (c, e + 1))
        });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn absolute(href: &str, base: &str) -> Option<String> {
    if href.starts_with("http://") || href.starts_with("https://") {
        return Some(href.to_string());
    }
    if base.is_empty() || href.starts_with('#') || href.starts_with("javascript:") || href.starts_with("mailto:") {
        return None;
    }
    let scheme_end = base.find("://")? + 3;
    let host_end = base[scheme_end..].find('/').map(|i| scheme_end + i).unwrap_or(base.len());
    if let Some(h) = href.strip_prefix("//") {
        return Some(format!("{}{h}", &base[..scheme_end]));
    }
    if href.starts_with('/') {
        return Some(format!("{}{href}", &base[..host_end]));
    }
    let dir_end = base[host_end..].rfind('/').map(|i| host_end + i + 1).unwrap_or(base.len());
    let dir = if dir_end > host_end { &base[..dir_end] } else { &base[..host_end] };
    Some(format!("{}{}{href}", dir, if dir.ends_with('/') { "" } else { "/" }))
}

/// HTML → readable text: drops scripts/styles/navigation chrome, keeps headings, list items,
/// table rows and links (as Markdown), collapses whitespace.
pub fn html_to_text(html: &str, base: &str) -> String {
    const SKIP: &[&str] = &["script", "style", "noscript", "svg", "head", "template", "iframe", "select", "button", "form", "nav"];
    const BLOCK: &[&str] = &[
        "p", "div", "section", "article", "main", "header", "footer", "aside", "ul", "ol", "table", "tr", "blockquote", "pre", "hr",
        "br", "dl", "dt", "dd", "figure", "figcaption", "details", "summary",
    ];
    let mut out = String::with_capacity(html.len() / 3);
    let mut pre = 0usize;
    let mut link: Option<(String, usize)> = None;
    let mut i = 0;
    let b = html.as_bytes();
    while i < b.len() {
        if b[i] == b'<' {
            if html[i..].starts_with("<!--") {
                i = html[i..].find("-->").map(|e| i + e + 3).unwrap_or(b.len());
                continue;
            }
            // find the end of the tag, honoring quotes
            let mut j = i + 1;
            let mut q: Option<u8> = None;
            while j < b.len() {
                match (q, b[j]) {
                    (None, b'"' | b'\'') => q = Some(b[j]),
                    (Some(c), x) if c == x => q = None,
                    (None, b'>') => break,
                    _ => {}
                }
                j += 1;
            }
            let tag = &html[i + 1..j.min(b.len())];
            i = j + 1;
            let closing = tag.starts_with('/');
            let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
            if name.is_empty() {
                continue;
            }
            if !closing && SKIP.contains(&name.as_str()) && !tag.ends_with('/') {
                let close = format!("</{name}");
                let lower_rest = html[i..].to_ascii_lowercase();
                i = lower_rest.find(&close).map(|e| i + e).unwrap_or(b.len());
                continue;
            }
            match name.as_str() {
                "pre" => {
                    pre = if closing { pre.saturating_sub(1) } else { pre + 1 };
                    out.push('\n');
                }
                "li" if !closing => out.push_str("\n- "),
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    if closing {
                        out.push_str("\n\n");
                    } else {
                        let n = name[1..].parse::<usize>().unwrap_or(2);
                        out.push_str("\n\n");
                        out.push_str(&"#".repeat(n));
                        out.push(' ');
                    }
                }
                "td" | "th" if !closing => out.push_str(" | "),
                "a" => {
                    if closing {
                        if let Some((href, start)) = link.take() {
                            let text = out[start..].trim().to_string();
                            if !text.is_empty() && text.len() < 200 {
                                out.truncate(start);
                                out.push_str(&format!("[{text}]({href})"));
                            }
                        }
                    } else if let Some(h) = attr(tag, "href").and_then(|h| absolute(&decode_entities(&h), base)) {
                        link = Some((h, out.len()));
                    }
                }
                "code" if pre == 0 => out.push('`'),
                "img" => {
                    if let Some(alt) = attr(tag, "alt").filter(|a| !a.trim().is_empty()) {
                        out.push_str(&format!("[image: {}]", decode_entities(alt.trim())));
                    }
                }
                n if BLOCK.contains(&n) => out.push('\n'),
                _ => {}
            }
            continue;
        }
        let end = html[i..].find('<').map(|e| i + e).unwrap_or(b.len());
        let text = decode_entities(&html[i..end]);
        if pre > 0 {
            out.push_str(&text);
        } else {
            let mut last_space = out.ends_with([' ', '\n']);
            for c in text.chars() {
                if c.is_whitespace() {
                    if !last_space {
                        out.push(' ');
                        last_space = true;
                    }
                } else {
                    out.push(c);
                    last_space = false;
                }
            }
        }
        i = end;
    }
    // tidy: trim lines, at most one blank line in a row
    let mut tidy = String::with_capacity(out.len());
    let mut blank = 0;
    for l in out.lines() {
        let l = l.trim_end();
        if l.trim().is_empty() || l.trim() == "|" {
            blank += 1;
            if blank == 1 && !tidy.is_empty() {
                tidy.push('\n');
            }
            continue;
        }
        blank = 0;
        tidy.push_str(l);
        tidy.push('\n');
    }
    tidy.trim().to_string()
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name).map(|i| from + i) {
        from = i + name.len();
        let before_ok = i == 0 || lower.as_bytes()[i - 1].is_ascii_whitespace();
        let rest = tag[i + name.len()..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let rest = rest[1..].trim_start();
        return Some(match rest.chars().next() {
            Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or("").to_string(),
            _ => rest.split(|c: char| c.is_whitespace() || c == '>').next().unwrap_or("").to_string(),
        });
    }
    None
}

/// Cut text to [start, start+max) on char boundaries, noting what's left.
pub fn window(text: &str, start: usize, max: usize) -> String {
    let total = text.chars().count();
    let body: String = text.chars().skip(start).take(max).collect();
    let end = (start + max).min(total);
    if start == 0 && end >= total {
        return body;
    }
    format!("{body}\n\n[characters {start}–{end} of {total}; call web_fetch with start={end} to read on]")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn html() {
        let h = r#"<html><head><title>T &amp; U</title><style>x{}</style></head><body><nav>menu</nav>
<h1>Hello</h1><p>One &lt;two&gt;   three<br>four <a href="/x?a=1&amp;b=2">link</a></p>
<ul><li>a</li><li>b</li></ul><script>alert(1)</script><pre>  keep
   spaces</pre></body></html>"#;
        assert_eq!(extract_title(h), "T & U");
        let t = html_to_text(h, "https://ex.com/dir/page");
        assert!(t.contains("# Hello"), "{t}");
        assert!(t.contains("One <two> three\nfour [link](https://ex.com/x?a=1&b=2)"), "{t}");
        assert!(t.contains("- a\n- b"), "{t}");
        assert!(t.contains("  keep\n   spaces"), "{t}");
        assert!(!t.contains("alert") && !t.contains("menu"), "{t}");
        assert_eq!(absolute("y.html", "https://ex.com/dir/page"), Some("https://ex.com/dir/y.html".into()));
        assert_eq!(urldecode("https%3A%2F%2Fa.com%2Fb+c"), "https://a.com/b c");
        assert_eq!(urlencode("a b&c"), "a+b%26c");
    }
}
