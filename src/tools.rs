//! The agent's tools: bash, read_file, write_file, edit_file.

use crate::term::{self, dim, green, reset};
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const MAX_OUT: usize = 30_000;

pub fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "bash",
            "description": "Run a shell command (bash -c) in the project directory and return its combined stdout/stderr and exit code. \
Use it for builds, tests, git, package managers, and searching: prefer `rg`/`grep -rn` to find code and `rg --files`/`find` to list files. \
Each call runs in a fresh shell starting in the project directory (cd does not persist; chain with &&). \
No stdin or terminal is available, so pass non-interactive flags (-y, --no-pager); anything that prompts (git credentials, ssh passwords, sudo) fails rather than asking. \
To start a server or other long-running process, background it with all output redirected, e.g. `(cd dir && nohup cmd > app.log 2>&1 &)`, then check the log. Output over 30k chars is truncated in the middle. \
This machine may be small (e.g. a Raspberry Pi): avoid needlessly heavy commands.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The command to run"},
                    "timeout": {"type": "integer", "description": "Timeout in seconds (default 120, max 1800)"}
                },
                "required": ["command"]
            }
        }),
        json!({
            "name": "read_file",
            "description": "Read a text file with line numbers (cat -n style), look at an image (PNG, JPEG, GIF, WebP), or list a directory. Use this rather than cat. \
Reads up to 2000 lines; use offset/limit for large files. Read a file before editing it.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File or directory path (relative to the project directory or absolute)"},
                    "offset": {"type": "integer", "description": "1-based line to start from"},
                    "limit": {"type": "integer", "description": "Maximum number of lines to return"}
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "write_file",
            "description": "Create a file or overwrite it entirely, creating parent directories. Prefer edit_file for changing existing files.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string", "description": "The complete file contents"}
                },
                "required": ["path", "content"]
            }
        }),
        json!({
            "name": "edit_file",
            "description": "Replace an exact string in a file. old_string must match the file exactly (including whitespace and indentation) \
and must be unique unless replace_all is true; include surrounding lines to make it unique. Keep edits small and targeted.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string", "description": "Exact text to replace"},
                    "new_string": {"type": "string", "description": "Replacement text"},
                    "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)"}
                },
                "required": ["path", "old_string", "new_string"]
            }
        }),
    ]
}

pub struct Outcome {
    pub content: String,
    pub is_error: bool,
    /// Short line shown to the user under the tool call.
    pub summary: String,
}

fn err(msg: impl Into<String>) -> Outcome {
    let m = msg.into();
    Outcome { summary: m.clone(), content: m, is_error: true }
}

pub fn s<'a>(input: &'a Value, k: &str) -> &'a str {
    input[k].as_str().unwrap_or("")
}

/// Resolve a model-supplied path against the project directory, normalizing `.`/`..` lexically.
pub fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let raw = if let Some(rest) = p.strip_prefix("~/") { crate::config::home().join(rest) } else { PathBuf::from(p) };
    let joined = if raw.is_absolute() { raw } else { cwd.join(raw) };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

pub fn inside(cwd: &Path, path: &Path) -> bool {
    path.starts_with(cwd)
}

pub fn display_path(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd).map(|p| p.display().to_string()).unwrap_or_else(|_| path.display().to_string())
}

/// One-line description of a call, e.g. `bash(cargo test)`.
pub fn describe(name: &str, input: &Value, cwd: &Path) -> String {
    let arg = match name {
        "bash" => s(input, "command").to_string(),
        "web_search" => s(input, "query").to_string(),
        "web_fetch" => s(input, "url").to_string(),
        _ if input.as_object().is_some_and(|o| o.len() == 1) => match input.as_object().unwrap().values().next().unwrap() {
            Value::String(v) => v.clone(),
            v => v.to_string(),
        },
        "read_file" | "write_file" | "edit_file" => display_path(cwd, &resolve(cwd, s(input, "path"))),
        _ => input.to_string(),
    };
    let name = crate::mcp::label(name).unwrap_or_else(|| name.to_string());
    format!("{name}({})", term::clip(&arg, term::term_width().saturating_sub(name.chars().count() + 6)))
}

/// Read-only shell commands that never need approval.
pub fn is_safe_command(cmd: &str) -> bool {
    const SAFE: &[&str] = &[
        "ls", "pwd", "cat", "head", "tail", "wc", "grep", "rg", "find", "fd", "tree", "file", "stat", "du", "df",
        "which", "type", "echo", "sort", "uniq", "cut", "diff", "uname", "date", "whoami", "basename", "dirname",
        "realpath", "readlink", "free", "uptime", "nproc", "true", "jq", "column", "tr", "nl",
    ];
    const GIT_SAFE: &[&str] =
        &["status", "diff", "log", "show", "branch", "blame", "ls-files", "rev-parse", "grep", "remote", "tag", "describe"];
    if cmd.contains(['>', ';', '&', '`', '\n', '<']) || cmd.contains("$(") {
        return false;
    }
    cmd.split('|').all(|seg| {
        let words: Vec<&str> = seg.split_whitespace().collect();
        let Some(first) = words.first() else { return false };
        match *first {
            "git" => words.get(1).is_some_and(|w| GIT_SAFE.contains(w)) && !seg.contains("--output"),
            "find" => !words.iter().any(|w| matches!(*w, "-exec" | "-execdir" | "-delete" | "-ok" | "-fprint")),
            "rg" => !words.iter().any(|w| w.starts_with("--pre")),
            w => SAFE.contains(&w),
        }
    })
}

/// The value of `"key": "…` in tool input that is still streaming in (it may stop mid-string).
pub fn partial_string(raw: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut from = 0;
    while let Some(i) = raw[from..].find(&pat) {
        let after = from + i + pat.len();
        if let Some(r) = raw[after..].trim_start().strip_prefix(':') {
            return r.trim_start().strip_prefix('"').map(json_prefix);
        }
        from = after;
    }
    None
}

/// Decode a JSON string body up to its closing quote or the end of what has arrived.
fn json_prefix(body: &str) -> String {
    let mut out = String::new();
    let mut it = body.chars().peekable();
    let hex = |it: &mut std::iter::Peekable<std::str::Chars>| -> Option<u32> {
        let h: String = (0..4).filter_map(|_| it.next()).collect();
        if h.len() < 4 {
            return None;
        }
        u32::from_str_radix(&h, 16).ok()
    };
    while let Some(c) = it.next() {
        match c {
            '"' => break,
            '\\' => match it.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => {}
                Some('b') | Some('f') => {}
                Some('u') => {
                    let Some(u) = hex(&mut it) else { break };
                    if (0xD800..0xDC00).contains(&u) {
                        // a surrogate pair: \uD83D\uDE00
                        if it.next() != Some('\\') || it.next() != Some('u') {
                            break;
                        }
                        let Some(lo) = hex(&mut it) else { break };
                        if let Some(ch) = char::from_u32(0x10000 + ((u - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF)) {
                            out.push(ch);
                        }
                    } else if let Some(ch) = char::from_u32(u) {
                        out.push(ch);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            c => out.push(c),
        }
    }
    out
}

/// A write or edit while the model is still writing it: (header, the newest lines).
pub fn draft(name: &str, raw: &str, cwd: &Path) -> Option<(String, String)> {
    let key = match name {
        "write_file" => "content",
        "edit_file" => "new_string",
        _ => return None,
    };
    let path = partial_string(raw, "path").filter(|p| !p.is_empty())?;
    let header = format!("{name}({})", display_path(cwd, &resolve(cwd, &path)));
    let text = partial_string(raw, key).unwrap_or_default();
    let mut out = String::new();
    if text.is_empty() {
        return Some((header, out));
    }
    let lines: Vec<&str> = text.split('\n').collect();
    const SHOW: usize = 12;
    let start = lines.len().saturating_sub(SHOW);
    if start > 0 {
        out.push_str(&format!("{}      … {start} line{} above{}\n", dim(), if start == 1 { "" } else { "s" }, reset()));
    }
    let w = term::term_width().saturating_sub(10);
    for (i, l) in lines[start..].iter().enumerate() {
        let t: String = l.replace('\t', "    ").chars().take(w).collect();
        if name == "write_file" {
            out.push_str(&format!("{}{:>5} + {t}{}\n", green(), start + i + 1, reset()));
        } else {
            out.push_str(&format!("{}      + {t}{}\n", green(), reset()));
        }
    }
    Some((header, out))
}

/// What a change will look like, shown before asking permission and after edits.
pub fn preview(name: &str, input: &Value, cwd: &Path) -> String {
    let path = resolve(cwd, s(input, "path"));
    match name {
        "edit_file" => {
            let old = s(input, "old_string");
            let first_line = std::fs::read_to_string(&path)
                .ok()
                .and_then(|c| c.find(old).map(|i| c[..i].matches('\n').count() + 1))
                .unwrap_or(1);
            term::render_diff(old, s(input, "new_string"), first_line, 3000)
        }
        "write_file" => {
            let new = s(input, "content");
            match std::fs::read_to_string(&path) {
                Ok(old) => term::render_diff(&old, new, 1, 3000),
                Err(_) => {
                    // the whole file: the transcript shows its start until it's clicked open
                    let mut out = String::new();
                    let n = new.lines().count();
                    for (i, l) in new.lines().take(3000).enumerate() {
                        let t: String = l.replace('\t', "    ").chars().take(term::term_width().saturating_sub(10)).collect();
                        out.push_str(&format!("{}{:>5} + {}{}\n", green(), i + 1, t, reset()));
                    }
                    if n > 3000 {
                        out.push_str(&format!("{}      … {} more lines{}\n", dim(), n - 3000, reset()));
                    }
                    out
                }
            }
        }
        _ => String::new(),
    }
}

/// `live` receives the tail of a running command's output as it arrives.
pub fn run(name: &str, input: &Value, cwd: &Path, live: &mut dyn FnMut(String)) -> Outcome {
    match name {
        "bash" => bash(s(input, "command"), input["timeout"].as_u64().unwrap_or(120).clamp(1, 1800), cwd, live),
        "read_file" => read_file(cwd, input),
        "write_file" => write_file(cwd, input),
        "edit_file" => edit_file(cwd, input),
        other => err(format!("unknown tool: {other}")),
    }
}

fn truncate_middle(s: &str) -> String {
    if s.len() <= MAX_OUT {
        return s.to_string();
    }
    let mut a = MAX_OUT / 2;
    while !s.is_char_boundary(a) {
        a -= 1;
    }
    let mut b = s.len() - MAX_OUT / 2;
    while !s.is_char_boundary(b) {
        b += 1;
    }
    format!("{}\n\n… [{} chars truncated] …\n\n{}", &s[..a], b - a, &s[b..])
}

/// The shell that runs commands: bash if it works, else sh. On Windows, Git Bash: a bare `bash`
/// there is often WSL's launcher (System32 or WindowsApps), which runs commands inside Linux
/// instead of on this machine. NIB_SHELL overrides.
pub fn shell() -> &'static str {
    static SH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SH.get_or_init(|| {
        if let Some(s) = std::env::var_os("NIB_SHELL").filter(|s| !s.is_empty()) {
            return s.to_string_lossy().into_owned();
        }
        #[cfg(windows)]
        if let Some(p) = git_bash() {
            return p.to_string_lossy().into_owned();
        }
        let ok = Command::new("bash").arg("-c").arg("true").stdout(Stdio::null()).stderr(Stdio::null()).status();
        if ok.is_ok_and(|s| s.success()) { "bash".into() } else { "sh".into() }
    })
}

/// Git for Windows' bash.exe: next to git.exe on PATH, or in the usual install folders.
#[cfg(windows)]
fn git_bash() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut roots: Vec<PathBuf> = vec![];
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        if dir.join("git.exe").is_file() {
            // <root>\cmd\git.exe, <root>\bin\git.exe or <root>\mingw64\bin\git.exe
            roots.extend(dir.ancestors().skip(1).take(2).map(PathBuf::from));
        }
    }
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(v) = std::env::var_os(var) {
            let base = PathBuf::from(v);
            roots.push(base.join("Git"));
            roots.push(base.join("Programs").join("Git"));
        }
    }
    roots.into_iter().map(|r| r.join("bin").join("bash.exe")).find(|p| p.is_file())
}

/// Run a shell command; returns (combined output, exit code or None if killed, timed_out).
pub fn exec(cmd: &str, timeout: u64, cwd: &Path, live: &mut dyn FnMut(String)) -> Result<(String, Option<i32>, bool), String> {
    let mut c = Command::new(shell());
    c.arg("-c").arg(cmd);
    let mut r = run_process(c, None, &[], timeout, cwd, live)?;
    if r.0.contains(SIGNALED) && (cmd.contains("pkill") || cmd.contains("killall")) {
        r.0.push_str(
            "\n[Likely cause: `pkill -f PATTERN` also matches this shell, whose own command line contains PATTERN, so it killed itself. \
Use a pattern that can't match itself, e.g. pkill -f '[a]dmin_server.py', or kill the PID from pgrep in a separate command.]",
        );
    }
    Ok(r)
}

/// Run a prepared command with optional stdin and extra environment, streaming its output
/// tail to `live`; returns (combined output, exit code or None if killed, timed_out).
pub fn run_process(
    mut c: Command,
    stdin: Option<String>,
    env: &[(String, String)],
    timeout: u64,
    cwd: &Path,
    live: &mut dyn FnMut(String),
) -> Result<(String, Option<i32>, bool), String> {
    c.current_dir(cwd).stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    c.env("GIT_PAGER", "cat").env("PAGER", "cat").env("TERM", "dumb").env("GIT_TERMINAL_PROMPT", "0");
    if let Some(d) = crate::scratch::dir() {
        c.env("NIB_SCRATCHPAD", d);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A new session with no controlling terminal: programs that open /dev/tty to prompt
        // (git credentials, ssh, sudo) fail instead of writing over the TUI and waiting
        // for input that never comes. It's also a new process group, for kill_tree.
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = c.spawn().map_err(|e| format!("failed to start {:?}: {e}", c.get_program()))?;
    if let (Some(data), Some(mut w)) = (stdin, child.stdin.take()) {
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = w.write_all(data.as_bytes());
        });
    }
    // Both streams append into one buffer so output interleaves roughly in order.
    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let mut readers = vec![];
    // set when we stop collecting; readers then drain and discard, so a background job that
    // still writes to the pipe doesn't get SIGPIPE
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>), child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>)]
        .into_iter()
        .flatten()
    {
        let buf = buf.clone();
        let stop = stop.clone();
        readers.push(std::thread::spawn(move || {
            let mut stream = stream;
            let mut chunk = [0u8; 8192];
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                let mut b = buf.lock().unwrap();
                if b.len() < 4 * 1024 * 1024 && !stop.load(Ordering::Relaxed) {
                    b.extend_from_slice(&chunk[..n]);
                }
            }
        }));
    }
    let t0 = Instant::now();
    let mut timed_out = false;
    let (mut shown_len, mut shown_at) = (0usize, Instant::now());
    let status = loop {
        if let Ok(Some(st)) = child.try_wait() {
            break Some(st);
        }
        if shown_at.elapsed() >= Duration::from_millis(150) {
            let b = buf.lock().unwrap();
            if b.len() != shown_len {
                shown_len = b.len();
                shown_at = Instant::now();
                let tail = live_tail(&b);
                drop(b);
                live(tail);
            }
        }
        let interrupted = crate::INTERRUPT.load(Ordering::Relaxed);
        if interrupted || t0.elapsed() > Duration::from_secs(timeout) {
            timed_out = !interrupted;
            kill_tree(&mut child);
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    // Collect the rest of the output. A background job the command started (`server &`)
    // can inherit the pipes and keep them open long after the command itself has exited,
    // so don't wait for EOF forever: give stragglers a moment, then leave the readers be.
    let grace = Instant::now();
    while readers.iter().any(|r| !r.is_finished()) && grace.elapsed() < Duration::from_millis(500) && !crate::INTERRUPT.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let detached = readers.iter().any(|r| !r.is_finished());
    let mut out = String::from_utf8_lossy(&buf.lock().unwrap()).to_string();
    if detached {
        stop.store(true, Ordering::Relaxed);
        let mut b = buf.lock().unwrap();
        b.clear();
        b.shrink_to_fit();
        drop(b);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("[the command finished but left background processes running that still hold its output; their further output isn't captured. Redirect a background job's output (cmd > log 2>&1 &) to avoid this]");
    }
    // None is reserved for "we killed it" (interrupt or timeout). A process that died from a
    // signal someone else sent reports 128+signal, like a shell does, with a note saying so.
    #[allow(unused_mut)] // only reassigned on unix
    let mut code = status.and_then(|s| s.code());
    #[cfg(unix)]
    if let (Some(st), None) = (status, code) {
        use std::os::unix::process::ExitStatusExt;
        let sig = st.signal().unwrap_or(0);
        code = Some(128 + sig);
        let name = match sig {
            1 => " (SIGHUP)",
            2 => " (SIGINT)",
            6 => " (SIGABRT)",
            9 => " (SIGKILL)",
            11 => " (SIGSEGV, a crash)",
            13 => " (SIGPIPE)",
            15 => " (SIGTERM)",
            _ => "",
        };
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("[{SIGNALED} {sig}{name}; nothing on nib's side stopped it]"));
    }
    Ok((out, code, timed_out))
}

const SIGNALED: &str = "the shell running this command was killed by signal";

/// The last few lines of output for the live view: progress bars redrawn with \r show
/// their latest state, escape sequences are dropped.
fn live_tail(b: &[u8]) -> String {
    const LINES: usize = 5;
    let from = b.len().saturating_sub(4096);
    let s = String::from_utf8_lossy(&b[from..]);
    let mut out: Vec<String> = vec![];
    for l in s.split('\n').rev() {
        let l = l.trim_end_matches('\r');
        let l = l.rsplit('\r').next().unwrap_or("");
        let l = term::strip_ansi(l);
        if l.trim().is_empty() && out.is_empty() {
            continue;
        }
        out.push(term::clip(&l, term::term_width().saturating_sub(8)));
        if out.len() == LINES {
            break;
        }
    }
    out.reverse();
    out.join("\n")
}

fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill").arg("-KILL").arg(format!("-{}", child.id())).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    let _ = child.kill();
}

fn bash(cmd: &str, timeout: u64, cwd: &Path, live: &mut dyn FnMut(String)) -> Outcome {
    if cmd.trim().is_empty() {
        return err("empty command");
    }
    match exec(cmd, timeout, cwd, live) {
        Ok((out, code, timed_out)) => shaped(&out, code, timed_out, timeout),
        Err(e) => err(e),
    }
}

/// Tool result and on-screen summary for a finished process.
pub fn shaped(out: &str, code: Option<i32>, timed_out: bool, timeout: u64) -> Outcome {
    let out = truncate_middle(out.trim_end());
    let interrupted = code.is_none() && !timed_out;
    let mut content = out.clone();
    let status = if timed_out {
        format!("[timed out after {timeout}s and was killed]")
    } else if interrupted {
        "[interrupted by the user]".to_string()
    } else {
        format!("[exit code {}]", code.unwrap_or(-1))
    };
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str(&status);
    // summary: last few lines of output
    let lines: Vec<&str> = out.lines().collect();
    let tail: Vec<String> = lines.iter().rev().take(4).rev().map(|l| term::clip(l, term::term_width().saturating_sub(8))).collect();
    let mut summary = String::new();
    if lines.len() > 4 {
        summary.push_str(&format!("… +{} lines\n", lines.len() - 4));
    }
    for l in tail {
        summary.push_str(&l);
        summary.push('\n');
    }
    if code != Some(0) {
        summary.push_str(&status);
    }
    Outcome { content, is_error: code != Some(0), summary: summary.trim_end().to_string() }
}

fn read_file(cwd: &Path, input: &Value) -> Outcome {
    let path = resolve(cwd, s(input, "path"));
    if path.is_dir() {
        let Ok(rd) = std::fs::read_dir(&path) else { return err(format!("cannot read directory {}", path.display())) };
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                if e.path().is_dir() { n + "/" } else { n }
            })
            .collect();
        names.sort();
        let n = names.len();
        return Outcome { content: names.join("\n"), is_error: false, summary: format!("{n} entries") };
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return err(format!("cannot read {}: {e}", path.display())),
    };
    if let Some((media, _)) = crate::scratch::image_type(&bytes) {
        // the agent adds the image itself to the result
        let size = crate::scratch::dimensions(&bytes).map(|(w, h)| format!(", {w}×{h}")).unwrap_or_default();
        let what = format!("{media}{size}, {} KB", bytes.len().div_ceil(1024));
        return Outcome { content: format!("{} ({what})", path.display()), is_error: false, summary: what };
    }
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return err(format!("{} is a binary file ({} bytes)", path.display(), bytes.len()));
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = input["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = input["limit"].as_u64().unwrap_or(2000).clamp(1, 2000) as usize;
    let end = (start - 1 + limit).min(total);
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate().take(end).skip(start - 1) {
        let l: String = if l.chars().count() > 2000 { l.chars().take(2000).collect::<String>() + "…" } else { l.to_string() };
        out.push_str(&format!("{:>6}\t{}\n", i + 1, l));
    }
    if total == 0 {
        out.push_str("(empty file)");
    } else if end < total || start > 1 {
        out.push_str(&format!("\n(showing lines {}-{} of {total}; use offset/limit to see more)", start.min(total), end));
    }
    let summary = if end < total || start > 1 { format!("lines {}-{end} of {total}", start.min(total)) } else { format!("{total} lines") };
    Outcome { content: truncate_middle(&out), is_error: false, summary }
}

fn write_file(cwd: &Path, input: &Value) -> Outcome {
    let path = resolve(cwd, s(input, "path"));
    let content = s(input, "content");
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let existed = path.exists();
    match std::fs::write(&path, content) {
        Ok(()) => {
            let n = content.lines().count();
            let what = if existed { "Overwrote" } else { "Created" };
            Outcome {
                content: format!("{what} {} ({n} lines)", path.display()),
                is_error: false,
                summary: format!("{what} {} ({n} lines)", display_path(cwd, &path)),
            }
        }
        Err(e) => err(format!("cannot write {}: {e}", path.display())),
    }
}

fn edit_file(cwd: &Path, input: &Value) -> Outcome {
    let path = resolve(cwd, s(input, "path"));
    let old = s(input, "old_string");
    let new = s(input, "new_string");
    let all = input["replace_all"].as_bool().unwrap_or(false);
    if old.is_empty() {
        return err("old_string is empty; use write_file to create a file");
    }
    if old == new {
        return err("old_string and new_string are identical");
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => return err(format!("cannot read {}: {e}", path.display())),
    };
    let count = text.matches(old).count();
    if count == 0 {
        let hint = if text.contains(old.trim()) { " (it matches with different surrounding whitespace; re-read the file)" } else { "" };
        return err(format!("old_string not found in {}{hint}", path.display()));
    }
    if count > 1 && !all {
        return err(format!("old_string occurs {count} times in {}; add surrounding context to make it unique, or set replace_all", path.display()));
    }
    let updated = if all { text.replace(old, new) } else { text.replacen(old, new, 1) };
    match std::fs::write(&path, &updated) {
        Ok(()) => {
            let (adds, dels) = (new.lines().count(), old.lines().count());
            Outcome {
                content: format!("Edited {} ({count} replacement{})", path.display(), if count == 1 { "" } else { "s" }),
                is_error: false,
                summary: format!("{} · +{adds} -{dels}", display_path(cwd, &path)),
            }
        }
        Err(e) => err(format!("cannot write {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_tool_input_while_it_streams() {
        use super::{draft, partial_string};
        // JSON escapes: \n, \", é, a surrogate pair, \\, and a \u cut off mid-way
        let raw = concat!(
            r#"{"path": "src/a.rs", "content": "fn main() {\n    println!(\"hi é\");"#,
            r#"\n  😀 x\\y \u00"#
        );
        assert_eq!(partial_string(raw, "path").as_deref(), Some("src/a.rs"));
        assert_eq!(partial_string(raw, "content").as_deref(), Some("fn main() {\n    println!(\"hi \u{e9}\");\n  \u{1F600} x\\y "));
        assert_eq!(partial_string(r#"{"path": "src/a"#, "path").as_deref(), Some("src/a"));
        assert_eq!(partial_string(r#"{"path": "x", "content": "ab\"#, "content").as_deref(), Some("ab"));
        assert_eq!(partial_string(r#"{"path""#, "path"), None);
        let cwd = std::path::Path::new("/p");
        let (h, body) = draft("write_file", raw, cwd).unwrap();
        assert_eq!(h.replace('\\', "/"), "write_file(src/a.rs)");
        assert!(body.contains("    1 + fn main() {") && body.contains("    3 + "));
        assert!(draft("bash", raw, cwd).is_none());
        assert!(draft("write_file", r#"{"content": "x"#, cwd).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_commands_run_in_git_bash() {
        if super::git_bash().is_none() {
            return; // no Git for Windows on this machine
        }
        let (out, code, _) = super::exec("echo $OSTYPE", 30, std::path::Path::new("."), &mut |_| {}).unwrap();
        assert_eq!(code, Some(0), "{out}");
        assert!(out.trim().starts_with("msys") || out.trim().starts_with("cygwin"), "ran in {out:?}, via {}", super::shell());
    }

    use super::*;
    #[test]
    fn safe_commands() {
        assert!(is_safe_command("ls -la"));
        assert!(is_safe_command("rg foo src | head -20"));
        assert!(is_safe_command("git diff HEAD~1"));
        assert!(!is_safe_command("git push"));
        assert!(!is_safe_command("rm -rf /"));
        assert!(!is_safe_command("ls; rm x"));
        assert!(!is_safe_command("echo hi > f"));
        assert!(!is_safe_command("find . -delete"));
        assert!(!is_safe_command("sed s/a/b/w out f"));
        assert!(!is_safe_command("cat $(which x)"));
    }
    #[test]
    fn resolve_paths() {
        let cwd = Path::new("/home/pi/proj");
        assert_eq!(resolve(cwd, "src/../a.rs"), PathBuf::from("/home/pi/proj/a.rs"));
        assert!(!inside(cwd, &resolve(cwd, "../other/x")));
        assert!(inside(cwd, &resolve(cwd, "./x")));
    }
}
