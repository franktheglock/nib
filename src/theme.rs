//! Color themes. A theme maps a handful of semantic names (accent, success, error, …) to
//! colors. Everything nib draws goes through them: the TUI's own widgets look colors up by
//! name, and the basic ANSI colors in rendered text (markdown, diffs, extension output) are
//! mapped onto the theme when parsed, so a theme restyles all of it.
//!
//! Themes live in ~/.config/nib/themes/<name>.json and reload as soon as the file changes:
//!   {"name": "mine", "colors": {"accent": "#5fd7d7", "dim": "244", "error": "red", …}}
//! A color is "default", a basic color name (red, cyan, gray, …), "#rrggbb", or 0–255.
//! Keys left out fall back to the built-in "terminal" theme.

use ratatui::style::Color;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::SystemTime;

/// Semantic color names, with what each one is for (shown to the model and in docs).
pub const KEYS: [(&str, &str); 11] = [
    ("text", "normal text"),
    ("accent", "highlights: the prompt arrow, model name, links, selections"),
    ("success", "finished tool calls, added diff lines"),
    ("error", "errors, failed tool calls, removed diff lines, yolo mode"),
    ("warning", "warnings, permission prompts, auto-edit mode"),
    ("info", "secondary highlights such as headings and code"),
    ("special", "the working spinner, effort level, reasoning"),
    ("dim", "secondary text, hints, borders"),
    ("border", "the input box border and separators"),
    ("selected_fg", "text of the selected row in menus"),
    ("selected_bg", "background of the selected row in menus"),
];

/// Built-in themes: (name, description, colors).
pub const PRESETS: [(&str, &str, &[(&str, &str)]); 4] = [
    (
        "terminal",
        "your terminal's own colors",
        &[
            ("text", "default"),
            ("accent", "cyan"),
            ("success", "green"),
            ("error", "red"),
            ("warning", "yellow"),
            ("info", "blue"),
            ("special", "magenta"),
            ("dim", "darkgray"),
            ("border", "darkgray"),
            ("selected_fg", "black"),
            ("selected_bg", "cyan"),
        ],
    ),
    (
        "circuit",
        "solder-mask green and gold",
        &[
            ("text", "#e8ecdf"),
            ("accent", "#e2b65c"),
            ("success", "#7bd88f"),
            ("error", "#f2777a"),
            ("warning", "#f0c674"),
            ("info", "#5fc4b8"),
            ("special", "#c3a6ff"),
            ("dim", "#6f8a7d"),
            ("border", "#2f5a48"),
            ("selected_fg", "#0b3327"),
            ("selected_bg", "#e2b65c"),
        ],
    ),
    (
        "dusk",
        "soft violet and blue",
        &[
            ("text", "#dcd7f0"),
            ("accent", "#8fb3ff"),
            ("success", "#9ece9a"),
            ("error", "#ff8a9a"),
            ("warning", "#f5c78e"),
            ("info", "#7dcfe0"),
            ("special", "#c9a0ff"),
            ("dim", "#6e6a86"),
            ("border", "#3b3852"),
            ("selected_fg", "#1b1a29"),
            ("selected_bg", "#8fb3ff"),
        ],
    ),
    (
        "paper",
        "for light terminal backgrounds",
        &[
            ("text", "#24292f"),
            ("accent", "#0969da"),
            ("success", "#1a7f37"),
            ("error", "#cf222e"),
            ("warning", "#9a6700"),
            ("info", "#8250df"),
            ("special", "#bf3989"),
            ("dim", "#6e7781"),
            ("border", "#d0d7de"),
            ("selected_fg", "#ffffff"),
            ("selected_bg", "#0969da"),
        ],
    ),
];

#[derive(Clone)]
pub struct Theme {
    pub name: String,
    /// The color specs as written (for extensions and /theme).
    pub specs: Vec<(String, String)>,
    colors: Vec<(String, Color)>,
}

impl Theme {
    pub fn get(&self, key: &str) -> Color {
        self.colors.iter().find(|(k, _)| k == key).map(|(_, c)| *c).unwrap_or(Color::Reset)
    }

    /// For extensions: each key's spec and the ANSI escape that sets it as the foreground.
    pub fn to_json(&self) -> Value {
        let mut colors = Map::new();
        let mut ansi = Map::new();
        for (k, spec) in &self.specs {
            colors.insert(k.clone(), json!(spec));
            ansi.insert(k.clone(), json!(fg_escape(self.get(k))));
        }
        json!({"name": self.name, "colors": colors, "ansi": ansi})
    }
}

/// The SGR sequence that sets `c` as the foreground.
pub fn fg_escape(c: Color) -> String {
    match c {
        Color::Reset => "\x1b[39m".into(),
        Color::Black => "\x1b[30m".into(),
        Color::Red => "\x1b[31m".into(),
        Color::Green => "\x1b[32m".into(),
        Color::Yellow => "\x1b[33m".into(),
        Color::Blue => "\x1b[34m".into(),
        Color::Magenta => "\x1b[35m".into(),
        Color::Cyan => "\x1b[36m".into(),
        Color::Gray => "\x1b[37m".into(),
        Color::DarkGray => "\x1b[90m".into(),
        Color::LightRed => "\x1b[91m".into(),
        Color::LightGreen => "\x1b[92m".into(),
        Color::LightYellow => "\x1b[93m".into(),
        Color::LightBlue => "\x1b[94m".into(),
        Color::LightMagenta => "\x1b[95m".into(),
        Color::LightCyan => "\x1b[96m".into(),
        Color::White => "\x1b[97m".into(),
        Color::Indexed(n) => format!("\x1b[38;5;{n}m"),
        Color::Rgb(r, g, b) => format!("\x1b[38;2;{r};{g};{b}m"),
    }
}

pub fn parse_color(s: &str) -> Option<Color> {
    let s = s.trim().to_ascii_lowercase();
    if let Some(h) = s.strip_prefix('#') {
        if h.len() == 6 {
            let n = u32::from_str_radix(h, 16).ok()?;
            return Some(Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8));
        }
        if h.len() == 3 {
            let n = u32::from_str_radix(h, 16).ok()?;
            let d = |x: u32| ((x & 0xf) * 17) as u8;
            return Some(Color::Rgb(d(n >> 8), d(n >> 4), d(n)));
        }
        return None;
    }
    if let Ok(n) = s.parse::<u8>() {
        return Some(Color::Indexed(n));
    }
    Some(match s.replace(['_', '-', ' '], "").as_str() {
        "default" | "reset" | "none" => Color::Reset,
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" | "purple" => Color::Magenta,
        "cyan" => Color::Cyan,
        "gray" | "grey" => Color::Gray,
        "darkgray" | "darkgrey" => Color::DarkGray,
        "lightred" => Color::LightRed,
        "lightgreen" => Color::LightGreen,
        "lightyellow" => Color::LightYellow,
        "lightblue" => Color::LightBlue,
        "lightmagenta" => Color::LightMagenta,
        "lightcyan" => Color::LightCyan,
        "white" => Color::White,
        _ => return None,
    })
}

pub fn dir() -> PathBuf {
    crate::config::config_dir().join("themes")
}

fn file(name: &str) -> PathBuf {
    dir().join(format!("{name}.json"))
}

/// Build a theme from (key, spec) pairs over the "terminal" defaults. Returns the theme and
/// any keys or colors that weren't understood.
fn build(name: &str, pairs: &[(String, String)]) -> (Theme, Vec<String>) {
    let mut specs: Vec<(String, String)> = PRESETS[0].2.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let mut problems = vec![];
    for (k, v) in pairs {
        match specs.iter_mut().find(|(sk, _)| sk == k) {
            Some(slot) if parse_color(v).is_some() => slot.1 = v.clone(),
            Some(_) => problems.push(format!("{k}: can't read color {v:?}")),
            None => problems.push(format!("unknown key {k:?}")),
        }
    }
    let colors = specs.iter().map(|(k, v)| (k.clone(), parse_color(v).unwrap_or(Color::Reset))).collect();
    (Theme { name: name.to_string(), specs, colors }, problems)
}

/// Load a theme by name: a file in the themes folder, else a preset.
pub fn load(name: &str) -> Result<(Theme, Vec<String>), String> {
    let f = file(name);
    if let Ok(text) = std::fs::read_to_string(&f) {
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", f.display()))?;
        let obj = v.get("colors").unwrap_or(&v).as_object().ok_or_else(|| format!("{}: expected {{\"colors\": {{…}}}}", f.display()))?;
        let pairs: Vec<(String, String)> = obj
            .iter()
            .filter(|(k, _)| k.as_str() != "name")
            .map(|(k, v)| (k.clone(), v.as_str().map(String::from).unwrap_or_else(|| v.to_string())))
            .collect();
        return Ok(build(name, &pairs));
    }
    match PRESETS.iter().find(|p| p.0 == name) {
        Some(p) => Ok(build(name, &p.2.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>())),
        None => Err(format!("no theme named {name:?} (try /theme)")),
    }
}

/// Every theme: presets first, then the user's own files. (name, description)
pub fn list() -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = PRESETS.iter().map(|p| (p.0.to_string(), p.1.to_string())).collect();
    if let Ok(rd) = std::fs::read_dir(dir()) {
        let mut own: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension()? != "json" {
                    return None;
                }
                Some(p.file_stem()?.to_string_lossy().to_string())
            })
            .filter(|n| !PRESETS.iter().any(|p| p.0 == n))
            .collect();
        own.sort();
        v.extend(own.into_iter().map(|n| (n, "your own".to_string())));
    }
    v
}

// ---------------------------------------------------------------- the current theme

struct Current {
    theme: Theme,
    /// The theme file's modification time when loaded, to reload it when it changes.
    mtime: Option<SystemTime>,
}

static CURRENT: RwLock<Option<Current>> = RwLock::new(None);

fn mtime(name: &str) -> Option<SystemTime> {
    std::fs::metadata(file(name)).and_then(|m| m.modified()).ok()
}

/// The theme in use.
pub fn current() -> Theme {
    if let Some(c) = CURRENT.read().unwrap().as_ref() {
        return c.theme.clone();
    }
    load("terminal").map(|t| t.0).unwrap()
}

pub fn color(key: &str) -> Color {
    match CURRENT.read().unwrap().as_ref() {
        Some(c) => c.theme.get(key),
        None => PRESETS[0].2.iter().find(|(k, _)| *k == key).and_then(|(_, v)| parse_color(v)).unwrap_or(Color::Reset),
    }
}

/// Switch to a theme (not saved; see `save`).
pub fn set(name: &str) -> Result<Vec<String>, String> {
    let (theme, problems) = load(name)?;
    *CURRENT.write().unwrap() = Some(Current { theme, mtime: mtime(name) });
    Ok(problems)
}

/// Reload the current theme if its file changed. Returns true if it did.
pub fn refresh() -> bool {
    let name = match CURRENT.read().unwrap().as_ref() {
        Some(c) => {
            if mtime(&c.theme.name) == c.mtime {
                return false;
            }
            c.theme.name.clone()
        }
        None => return false,
    };
    match load(&name) {
        Ok((theme, _)) => {
            *CURRENT.write().unwrap() = Some(Current { theme, mtime: mtime(&name) });
            true
        }
        Err(_) => false,
    }
}

pub fn save(name: &str) {
    let _ = crate::config::edit_config(|c| {
        c.insert("theme".into(), json!(name));
    });
}

/// For the system prompt: how to make a theme.
pub fn prompt() -> String {
    let keys: Vec<String> = KEYS.iter().map(|(k, d)| format!("{k} ({d})")).collect();
    format!(
        "- Theme: the user can ask you to design a color theme for nib. Write {}/<name>.json as {{\"colors\": {{…}}}} with any of these keys: {}. \
A color is \"default\", a basic name (red, cyan, darkgray, …), \"#rrggbb\" or 0–255. Keys left out use the terminal's colors. \
Tell the user to run /theme <name> to switch; once it's active, edits to the file show up immediately, so you can refine it together. \
Built-in themes: {}.\n",
        short_dir(),
        keys.join(", "),
        PRESETS.iter().map(|p| p.0).collect::<Vec<_>>().join(", ")
    )
}

fn short_dir() -> String {
    let d = dir();
    let home = crate::config::home();
    d.strip_prefix(&home).map(|r| format!("~/{}", r.display())).unwrap_or_else(|_| d.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn colors_and_presets() {
        assert_eq!(parse_color("#ff8000"), Some(Color::Rgb(255, 128, 0)));
        assert_eq!(parse_color("#f80"), Some(Color::Rgb(255, 136, 0)));
        assert_eq!(parse_color("244"), Some(Color::Indexed(244)));
        assert_eq!(parse_color("Dark Gray"), Some(Color::DarkGray));
        assert_eq!(parse_color("nope"), None);
        for p in PRESETS {
            let (t, problems) = build(p.0, &p.2.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>());
            assert!(problems.is_empty(), "{}: {problems:?}", p.0);
            assert_eq!(t.specs.len(), KEYS.len());
        }
        let (t, problems) = build("x", &[("accent".into(), "#010203".into()), ("bogus".into(), "red".into())]);
        assert_eq!(t.get("accent"), Color::Rgb(1, 2, 3));
        assert_eq!(t.get("error"), Color::Red);
        assert_eq!(problems.len(), 1);
    }
}
