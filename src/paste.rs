//! Getting images and files from the user's clipboard into nib, wherever nib runs:
//!
//! 1. on the user's own machine: the system clipboard, through the platform's tools
//! 2. over SSH: the terminal's clipboard, in terminals that speak kitty's OSC 5522 protocol
//! 3. anything else: a page served from here, opened on the user's machine, to paste or drop into

use crate::scratch;
use crate::serve::{self, param, respond};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::json;
use std::io::Read;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, PartialEq)]
pub enum Clip {
    Image(Vec<u8>),
    /// Files copied in a file manager.
    Files(Vec<PathBuf>),
    Text(String),
}

pub fn over_ssh() -> bool {
    ["SSH_CONNECTION", "SSH_TTY"].iter().any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()))
}

// ---------------------------------------------------------------- pasted paths

/// Paths in pasted text, if that's all it is: terminals paste the path of a file dropped on
/// them, quoted or escaped for a shell, or as a file:// URL. They needn't exist.
pub fn dropped(text: &str) -> Vec<PathBuf> {
    let text = text.trim();
    if text.is_empty() || text.len() > 8192 {
        return vec![];
    }
    // unquoted, spaces and all
    if !text.contains('\n') && absolute(text) && Path::new(text).exists() {
        return vec![text.into()];
    }
    let words = if text.contains("file://") { text.split_whitespace().map(from_url).collect() } else { shell_words(text) };
    match words {
        Some(w) if w.iter().all(|p| absolute(p)) => w.into_iter().map(PathBuf::from).collect(),
        _ => vec![],
    }
}

fn absolute(p: &str) -> bool {
    let b = p.as_bytes();
    let drive = b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    drive || (b.len() > 1 && b[0] == b'/' && b[1] != b'/')
}

fn shell_words(s: &str) -> Option<Vec<String>> {
    // a backslash separates directories in Windows paths instead of escaping
    let windows = s.trim_start_matches(['"', '\'']).as_bytes().get(1) == Some(&b':');
    let mut out = vec![];
    let mut cur: Option<String> = None;
    let mut quote = None;
    let mut it = s.chars();
    while let Some(c) = it.next() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                cur.get_or_insert_default();
            }
            (None | Some('"'), '\\') if !windows => cur.get_or_insert_default().push(it.next()?),
            (None, _) if c.is_whitespace() => out.extend(cur.take()),
            _ => cur.get_or_insert_default().push(c),
        }
    }
    out.extend(cur);
    quote.is_none().then_some(out)
}

fn from_url(u: &str) -> Option<String> {
    let p = u.strip_prefix("file://")?;
    let p = percent_decode(&p[p.find('/')?..]);
    // file:///C:/dir
    Some(if p.as_bytes().get(2) == Some(&b':') { p[1..].to_string() } else { p })
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------- the system clipboard

/// Whether this process can reach the clipboard of the desktop the user is sitting at.
pub fn has_desktop() -> bool {
    let var = |v: &str| std::env::var(v).unwrap_or_default();
    if over_ssh() {
        // only through X11 forwarding: any other display is this machine's own
        return cfg!(unix) && var("DISPLAY").starts_with("localhost:");
    }
    cfg!(any(windows, target_os = "macos")) || !var("WAYLAND_DISPLAY").is_empty() || !var("DISPLAY").is_empty()
}

/// Run a command for its output; None if it fails, prints nothing or takes too long.
fn capture(cmd: &str, args: &[&str]) -> Option<Vec<u8>> {
    let mut child = Command::new(cmd).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut b = vec![];
        let ok = out.read_to_end(&mut b).is_ok();
        let _ = tx.send(ok.then_some(b));
    });
    let res = rx.recv_timeout(Duration::from_secs(10));
    if res.is_err() {
        let _ = child.kill();
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    res.ok().flatten().filter(|b| ok && !b.is_empty())
}

/// Read the clipboard, given what it holds and a way to fetch one type.
fn pick(types: &str, mut get: impl FnMut(&str) -> Option<Vec<u8>>) -> Option<Clip> {
    let has = |t: &str| types.split_whitespace().any(|x| x == t);
    if has("text/uri-list") {
        let list = get("text/uri-list").map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let files: Vec<PathBuf> = list.lines().filter_map(|l| from_url(l.trim())).map(PathBuf::from).collect();
        if !files.is_empty() {
            return Some(Clip::Files(files));
        }
    }
    for t in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
        if has(t) {
            if let Some(b) = get(t).filter(|b| scratch::image_type(b).is_some()) {
                return Some(Clip::Image(b));
            }
        }
    }
    let t = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"].into_iter().find(|t| has(t))?;
    get(t).map(|b| Clip::Text(String::from_utf8_lossy(&b).into_owned())).filter(|c| *c != Clip::Text(String::new()))
}

/// The system clipboard. Err says why it can't be read.
pub fn system() -> Result<Option<Clip>, String> {
    let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
    if cfg!(target_os = "macos") {
        let info = capture("osascript", &["-e", "clipboard info"]).map(text).unwrap_or_default();
        if info.contains("«class furl»") {
            if let Some(p) = capture("osascript", &["-e", "POSIX path of (the clipboard as «class furl»)"]) {
                return Ok(Some(Clip::Files(vec![text(p).trim_end().into()])));
            }
        }
        if info.contains("PNGf") || info.contains("picture") {
            // prints «data PNGf89504E47…»
            let hex = capture("osascript", &["-e", "the clipboard as «class PNGf»"]).map(text).unwrap_or_default();
            let hex = hex.split("PNGf").nth(1).unwrap_or("").as_bytes();
            let digit = |c: u8| (c as char).to_digit(16);
            let img: Vec<u8> = hex.chunks_exact(2).map_while(|c| Some((digit(c[0])? << 4 | digit(c[1])?) as u8)).collect();
            if scratch::image_type(&img).is_some() {
                return Ok(Some(Clip::Image(img)));
            }
        }
        return Ok(capture("pbpaste", &[]).map(|b| Clip::Text(text(b))));
    }
    if cfg!(windows) {
        const PS: &str = "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; Add-Type -AssemblyName System.Windows.Forms,System.Drawing; $c=[Windows.Forms.Clipboard]; \
if($c::ContainsFileDropList()){'files'; $c::GetFileDropList()} \
elseif($c::ContainsImage()){$m=New-Object IO.MemoryStream; $c::GetImage().Save($m,[Drawing.Imaging.ImageFormat]::Png); 'image'; [Convert]::ToBase64String($m.ToArray())} \
elseif($c::ContainsText()){'text'; $c::GetText()}";
        let out = capture("powershell", &["-NoProfile", "-NonInteractive", "-STA", "-Command", PS]).map(text).unwrap_or_default();
        let out = out.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        let (kind, body) = out.split_once('\n').unwrap_or(("", ""));
        let body = body.trim_end_matches('\n');
        return Ok(match kind {
            "files" => Some(Clip::Files(body.lines().map(PathBuf::from).collect())),
            "image" => B64.decode(body).ok().map(Clip::Image),
            "text" => Some(Clip::Text(body.into())),
            _ => None,
        });
    }
    let missing = |e: std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let lacks = |cmd: &str| Command::new(cmd).arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_err_and(missing);
    let wayland = !over_ssh() && std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if wayland && !lacks("wl-paste") {
        let types = capture("wl-paste", &["--list-types"]).map(text).unwrap_or_default();
        return Ok(pick(&types, |t| capture("wl-paste", &["--no-newline", "--type", t])));
    }
    if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) && !lacks("xclip") {
        let get = |t: &str| capture("xclip", &["-selection", "clipboard", "-o", "-t", t]);
        let types = get("TARGETS").map(text).unwrap_or_default();
        return Ok(pick(&types, get));
    }
    Err(format!("install {} so nib can read the clipboard", if wayland { "wl-clipboard" } else { "xclip" }))
}

// ---------------------------------------------------------------- the terminal's clipboard

/// Terminal replies, read directly: crossterm would take these escape codes for typing.
/// Only valid on the thread that reads events, between reads.
#[cfg(unix)]
struct Tty {
    fd: i32,
    _file: Option<std::fs::File>,
    buf: Vec<u8>,
}

#[cfg(unix)]
impl Tty {
    /// The same terminal crossterm reads from.
    fn open() -> Option<Tty> {
        use std::os::fd::AsRawFd;
        if unsafe { libc::isatty(0) } == 1 {
            return Some(Tty { fd: 0, _file: None, buf: vec![] });
        }
        let f = std::fs::File::open("/dev/tty").ok()?;
        Some(Tty { fd: f.as_raw_fd(), _file: Some(f), buf: vec![] })
    }

    /// The next escape sequence (without its introducer and terminator), skipping typed keys.
    /// None on timeout or ctrl+c.
    fn next(&mut self, wait: Duration) -> Option<(u8, Vec<u8>)> {
        let end = Instant::now() + wait;
        let mut seen = 0;
        loop {
            while seen < self.buf.len() {
                let b = &self.buf;
                if b[seen] == 3 {
                    return None;
                }
                if b[seen] != 0x1b {
                    seen += 1;
                    continue;
                }
                let Some(&kind) = b.get(seen + 1) else { break };
                let body = seen + 2;
                let found = match kind {
                    b'[' => b[body..].iter().position(|c| (0x40..=0x7e).contains(c)).map(|i| (body + i + 1, body + i + 1)),
                    b']' => b[body..].iter().position(|c| matches!(c, 7 | 0x1b)).and_then(|i| {
                        let e = body + i;
                        // ends with BEL or ESC \
                        if b[e] == 7 { Some((e, e + 1)) } else { b.get(e + 1).map(|_| (e, e + 2)) }
                    }),
                    _ => {
                        seen += 1;
                        continue;
                    }
                };
                let Some((stop, after)) = found else { break };
                let seq = b[body..stop].to_vec();
                self.buf.drain(..after);
                if kind == b'[' && seq == b"99;5u" {
                    return None; // ctrl+c in the kitty keyboard protocol
                }
                return Some((kind, seq));
            }
            // keep an unfinished sequence, drop the keys before it
            self.buf.drain(..seen);
            seen = 0;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let mut p = libc::pollfd { fd: self.fd, events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut p, 1, left.as_millis().min(60_000) as i32 + 1) } > 0 {
                let mut chunk = [0u8; 16384];
                let n = unsafe { libc::read(self.fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                if n <= 0 {
                    return None;
                }
                self.buf.extend_from_slice(&chunk[..n as usize]);
            }
        }
    }
}

#[cfg(unix)]
fn put(s: &str) {
    use std::io::Write;
    let mut o = std::io::stdout();
    let _ = o.write_all(s.as_bytes()).and_then(|_| o.flush());
}

/// Whether the terminal speaks OSC 5522. Every terminal answers the second question (device
/// attributes), so the first going unanswered doesn't mean waiting for it.
#[cfg(unix)]
pub fn terminal_supported() -> bool {
    let Some(mut tty) = Tty::open() else { return false };
    put("\x1b[?5522$p\x1b[c");
    let mut yes = false;
    while let Some((kind, s)) = tty.next(Duration::from_millis(1500)) {
        if kind == b'[' && s.starts_with(b"?5522;") {
            yes = matches!(s.get(6), Some(b'1'..=b'3'));
        } else if kind == b'[' && s.starts_with(b"?") && s.ends_with(b"c") {
            break;
        }
    }
    yes
}

/// Read some types from the terminal's clipboard; the user may have to allow it first.
#[cfg(unix)]
fn osc_read(tty: &mut Tty, types: &str) -> Result<Vec<u8>, String> {
    static PW: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    // the password lets the user allow nib once instead of on every paste
    let pw = PW.get_or_init(|| B64.encode(serve::random_token()));
    put(&format!("\x1b]5522;type=read:name={}:pw={pw};{}\x1b\\", B64.encode("nib"), B64.encode(types)));
    let mut out = vec![];
    while let Some((kind, s)) = tty.next(Duration::from_secs(60)) {
        let s = String::from_utf8_lossy(&s);
        let Some(rest) = s.strip_prefix("5522;").filter(|_| kind == b']') else { continue };
        let (meta, data) = rest.split_once(';').unwrap_or((rest, ""));
        match meta.split(':').find_map(|kv| kv.strip_prefix("status=")) {
            Some("OK") => {}
            Some("DATA") => out.extend(B64.decode(data.trim()).map_err(|e| e.to_string())?),
            Some("DONE") => return Ok(out),
            Some("EPERM") => return Err("the terminal didn't allow reading the clipboard".into()),
            e => return Err(format!("the terminal couldn't read the clipboard ({})", e.unwrap_or("?"))),
        }
    }
    Err("no answer from the terminal".into())
}

#[cfg(unix)]
pub fn terminal() -> Result<Option<Clip>, String> {
    let mut tty = Tty::open().ok_or("no terminal")?;
    let types = String::from_utf8_lossy(&osc_read(&mut tty, ".")?).into_owned();
    let mut failed = None;
    let clip = pick(&types, |t| {
        if failed.is_some() {
            return None; // denied: don't ask again for another type
        }
        osc_read(&mut tty, t).map_err(|e| failed = Some(e)).ok()
    });
    match failed {
        Some(e) => Err(e),
        None => Ok(clip),
    }
}

#[cfg(not(unix))]
pub fn terminal_supported() -> bool {
    false
}

#[cfg(not(unix))]
pub fn terminal() -> Result<Option<Clip>, String> {
    Ok(None)
}

// ---------------------------------------------------------------- the paste page

const PAGE: &str = include_str!("paste.html");
/// How long the page stays up after it was last used.
const OPEN_FOR: Duration = Duration::from_secs(15 * 60);

/// Save an uploaded file; the response names it.
pub fn upload(w: &mut TcpStream, query: &str, body: &[u8]) -> Option<String> {
    let name = percent_decode(&param(query, "name").unwrap_or_default());
    let res = if body.is_empty() { Err("the file is empty".into()) } else { scratch::save(&name, body) };
    match res {
        Ok(name) => {
            respond(w, "200 OK", "application/json", json!({ "name": name }).to_string().as_bytes());
            Some(name)
        }
        Err(e) => {
            respond(w, "500 Internal Server Error", "application/json", json!({ "error": e }).to_string().as_bytes());
            None
        }
    }
}

pub struct Page {
    addr: SocketAddr,
    token: String,
    /// Seconds since `t0` the page was last opened, used or asked for.
    used: Arc<AtomicU64>,
    t0: Instant,
}

impl Page {
    /// Serve the page; the names of files sent to it arrive on `tx`.
    pub fn open(tx: Sender<String>) -> std::io::Result<Page> {
        // the address the user reached this machine at is one their browser can reach too
        let ip = std::env::var("SSH_CONNECTION").ok().and_then(|c| c.split_whitespace().nth(2)?.parse::<IpAddr>().ok());
        let ip = ip.or_else(|| serve::lan_ip()?.parse().ok()).unwrap_or([127, 0, 0, 1].into());
        let bind = |ip: IpAddr| TcpListener::bind((ip, 7778)).or_else(|_| TcpListener::bind((ip, 0)));
        let listener = bind(ip).or_else(|_| bind([127, 0, 0, 1].into()))?;
        listener.set_nonblocking(true)?;
        let page = Page { addr: listener.local_addr()?, token: serve::random_token(), used: Default::default(), t0: Instant::now() };
        let (token, used, t0) = (page.token.clone(), page.used.clone(), page.t0);
        std::thread::spawn(move || {
            while t0.elapsed().as_secs() < used.load(Ordering::Relaxed) + OPEN_FOR.as_secs() {
                let Ok((s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                let (token, used, tx) = (token.clone(), used.clone(), tx.clone());
                let _ = std::thread::Builder::new().stack_size(128 * 1024).spawn(move || {
                    let _ = s.set_nonblocking(false);
                    let Some((req, mut w)) = serve::accept(s, &token) else { return };
                    if !req.authed {
                        return respond(&mut w, "403 Forbidden", "text/plain", b"nib: open the full link nib showed\n");
                    }
                    used.store(t0.elapsed().as_secs(), Ordering::Relaxed);
                    match (req.method.as_str(), req.path.as_str()) {
                        ("GET", "/") => respond(&mut w, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes()),
                        ("POST", "/upload") => {
                            if let Some(name) = upload(&mut w, &req.query, &req.body) {
                                let _ = tx.send(name);
                            }
                        }
                        _ => respond(&mut w, "404 Not Found", "text/plain", b"not found\n"),
                    }
                });
            }
        });
        Ok(page)
    }

    /// Still being served? Extends it if so.
    pub fn renew(&self) -> bool {
        let now = self.t0.elapsed().as_secs();
        // a little early, so it doesn't close just as the link is shown
        let live = now + 5 < self.used.load(Ordering::Relaxed) + OPEN_FOR.as_secs();
        if live {
            self.used.store(now, Ordering::Relaxed);
        }
        live
    }

    pub fn message(&self) -> String {
        let (addr, port, t) = (self.addr, self.addr.port(), &self.token);
        let mut s = format!("Open this on your computer or phone, then paste or drop files there (open for {} minutes):\nhttp://{addr}/?t={t}", OPEN_FOR.as_secs() / 60);
        if over_ssh() || addr.ip().is_loopback() {
            let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
            let host = if addr.ip().is_loopback() { "this-machine".into() } else { addr.ip().to_string() };
            s.push_str(&format!("\nIf it doesn't load, run this on your computer (with the host you normally use):\nssh -N -L {port}:{addr} {user}@{host}\nand open http://localhost:{port}/?t={t}"));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_paths() {
        let p = |s: &str| dropped(s).iter().map(|p| p.display().to_string()).collect::<Vec<_>>();
        assert_eq!(p("'/home/me/my shot.png' "), ["/home/me/my shot.png"]);
        assert_eq!(p("/Users/me/my\\ shot.png /tmp/b.txt"), ["/Users/me/my shot.png", "/tmp/b.txt"]);
        assert_eq!(p("file:///home/me/a%20b.png\nfile://host/c"), ["/home/me/a b.png", "/c"]);
        assert_eq!(p("\"C:\\Users\\me\\a b.png\""), ["C:\\Users\\me\\a b.png"]);
        for not in ["", "hello /tmp", "// a comment", "src/main.rs", "it's /tmp", "/tmp it's"] {
            assert!(p(not).is_empty(), "{not}");
        }
    }

    #[test]
    fn clipboard_types_are_chosen() {
        let png = crate::scratch::tests::png(1, 1);
        let get = |t: &str| match t {
            "image/png" => Some(png.clone()),
            "text/uri-list" => Some(b"file:///tmp/a%20b\r\n".to_vec()),
            "text/plain" => Some(b"hi".to_vec()),
            _ => None,
        };
        assert_eq!(pick("text/plain image/png", get), Some(Clip::Image(png.clone())));
        assert_eq!(pick("text/uri-list image/png", get), Some(Clip::Files(vec!["/tmp/a b".into()])));
        assert_eq!(pick("text/plain", get), Some(Clip::Text("hi".into())));
        assert_eq!(pick("application/x", get), None);
    }
}
