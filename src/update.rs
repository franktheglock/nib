//! Self-update from GitHub releases: `nib update` / `/update`, plus a once-a-day check
//! that tells you when a newer version is out.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const REPO: &str = "franktheglock/nib";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The release asset name for this build ("x86_64-unknown-linux-musl", …).
fn target() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("linux", "arm") => "armv7-unknown-linux-musleabihf",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        ("windows", "aarch64") => "aarch64-pc-windows-msvc",
        _ => return None,
    })
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(Duration::from_secs(60)).user_agent(concat!("nib/", env!("CARGO_PKG_VERSION"))).build()
}

/// "v1.2.3" → (1, 2, 3)
fn parse(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().trim_start_matches('v').split(['.', '-']).map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next().flatten().unwrap_or(0)))
}

pub fn newer(latest: &str, current: &str) -> bool {
    matches!((parse(latest), parse(current)), (Some(a), Some(b)) if a > b)
}

/// The latest release's tag and assets.
fn latest() -> Result<(String, Vec<Value>), String> {
    let v: Value = agent()
        .get(&format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .set("accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("couldn't reach GitHub: {e}"))?
        .into_string()
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?;
    let tag = v["tag_name"].as_str().ok_or("no release found")?.to_string();
    Ok((tag, v["assets"].as_array().cloned().unwrap_or_default()))
}

fn download(url: &str) -> Result<Vec<u8>, String> {
    let resp = agent().get(url).call().map_err(|e| format!("download failed: {e}"))?;
    let mut buf = vec![];
    resp.into_reader().take(200_000_000).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf)
}

fn cache_file() -> PathBuf {
    crate::config::data_dir().join("update-check.json")
}

/// At most once a day: the latest version, if it's newer than this one. Network I/O.
pub fn check_daily() -> Option<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let cached: Option<Value> = std::fs::read_to_string(cache_file()).ok().and_then(|s| serde_json::from_str(&s).ok());
    let tag = match cached {
        Some(c) if now.saturating_sub(c["checked"].as_u64().unwrap_or(0)) < 86_400 => c["latest"].as_str()?.to_string(),
        _ => {
            let (tag, _) = latest().ok()?;
            let _ = std::fs::create_dir_all(crate::config::data_dir());
            let _ = std::fs::write(cache_file(), serde_json::json!({"checked": now, "latest": tag}).to_string());
            tag
        }
    };
    newer(&tag, VERSION).then_some(tag)
}

/// Replace the running binary with the latest release. `say` reports progress.
/// Returns the new version, or None if already up to date.
pub fn run(say: &mut dyn FnMut(String)) -> Result<Option<String>, String> {
    let target = target().ok_or("no prebuilt nib for this platform; build it from source with cargo")?;
    say("checking GitHub for the latest release…".into());
    let (tag, assets) = latest()?;
    if !newer(&tag, VERSION) {
        let _ = std::fs::remove_file(cache_file());
        return Ok(None);
    }
    let windows = cfg!(windows);
    let name = format!("nib-{target}.{}", if windows { "zip" } else { "tar.gz" });
    let url_of = |n: &str| assets.iter().find(|a| a["name"].as_str() == Some(n)).and_then(|a| a["browser_download_url"].as_str()).map(String::from);
    let url = url_of(&name).ok_or(format!("release {tag} has no {name}"))?;
    say(format!("downloading {tag} ({name})…"));
    let archive = download(&url)?;
    // verify against the release's checksums
    let sums = String::from_utf8(download(&url_of("SHA256SUMS").ok_or(format!("release {tag} has no SHA256SUMS"))?)?).map_err(|e| e.to_string())?;
    let want = sums
        .lines()
        .find_map(|l| {
            let (h, f) = l.split_once(char::is_whitespace)?;
            (f.trim().trim_start_matches('*') == name).then(|| h.to_lowercase())
        })
        .ok_or(format!("{name} isn't in SHA256SUMS"))?;
    let got: String = Sha256::digest(&archive).iter().map(|b| format!("{b:02x}")).collect();
    if got != want {
        return Err(format!("checksum mismatch for {name}: not installing it"));
    }

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let dir = exe.parent().ok_or("can't tell where nib is installed")?.to_path_buf();
    let work = dir.join(".nib-update");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| denied(&dir, e))?;
    let result = install(&archive, &name, &work, &exe);
    let _ = std::fs::remove_dir_all(&work);
    result?;
    let _ = std::fs::remove_file(cache_file());
    Ok(Some(tag))
}

fn denied(dir: &Path, e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        format!("no permission to write {}; run the update as an administrator (e.g. sudo nib update)", dir.display())
    } else {
        format!("{}: {e}", dir.display())
    }
}

fn install(archive: &[u8], name: &str, work: &Path, exe: &Path) -> Result<(), String> {
    let file = work.join(name);
    std::fs::write(&file, archive).map_err(|e| e.to_string())?;
    // tar ships with Linux, macOS and Windows 10+ (where it reads zip files too)
    let out = std::process::Command::new("tar")
        .arg(if name.ends_with(".zip") { "-xf" } else { "-xzf" })
        .arg(&file)
        .arg("-C")
        .arg(work)
        .output()
        .map_err(|e| format!("couldn't run tar to unpack the download: {e}"))?;
    if !out.status.success() {
        return Err(format!("unpacking failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let bin = work.join(if cfg!(windows) { "nib.exe" } else { "nib" });
    if !bin.is_file() {
        return Err("the download didn't contain a nib binary".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        // rename over the running binary: atomic, and the running process keeps its copy
        std::fs::rename(&bin, exe).map_err(|e| denied(exe.parent().unwrap_or(exe), e))?;
    }
    #[cfg(windows)]
    {
        // a running .exe can't be overwritten, but it can be renamed out of the way
        let old = exe.with_extension("exe.old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old).map_err(|e| denied(exe.parent().unwrap_or(exe), e))?;
        if let Err(e) = std::fs::rename(&bin, exe) {
            let _ = std::fs::rename(&old, exe);
            return Err(e.to_string());
        }
    }
    Ok(())
}

/// Remove the previous binary a Windows update left behind.
pub fn cleanup() {
    if cfg!(windows) {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::fs::remove_file(exe.with_extension("exe.old"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions() {
        assert!(newer("v0.2.0", "0.1.0"));
        assert!(newer("v0.1.1", "0.1.0"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(!newer("v0.1.0", "0.1.0"));
        assert!(!newer("v0.0.9", "0.1.0"));
        assert!(!newer("nightly", "0.1.0"));
        assert!(target().is_some());
    }
}
