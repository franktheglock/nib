//! Self-extension: tools, slash commands, hooks and skills defined by files the user (or the
//! agent itself) writes under ~/.config/nib/ or the project's .nib/ directory.
//!
//!   tools/<name>[.sh|.py|…]      a script with a `nib: {json}` header line; input JSON on stdin
//!   commands/<name>.md           a prompt template for /<name>; executables run and print
//!   hooks/<event>[…]             before_tool / after_tool / turn_end handlers
//!   skills/<name>/SKILL.md       instructions the model reads when relevant
//!
//! Project directories run code, so they're only loaded once the user trusts them (/trust).

use crate::config;
use serde_json::{json, Map, Value};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const KINDS: [&str; 5] = ["tools", "commands", "hooks", "skills", "extensions"];
pub const EVENTS: [&str; 3] = ["before_tool", "after_tool", "turn_end"];
pub const BUILTIN_TOOLS: [&str; 6] = ["bash", "read_file", "write_file", "edit_file", "web_search", "web_fetch"];

pub struct Tool {
    pub name: String,
    pub description: String,
    pub schema: Value,
    pub path: PathBuf,
    pub readonly: bool,
    pub timeout: u64,
}

pub struct Cmd {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    /// Prompt template (.md files); None = run the script.
    pub template: Option<String>,
}

pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

#[derive(Default)]
pub struct Ext {
    pub tools: Vec<Tool>,
    pub commands: Vec<Cmd>,
    pub skills: Vec<Skill>,
    pub hooks: Vec<(String, PathBuf)>,
    /// Files that couldn't be loaded, with the reason.
    pub problems: Vec<String>,
    /// Fingerprint of the extension directories, to notice changes.
    pub stamp: u64,
    /// The project's .nib directory, if any, and whether it's trusted.
    pub project: Option<(PathBuf, bool)>,
}

pub fn user_dir() -> PathBuf {
    config::config_dir()
}

/// The nearest .nib directory from cwd up to the git root.
pub fn project_dir(cwd: &Path) -> Option<PathBuf> {
    for d in cwd.ancestors() {
        let p = d.join(".nib");
        if p.is_dir() && d != config::home() {
            return Some(p);
        }
        if d.join(".git").exists() {
            break;
        }
    }
    None
}

fn trusted_path() -> PathBuf {
    config::data_dir().join("trusted.json")
}

pub fn is_trusted(dir: &Path) -> bool {
    let list: Vec<String> = std::fs::read_to_string(trusted_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    list.iter().any(|p| Path::new(p) == dir)
}

pub fn set_trusted(dir: &Path, yes: bool) -> Result<(), String> {
    let mut list: Vec<String> = std::fs::read_to_string(trusted_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    list.retain(|p| Path::new(p) != dir);
    if yes {
        list.push(dir.display().to_string());
    }
    let _ = std::fs::create_dir_all(config::data_dir());
    std::fs::write(trusted_path(), serde_json::to_string_pretty(&list).unwrap_or_default()).map_err(|e| e.to_string())
}

/// Directories to load, user first so the project's definitions win on name clashes.
fn roots(cwd: &Path) -> Vec<PathBuf> {
    let mut r = vec![user_dir()];
    if let Some(p) = project_dir(cwd).filter(|p| is_trusted(p)) {
        r.push(p);
    }
    r
}

/// Where long-running extension programs live, user-wide first (project ones win on clashes).
pub fn extension_dirs(cwd: &Path) -> Vec<PathBuf> {
    roots(cwd).into_iter().map(|r| r.join("extensions")).collect()
}

/// Skill folders other agents share (`npx skills` installs here), lowest priority first:
/// user-wide ~/.claude, ~/.config/agents, ~/.agents, then the project's .claude and .agents
/// folders from the git root down to cwd. nib's own skills/ folders load after these and win.
/// Skills are only instructions, so project ones load without /trust.
pub fn shared_skill_dirs(cwd: &Path) -> Vec<PathBuf> {
    let home = config::home();
    let mut v = vec![home.join(".claude/skills"), home.join(".config/agents/skills"), home.join(".agents/skills")];
    let mut proj = vec![];
    for d in cwd.ancestors() {
        if d == home {
            break;
        }
        proj.push(d.join(".agents/skills"));
        proj.push(d.join(".claude/skills"));
        if d.join(".git").exists() {
            break;
        }
    }
    v.extend(proj.into_iter().rev());
    v.retain(|d| d.is_dir());
    v.dedup();
    v
}

fn load_skills(dir: &Path, x: &mut Ext) {
    for d in files(dir) {
        let f = d.join("SKILL.md");
        let Ok(text) = std::fs::read_to_string(&f) else { continue };
        let (fm, body) = front_matter(&text);
        let get = |k: &str| fm.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone()).filter(|v| !v.is_empty());
        let name = get("name").unwrap_or_else(|| stem(&d));
        let description = get("description").unwrap_or_else(|| body.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim_start_matches('#').trim().to_string());
        x.skills.retain(|s| s.name != name);
        x.skills.push(Skill { name, description, path: f });
    }
}

/// Cheap fingerprint of every extension file's name, size and mtime.
pub fn stamp(cwd: &Path) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let proj = project_dir(cwd);
    (proj.as_ref().map(|p| is_trusted(p))).hash(&mut h);
    proj.hash(&mut h);
    let dirs = shared_skill_dirs(cwd)
        .into_iter()
        .map(|d| ("skills", d))
        .chain(roots(cwd).into_iter().flat_map(|r| KINDS.map(|k| (k, r.join(k)))));
    for (kind, dir) in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            if e.file_name() == "node_modules" {
                continue;
            }
            e.file_name().hash(&mut h);
            let mut paths = vec![e.path()];
            if kind == "skills" {
                paths.push(e.path().join("SKILL.md"));
            }
            if kind == "extensions" && e.path().is_dir() {
                // a folder extension: watch the files directly inside it
                if let Ok(rd) = std::fs::read_dir(e.path()) {
                    paths.extend(rd.flatten().map(|f| f.path()).filter(|f| f.is_file()));
                }
            }
            for p in paths {
                if let Ok(m) = std::fs::metadata(&p) {
                    m.len().hash(&mut h);
                    if let Ok(t) = m.modified() {
                        t.hash(&mut h);
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        m.permissions().mode().hash(&mut h);
                    }
                }
            }
        }
    }
    h.finish()
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Front matter `key: value` lines between `---` fences; returns (fields, body). Top-level keys
/// only; a YAML block scalar (`key: >-` or `key: |` with indented lines after it) or an empty
/// value followed by indented lines is joined into one line.
fn front_matter(text: &str) -> (Vec<(String, String)>, &str) {
    let t = text.trim_start_matches('\u{feff}');
    let Some(rest) = t.strip_prefix("---") else { return (vec![], t) };
    let Some(end) = rest.find("\n---") else { return (vec![], t) };
    let mut fields: Vec<(String, String)> = vec![];
    let mut open = false; // the last key takes indented continuation lines
    for l in rest[..end].lines() {
        if l.starts_with([' ', '\t']) {
            if let Some((_, v)) = fields.last_mut().filter(|_| open) {
                let piece = l.trim();
                if !piece.is_empty() {
                    if !v.is_empty() {
                        v.push(' ');
                    }
                    v.push_str(piece);
                }
            }
            continue;
        }
        let Some((k, v)) = l.split_once(':') else {
            open = false;
            continue;
        };
        let v = v.trim();
        open = matches!(v, "" | ">" | ">-" | ">+" | "|" | "|-" | "|+");
        fields.push((k.trim().to_string(), if open { String::new() } else { v.trim_matches(['"', '\'']).to_string() }));
    }
    let body = rest[end + 4..].trim_start_matches(['-']).trim_start_matches(['\r', '\n']);
    (fields, body)
}

/// Whether a file can be run as an extension script (by extension or executable bit).
pub fn runnable(p: &Path) -> bool {
    is_runnable(p)
}

fn is_runnable(p: &Path) -> bool {
    if interpreter(p).is_some() {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = std::fs::metadata(p) {
            return m.is_file() && m.permissions().mode() & 0o111 != 0;
        }
    }
    false
}

fn interpreter(p: &Path) -> Option<&'static str> {
    Some(match p.extension()?.to_str()? {
        "sh" => "sh",
        "bash" => "bash",
        "py" => "python3",
        "js" | "mjs" => "node",
        "rb" => "ruby",
        "pl" => "perl",
        "lua" => "lua",
        _ => return None,
    })
}

fn stem(p: &Path) -> String {
    let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    match n.split_once('.') {
        Some((s, _)) if !s.is_empty() => s.to_string(),
        _ => n,
    }
}

/// A command line for running an extension file.
pub fn command_for(p: &Path) -> Command {
    match interpreter(p) {
        Some(i) => {
            // .sh/.bash scripts run in the same shell as commands (Git Bash on Windows)
            let i = if matches!(i, "sh" | "bash") { crate::tools::shell() } else { i };
            let mut c = Command::new(i);
            c.arg(p);
            c
        }
        None => Command::new(p),
    }
}

/// The `nib: {...}` header of a tool script, within its first 40 lines.
fn tool_header(text: &str) -> Option<Result<Map<String, Value>, String>> {
    for l in text.lines().take(40) {
        let Some(i) = l.find("nib:") else { continue };
        let j = l[i..].trim_start_matches("nib:").trim();
        if !j.starts_with('{') {
            continue;
        }
        return Some(match serde_json::from_str::<Value>(j) {
            Ok(Value::Object(m)) => Ok(m),
            Ok(_) => Err("header isn't a JSON object".into()),
            Err(e) => Err(format!("bad header JSON: {e}")),
        });
    }
    None
}

fn parse_tool(path: &Path) -> Result<Tool, String> {
    let name = stem(path);
    if !valid_name(&name) {
        return Err("tool names may only use letters, digits, - and _".into());
    }
    if BUILTIN_TOOLS.contains(&name.as_str()) {
        return Err(format!("{name} is a built-in tool"));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(16_384)]);
    let h = tool_header(&text).ok_or("no `nib: {\"description\": …}` header line")??;
    let description = h.get("description").and_then(|v| v.as_str()).ok_or("header needs a \"description\"")?.to_string();
    let schema = if let Some(s) = h.get("input_schema").filter(|s| s.is_object()) {
        s.clone()
    } else {
        let mut props = Map::new();
        let mut required = vec![];
        if let Some(Value::Object(ps)) = h.get("params") {
            for (k, v) in ps {
                let (key, optional) = match k.strip_suffix('?') {
                    Some(k) => (k.to_string(), true),
                    None => (k.clone(), false),
                };
                let prop = match v {
                    Value::String(d) => json!({"type": "string", "description": d}),
                    Value::Object(_) => v.clone(),
                    _ => json!({"type": "string"}),
                };
                props.insert(key.clone(), prop);
                if !optional {
                    required.push(json!(key));
                }
            }
        }
        json!({"type": "object", "properties": props, "required": required})
    };
    if !is_runnable(path) {
        return Err("not executable (chmod +x it, or use a .sh/.py/.js/.rb/.pl/.lua extension)".into());
    }
    Ok(Tool {
        name,
        description,
        schema,
        path: path.to_path_buf(),
        readonly: h.get("readonly").and_then(|v| v.as_bool()).unwrap_or(false),
        timeout: h.get("timeout").and_then(|v| v.as_u64()).unwrap_or(120).clamp(1, 3600),
    })
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    !n.starts_with('.') && !n.ends_with('~') && !n.ends_with(".swp") && !n.eq_ignore_ascii_case("readme.md")
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

pub fn load(cwd: &Path) -> Ext {
    let mut x = Ext { stamp: stamp(cwd), project: project_dir(cwd).map(|p| { let t = is_trusted(&p); (p, t) }), ..Default::default() };
    for d in shared_skill_dirs(cwd) {
        load_skills(&d, &mut x);
    }
    for root in roots(cwd) {
        let short = |p: &Path| {
            let home = config::home();
            p.strip_prefix(&home).map(|r| format!("~/{}", r.display())).unwrap_or_else(|_| p.display().to_string())
        };
        for p in files(&root.join("tools")) {
            if p.is_dir() {
                continue;
            }
            match parse_tool(&p) {
                Ok(t) => {
                    x.tools.retain(|o| o.name != t.name);
                    x.tools.push(t);
                }
                Err(e) => x.problems.push(format!("{}: {e}", short(&p))),
            }
        }
        for p in files(&root.join("commands")) {
            let name = stem(&p);
            if !valid_name(&name) || p.is_dir() {
                continue;
            }
            let cmd = if p.extension().is_some_and(|e| e == "md") {
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                let (fm, body) = front_matter(&text);
                let desc = fm
                    .iter()
                    .find(|(k, _)| k == "description")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| body.lines().find(|l| !l.trim().is_empty()).map(|l| crate::term::clip(l.trim_start_matches('#').trim(), 60)).unwrap_or_default());
                Cmd { name, description: desc, path: p.clone(), template: Some(body.to_string()) }
            } else if is_runnable(&p) {
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                let desc = tool_header(&text)
                    .and_then(|h| h.ok())
                    .and_then(|h| h.get("description").and_then(|d| d.as_str()).map(String::from))
                    .unwrap_or_else(|| format!("runs {}", short(&p)));
                Cmd { name, description: desc, path: p.clone(), template: None }
            } else {
                x.problems.push(format!("{}: not executable and not a .md template", short(&p)));
                continue;
            };
            x.commands.retain(|c| c.name != cmd.name);
            x.commands.push(cmd);
        }
        for p in files(&root.join("hooks")) {
            let n = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            match EVENTS.iter().find(|e| n.starts_with(*e)) {
                Some(e) if is_runnable(&p) => x.hooks.push((e.to_string(), p)),
                Some(_) => x.problems.push(format!("{}: not executable", short(&p))),
                None => x.problems.push(format!("{}: hook names must start with before_tool, after_tool or turn_end", short(&p))),
            }
        }
        load_skills(&root.join("skills"), &mut x);
    }
    x
}

impl Ext {
    pub fn definitions(&self) -> Vec<Value> {
        self.tools.iter().map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.schema})).collect()
    }

    pub fn tool(&self, name: &str) -> Option<&Tool> {
        self.tools.iter().find(|t| t.name == name)
    }

    pub fn command(&self, name: &str) -> Option<&Cmd> {
        self.commands.iter().find(|c| c.name == name)
    }

    pub fn hooks<'a>(&'a self, event: &'a str) -> impl Iterator<Item = &'a PathBuf> + 'a {
        self.hooks.iter().filter(move |(e, _)| e == event).map(|(_, p)| p)
    }

    /// Names of everything loaded, for change notes.
    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.tools.iter().map(|t| format!("tool {}", t.name)).collect();
        v.extend(self.commands.iter().map(|c| format!("/{}", c.name)));
        v.extend(self.hooks.iter().map(|(e, p)| format!("{e} hook {}", p.file_name().unwrap_or_default().to_string_lossy())));
        v.extend(self.skills.iter().map(|s| format!("skill {}", s.name)));
        v
    }

    /// The system-prompt section that teaches the model to extend itself.
    pub fn prompt(&self, cwd: &Path) -> String {
        let user = user_dir();
        let home = config::home();
        let short = |p: &Path| p.strip_prefix(&home).map(|r| format!("~/{}", r.display())).unwrap_or_else(|_| p.display().to_string());
        let proj = match &self.project {
            Some((p, true)) => format!("{} (trusted)", short(p)),
            Some((p, false)) => format!("{} (NOT loaded until the user runs /trust)", short(p)),
            None => format!("{}/.nib/ (none yet; loaded only after the user runs /trust)", short(cwd)),
        };
        let mut s = format!(
            "
# Extending yourself
You can give yourself new tools, slash commands, hooks and skills by writing files. They load automatically before your next request.
Directories: user-wide {u}/{{tools,commands,hooks,skills}}/ (prefer this), or for one project {proj}.
- Tool: a script in tools/ named after the tool (tools/cpu_temp.sh → tool `cpu_temp`), runnable via its extension (.sh .py .js .rb .pl .lua) or chmod +x. Within its first lines it needs a header comment:
  # nib: {{\"description\": \"What it does and when to use it\", \"params\": {{\"path\": \"File to check\", \"limit?\": \"optional: max lines\"}}, \"readonly\": true}}
  Inputs arrive as JSON on stdin and as env vars NIB_<PARAM> (uppercased). Print the result to stdout; exit non-zero on failure. \"readonly\": true runs it without asking the user (only for tools that change nothing). Optional: \"timeout\" seconds (default 120), \"input_schema\" (full JSON schema instead of params). Run the script yourself once with bash to test it.
- Command: commands/<name>.md is a prompt template for /<name>: $ARGUMENTS becomes the text after the command; optional front matter `description:`. A runnable commands/<name> script instead runs with the arguments and shows its output.
- Hook: runnable hooks/before_tool*, hooks/after_tool*, hooks/turn_end* receive the event as JSON on stdin ({{\"event\", \"tool\", \"input\", \"output\", \"is_error\", \"cwd\"}}). before_tool exiting 2 blocks the call (stdout is the reason); after_tool's stdout is appended to the tool result; turn_end exiting 2 sends its stdout back to you to keep working (e.g. run the tests).
- Skill: skills/<name>/SKILL.md with front matter `name:` and `description:`; read it with read_file when it's relevant.
- Extension (for UI and anything stateful): a long-running program extensions/<name>.py or .mjs (or a folder with main.py/main.mjs) using nib's SDK (`import nib` in Python, `import nib from \"nib\"` in JS). It can register commands, tools and keyboard shortcuts, react to events (block or rewrite tool calls, transform input), and drive the UI: dialogs (select, confirm, input, editor), status-bar text, widgets above or below the input, a custom footer or header, the working message, and custom full-screen or overlay components. Read the SDK's own docs before writing one: {sdk}/nib.py and {sdk}/nib.mjs. Extensions restart automatically when their files change.
- MCP server (to use an existing one): add it under \"mcpServers\" in {cfg} (same format as Claude Code: {{\"name\": {{\"command\": \"npx\", \"args\": [...], \"env\": {{...}}}}}} for a local server, {{\"name\": {{\"type\": \"http\", \"url\": \"...\", \"headers\": {{\"Authorization\": \"Bearer ${{TOKEN}}\"}}}}}} for a remote one; ${{VAR}} reads the environment). Edit the JSON carefully, keeping the rest, then ask the user to run /reload; /mcp shows status. Its tools appear as mcp__<server>__<tool>.
{theme}",
            u = short(&user),
            sdk = short(&crate::host::sdk_dir()),
            cfg = short(&config::config_dir().join("config.json")),
            theme = crate::theme::prompt(),
        );
        if !self.skills.is_empty() {
            s.push_str("\nSkills available (read the file before doing a task it covers):\n");
            for k in &self.skills {
                s.push_str(&format!("- {}: {} ({})\n", k.name, k.description, short(&k.path)));
            }
        }
        if !self.commands.is_empty() {
            let cmds: Vec<String> = self.commands.iter().map(|c| format!("/{}", c.name)).collect();
            s.push_str(&format!("\nCustom commands the user has: {}\n", cmds.join(", ")));
        }
        s
    }
}

/// Fill a command template: $ARGUMENTS, $1…$9; arguments are appended if there's no placeholder.
pub fn expand(template: &str, args: &str) -> String {
    let words: Vec<&str> = args.split_whitespace().collect();
    let mut out = template.replace("$ARGUMENTS", args);
    for i in (1..=9).rev() {
        out = out.replace(&format!("${i}"), words.get(i - 1).copied().unwrap_or(""));
    }
    if !template.contains("$ARGUMENTS") && !(1..=9).any(|i| template.contains(&format!("${i}"))) && !args.is_empty() {
        out.push_str("\n\n");
        out.push_str(args);
    }
    out
}

/// Environment for an extension: NIB_<KEY> for each scalar input, plus NIB_CWD.
pub fn env_for(input: &Value, cwd: &Path) -> Vec<(String, String)> {
    let mut env = vec![("NIB_CWD".to_string(), cwd.display().to_string())];
    if let Some(o) = input.as_object() {
        for (k, v) in o {
            let val = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Null => continue,
                other => other.to_string(),
            };
            let key: String = k.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
            env.push((format!("NIB_{key}"), val));
        }
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn headers_and_templates() {
        let h = tool_header("#!/bin/sh\n# nib: {\"description\": \"d\", \"params\": {\"a\": \"x\", \"b?\": \"y\"}}\necho").unwrap().unwrap();
        assert_eq!(h["description"], "d");
        assert_eq!(expand("Review $1 then $ARGUMENTS", "x y"), "Review x then x y");
        assert_eq!(expand("Do it", "now"), "Do it\n\nnow");
        let (fm, body) = front_matter("---\ndescription: hi there\n---\nBody $ARGUMENTS\n");
        assert_eq!(fm[0], ("description".to_string(), "hi there".to_string()));
        assert_eq!(body, "Body $ARGUMENTS\n");
        let env = env_for(&json!({"city": "Paris", "n": 3, "x-y": true}), Path::new("/p"));
        assert!(env.contains(&("NIB_CITY".into(), "Paris".into())) && env.contains(&("NIB_X_Y".into(), "true".into())));
    }

    #[test]
    fn yaml_block_descriptions() {
        let (fm, _) = front_matter("---\nname: web\ndescription: >-\n  Review UI code\n  for accessibility.\nmetadata:\n  author: x\nlicense: MIT\n---\nbody");
        let get = |k: &str| fm.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str());
        assert_eq!(get("name"), Some("web"));
        assert_eq!(get("description"), Some("Review UI code for accessibility."));
        assert_eq!(get("license"), Some("MIT"));
        assert_eq!(get("author"), None);
    }

    #[test]
    fn shared_skills_load_in_order() {
        let base = std::env::temp_dir().join(format!("nib-skills-{}", std::process::id()));
        let proj = base.join("proj");
        let sub = proj.join("sub");
        let mk = |dir: &Path, name: &str, desc: &str| {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("SKILL.md"), format!("---\nname: {name}\ndescription: {desc}\n---\n")).unwrap();
        };
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        mk(&proj.join(".agents/skills"), "a", "root agents");
        mk(&proj.join(".claude/skills"), "a", "root claude");
        mk(&sub.join(".agents/skills"), "a", "sub agents");
        mk(&proj.join(".agents/skills"), "b", "only root");
        let dirs = shared_skill_dirs(&sub);
        let mine: Vec<&PathBuf> = dirs.iter().filter(|d| d.starts_with(&base)).collect();
        assert_eq!(mine, [&proj.join(".claude/skills"), &proj.join(".agents/skills"), &sub.join(".agents/skills")]);
        let mut x = Ext::default();
        for d in &dirs {
            load_skills(d, &mut x);
        }
        let desc = |n: &str| x.skills.iter().find(|s| s.name == n).map(|s| s.description.clone());
        assert_eq!(desc("a").as_deref(), Some("sub agents"));
        assert_eq!(desc("b").as_deref(), Some("only root"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
