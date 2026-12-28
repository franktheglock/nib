//! The scratchpad: one private directory per conversation, under ~/.local/share/nib/scratch.
//! Pasted files land here, and the model keeps its temporary files here instead of in the project.
//!
//! Images in the conversation are kept as references to snapshots in the scratchpad and only
//! read (and base64-encoded) while a request is being written, so they cost no memory between
//! requests and don't bloat session files.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Snapshots of the images the model has been shown, named by content.
const SEEN: &str = ".seen";
/// Largest image sent as is; providers reject more than 5 MB once base64-encoded.
const MAX_IMAGE: usize = 3_750_000;
/// Images are scaled to fit this when a tool for it is installed (bigger ones are scaled down
/// by the provider anyway, and refused in long conversations).
const FIT: u32 = 2000;
/// Longest side providers accept at all.
const MAX_SIDE: u32 = 8000;
/// Image bytes sent per request: the newest ones, within the usual 32 MB request limit.
const REQUEST_IMAGES: u64 = 15_000_000;

fn root() -> PathBuf {
    crate::config::data_dir().join("scratch")
}

/// Switch to a conversation's scratchpad (created if needed).
pub fn open(session: &str) {
    let dir = root().join(session);
    let mut cur = DIR.lock().unwrap();
    if cur.as_ref() == Some(&dir) {
        return;
    }
    if let Some(old) = cur.take() {
        let _ = std::fs::remove_dir(old); // only if it's empty
    }
    if std::fs::create_dir_all(&dir).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        *cur = Some(dir);
    }
}

/// Leave no empty directory behind.
pub fn close() {
    if let Some(d) = DIR.lock().unwrap().take() {
        let _ = std::fs::remove_dir(d);
    }
}

pub fn dir() -> Option<PathBuf> {
    DIR.lock().unwrap().clone()
}

/// Delete scratchpads of conversations that haven't been touched for 30 days.
pub fn clean() {
    let age = |p: &Path| {
        let t = std::fs::metadata(p).and_then(|m| m.modified()).ok()?;
        SystemTime::now().duration_since(t).ok()
    };
    const DAY: Duration = Duration::from_secs(86400);
    let sessions = crate::config::data_dir().join("sessions");
    for e in std::fs::read_dir(root()).into_iter().flatten().flatten() {
        let used = age(&sessions.join(format!("{}.json", e.file_name().to_string_lossy())));
        if used.is_none_or(|a| a > 30 * DAY) && age(&e.path()).is_some_and(|a| a > 30 * DAY) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Whether `path` really is in the scratchpad (symlinks followed).
pub fn contains(path: &Path) -> bool {
    let Some(dir) = dir().and_then(|d| d.canonicalize().ok()) else { return false };
    // a dangling symlink doesn't "exist", but writing to it would follow it
    if path.is_symlink() && !path.exists() {
        return false;
    }
    path.ancestors().find(|p| p.exists() || p.is_symlink()).and_then(|p| p.canonicalize().ok()).is_some_and(|p| p.starts_with(&dir))
}

/// A file name that is safe to write and to use as an @mention.
fn clean_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let s: String = base.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    let s = s.trim_matches(['.', '-']);
    let n = s.chars().count();
    // keep the end: it has the extension
    let s: String = s.chars().skip(n.saturating_sub(60)).collect();
    if s.is_empty() { "file".into() } else { s }
}

/// Save something the user pasted. Returns its name: `@name` mentions it.
pub fn save(name: &str, data: &[u8]) -> Result<String, String> {
    use std::io::Write;
    let dir = dir().ok_or("no scratchpad directory")?;
    let mut name = clean_name(name);
    if let Some((_, ext)) = image_type(data) {
        let have = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
        if have != ext && !(ext == "jpg" && have == "jpeg") {
            name = format!("{}.{ext}", name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name));
        }
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    for n in 1..10_000 {
        let name = if n == 1 { format!("{stem}{ext}") } else { format!("{stem}-{n}{ext}") };
        // @name finds the project's files first, so don't reuse one of their names
        if Path::new(&name).exists() {
            continue;
        }
        match std::fs::File::options().write(true).create_new(true).open(dir.join(&name)) {
            Ok(mut f) => return f.write_all(data).map(|_| name).map_err(|e| format!("can't save the file: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("can't save the file in {}: {e}", dir.display())),
        }
    }
    Err("too many files with that name".into())
}

// ---------------------------------------------------------------- images

/// (media type, extension) of the image formats models accept.
pub fn image_type(b: &[u8]) -> Option<(&'static str, &'static str)> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("image/png", "png"))
    } else if b.starts_with(b"\xff\xd8\xff") {
        Some(("image/jpeg", "jpg"))
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some(("image/gif", "gif"))
    } else if b.len() > 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        Some(("image/webp", "webp"))
    } else {
        None
    }
}

pub fn is_image(path: &Path) -> bool {
    use std::io::Read;
    let mut head = vec![];
    path.is_file() && std::fs::File::open(path).is_ok_and(|f| f.take(16).read_to_end(&mut head).is_ok()) && image_type(&head).is_some()
}

/// Width and height from an image's header.
pub fn dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let be = |i: usize| Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32);
    let le = |i: usize| Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32);
    match image_type(b)?.1 {
        "png" => Some((be(16)? << 16 | be(18)?, be(20)? << 16 | be(22)?)),
        "gif" => Some((le(6)?, le(8)?)),
        "jpg" => {
            let mut i = 2;
            loop {
                if *b.get(i)? != 0xff {
                    return None;
                }
                match *b.get(i + 1)? {
                    0xff => i += 1, // padding
                    // start of frame (C4, C8 and CC are other segments)
                    m @ 0xc0..=0xcf if !matches!(m, 0xc4 | 0xc8 | 0xcc) => return Some((be(i + 7)?, be(i + 5)?)),
                    _ => i += 2 + be(i + 2)? as usize,
                }
            }
        }
        _ => match b.get(12..16)? {
            b"VP8X" => Some((1 + le(24)? + ((*b.get(26)? as u32) << 16), 1 + le(27)? + ((*b.get(29)? as u32) << 16))),
            b"VP8L" => {
                let v = le(21)? | le(23)? << 16;
                Some(((v & 0x3fff) + 1, (v >> 14 & 0x3fff) + 1))
            }
            _ => Some((le(26)? & 0x3fff, le(28)? & 0x3fff)),
        },
    }
}

/// Scale an image to fit FIT with whatever the machine has for it.
fn shrink(data: &[u8], ext: &str, dir: &Path) -> Option<Vec<u8>> {
    let src = dir.join(format!("shrink-in.{ext}"));
    std::fs::write(&src, data).ok()?;
    let mut best = None;
    // the same format first, so screenshots stay sharp; then JPEG if that is still too big
    'found: for to in [ext, "jpg"] {
        let out = dir.join(format!("shrink-out.{to}"));
        for tool in ["magick", "convert", "ffmpeg", "sips"] {
            if cfg!(windows) && tool == "convert" {
                continue; // a disk utility there
            }
            let mut c = Command::new(tool);
            match tool {
                "ffmpeg" => {
                    c.args(["-v", "error", "-y", "-i"]).arg(&src);
                    c.args(["-frames:v", "1", "-vf", &format!("scale='min({FIT},iw)':'min({FIT},ih)':force_original_aspect_ratio=decrease")]);
                    c.arg(&out);
                }
                "sips" => {
                    c.args(["-Z", &FIT.to_string(), "-s", "format", if to == "jpg" { "jpeg" } else { to }]).arg(&src).arg("--out").arg(&out);
                }
                _ => {
                    c.arg(format!("{}[0]", src.display())).args(["-auto-orient", "-resize", &format!("{FIT}x{FIT}>"), "-quality", "85"]).arg(&out);
                }
            }
            let _ = std::fs::remove_file(&out);
            let ok = crate::tools::run_process(c, None, &[], 30, dir, &mut |_| {}).is_ok_and(|(_, code, _)| code == Some(0));
            if let Some(b) = std::fs::read(&out).ok().filter(|b| ok && image_type(b).is_some()) {
                let done = b.len() <= MAX_IMAGE;
                best = Some(b);
                if done {
                    break 'found;
                }
                break;
            }
        }
        let _ = std::fs::remove_file(&out);
    }
    for f in [format!("shrink-out.{ext}"), "shrink-out.jpg".into(), format!("shrink-in.{ext}")] {
        let _ = std::fs::remove_file(dir.join(f));
    }
    best
}

/// An image block for the conversation. It refers to a snapshot, since the file itself may
/// change (a screenshot taken again) while what the model saw must not.
pub fn image_block(path: &Path) -> Result<Value, String> {
    let mut data = std::fs::read(path).map_err(|e| e.to_string())?;
    let (_, ext) = image_type(&data).ok_or("not a PNG, JPEG, GIF or WebP image")?;
    let seen = dir().ok_or("no scratchpad directory")?.join(SEEN);
    std::fs::create_dir_all(&seen).map_err(|e| e.to_string())?;
    let side = |b: &[u8]| dimensions(b).map_or(0, |(w, h)| w.max(h));
    if side(&data) > FIT || data.len() > MAX_IMAGE {
        if let Some(b) = shrink(&data, ext, &seen) {
            data = b;
        }
        if data.len() > MAX_IMAGE || side(&data) > MAX_SIDE {
            return Err(format!("too large to show the model ({} KB); installing ImageMagick or ffmpeg lets nib scale it down", data.len() / 1024));
        }
    }
    let (media, ext) = image_type(&data).ok_or("not an image")?;
    use sha2::{Digest, Sha256};
    let hash: String = Sha256::digest(&data).iter().take(12).map(|b| format!("{b:02x}")).collect();
    let snap = seen.join(format!("{hash}.{ext}"));
    if !snap.exists() {
        std::fs::write(&snap, &data).map_err(|e| e.to_string())?;
    }
    Ok(json!({"type": "image", "source": {"type": "file", "media_type": media, "path": snap.display().to_string()}}))
}

fn image_path(b: &Value) -> Option<&str> {
    (b["type"] == "image" && b["source"]["type"] == "file").then(|| b["source"]["path"].as_str())?
}

/// Every image in a message: its own, and those in its tool results.
fn images(m: &Value) -> impl Iterator<Item = &str> {
    let blocks = m["content"].as_array().into_iter().flatten();
    blocks.flat_map(|b| std::iter::once(b).chain(b["content"].as_array().into_iter().flatten())).filter_map(image_path)
}

pub fn has_images(messages: &[Value]) -> bool {
    messages.iter().any(|m| images(m).next().is_some())
}

/// Puts the image data into messages as they are written into a request.
pub struct Loader {
    /// Images before this one (counting from the start of the conversation) are left out.
    first: usize,
    at: std::cell::Cell<usize>,
    hide: bool,
}

impl Loader {
    /// `hide` leaves out every image, for models that can't see them.
    pub fn new(messages: &[Value], hide: bool) -> Loader {
        let sizes: Vec<u64> = messages.iter().flat_map(images).map(|p| std::fs::metadata(p).map_or(0, |m| m.len())).collect();
        let mut total = 0;
        let fits = sizes.iter().rev().take_while(|s| {
            total += **s;
            total <= REQUEST_IMAGES
        });
        let mut first = sizes.len() - fits.count();
        if first > 0 {
            // drop them in batches: each change to old messages throws away the prompt cache
            first = first.next_multiple_of(8).min(sizes.len() - 1);
        }
        Loader { first, at: Default::default(), hide }
    }

    fn block(&self, b: &mut Value) {
        let Some(path) = image_path(b) else { return };
        let i = self.at.replace(self.at.get() + 1);
        let why = if self.hide {
            "this model can't view images"
        } else if i < self.first {
            "left out to save space; read the file again if you need it"
        } else if let Ok(data) = std::fs::read(path) {
            b["source"] = json!({"type": "base64", "media_type": b["source"]["media_type"], "data": B64.encode(data)});
            return;
        } else {
            "the file is gone"
        };
        *b = json!({"type": "text", "text": format!("[image not shown: {why}]")});
    }

    /// The message to send. Call once for each message, in order.
    pub fn load<'a>(&self, m: &'a Value) -> std::borrow::Cow<'a, Value> {
        if images(m).next().is_none() {
            return std::borrow::Cow::Borrowed(m);
        }
        let mut m = m.clone();
        for b in m["content"].as_array_mut().into_iter().flatten() {
            self.block(b);
            for b in b.get_mut("content").and_then(|c| c.as_array_mut()).into_iter().flatten() {
                self.block(b);
            }
        }
        std::borrow::Cow::Owned(m)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A header that says `w`×`h`; enough for everything but decoding it.
    pub fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend(w.to_be_bytes());
        b.extend(h.to_be_bytes());
        b
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(clean_name("../../etc/passwd"), "passwd");
        assert_eq!(clean_name("C:\\Users\\me\\My shot (1).png"), "My-shot--1-.png");
        assert_eq!(clean_name("..."), "file");
        assert_eq!(clean_name(".env"), "env");
        assert!(clean_name(&("x".repeat(300) + ".png")).ends_with("x.png"));
    }

    #[test]
    fn image_headers() {
        assert_eq!(dimensions(&png(1280, 70000)), Some((1280, 70000)));
        assert_eq!(dimensions(b"GIF89a\x40\x01\xf0\x00"), Some((320, 240)));
        assert_eq!(dimensions(b"\xff\xd8\xff\xe0\x00\x04ab\xff\xc0\x00\x11\x08\x00\xf0\x01\x40"), Some((320, 240)));
        assert_eq!(dimensions(b"\xff\xd8\xff\xe0\x00"), None); // cut off
        assert_eq!(dimensions(b"hello"), None);
    }

    #[test]
    fn images_load_into_requests() {
        let dir = std::env::temp_dir().join(format!("nib-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.png");
        std::fs::write(&p, png(1, 1)).unwrap();
        let img = |p: &Path| json!({"type": "image", "source": {"type": "file", "media_type": "image/png", "path": p.display().to_string()}});
        let msgs = [
            json!({"role": "user", "content": "plain"}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": "x"}, img(&p)]},
                img(&dir.join("gone.png")),
            ]}),
        ];
        assert!(has_images(&msgs) && !has_images(&msgs[..1]));
        let l = Loader::new(&msgs, false);
        assert_eq!(*l.load(&msgs[0]), msgs[0]);
        let m = l.load(&msgs[1]);
        assert_eq!(m["content"][0]["content"][1]["source"], json!({"type": "base64", "media_type": "image/png", "data": B64.encode(png(1, 1))}));
        assert_eq!(m["content"][1]["text"], "[image not shown: the file is gone]");
        assert!(!Loader::new(&msgs, true).load(&msgs[1]).to_string().contains("base64"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
