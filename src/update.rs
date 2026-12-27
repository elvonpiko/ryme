//! A settings check against the GitHub release. A newer build is downloaded,
//! checked against SHA256SUMS, and applied when the user asks.
//!
//! Asset names match .github/workflows/release.yml.

#![cfg_attr(feature = "no-self-update", allow(dead_code))]

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use sha2::{Digest, Sha256};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const LATEST: &str = "https://api.github.com/repos/elvonpiko/ryme/releases/latest";

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum Kind {
    WindowsSetup,
    Replace,
    Deb,
    Pacman,
    Disk,
}

struct Ready {
    version: String,
    path: PathBuf,
    kind: Kind,
}

static READY: Mutex<Option<Ready>> = Mutex::new(None);

pub enum Found {
    Current,
    Ready(String),
    Failed(String),
}

fn drop_package(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Look up the latest release. Downloads and checks it when a newer one exists.
#[cfg(feature = "no-self-update")]
pub fn check() -> Found {
    Found::Failed("This build does not update itself.".into())
}

/// Look up the latest release. Downloads and checks it when a newer one exists.
#[cfg(not(feature = "no-self-update"))]
pub fn check() -> Found {
    if let Some(version) = READY
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|ready| ready.version.clone()))
    {
        return Found::Ready(version);
    }
    let Some((name, kind)) = asset() else {
        return Found::Failed("No update is published for this system.".into());
    };
    let release = match fetch_latest() {
        Ok(release) => release,
        Err(_) => return Found::Failed("Could not check for an update.".into()),
    };
    if !strict_tag(&release.tag) {
        return Found::Failed("Could not check for an update.".into());
    }
    if !is_newer(&release.tag, CURRENT) {
        return Found::Current;
    }
    let Some(url) = release.assets.get(name).cloned() else {
        return Found::Failed("No update is published for this system.".into());
    };
    if !allowed(&url) {
        return Found::Failed("Could not check for an update.".into());
    }
    let Some(dir) = crate::local::update_dir() else {
        return Found::Failed("Could not save the update.".into());
    };
    let path = dir.join(name);
    if download(&url, &path).is_err() {
        drop_package(&path);
        return Found::Failed("Could not download the update.".into());
    }
    let sums_url = format!(
        "https://github.com/elvonpiko/ryme/releases/download/{}/SHA256SUMS",
        release.tag
    );
    let sums_path = dir.join("SHA256SUMS");
    if download(&sums_url, &sums_path).is_err() {
        drop_package(&path);
        return Found::Failed("Could not check the update.".into());
    }
    let Ok(sums) = fs::read_to_string(&sums_path) else {
        drop_package(&path);
        return Found::Failed("Could not check the update.".into());
    };
    let sig_url = format!(
        "https://github.com/elvonpiko/ryme/releases/download/{}/SHA256SUMS.sig",
        release.tag
    );
    let sig_path = dir.join("SHA256SUMS.sig");
    if download(&sig_url, &sig_path).is_err() {
        drop_package(&path);
        return Found::Failed("The update was not signed.".into());
    }
    let Ok(sig_text) = fs::read_to_string(&sig_path) else {
        drop_package(&path);
        return Found::Failed("The update was not signed.".into());
    };
    let Some(signature) = decode_hex(sig_text.trim()) else {
        drop_package(&path);
        return Found::Failed("The update was not signed.".into());
    };
    if !ryme_server::verify_sums(sums.as_bytes(), &signature) {
        drop_package(&path);
        return Found::Failed("The update was not signed.".into());
    }
    let Some(signed) = signed_release(&sums) else {
        drop_package(&path);
        return Found::Failed("The update was not signed.".into());
    };
    let tag = release.tag.trim().trim_start_matches('v');
    if signed != tag || !is_newer(signed, CURRENT) {
        drop_package(&path);
        return Found::Failed("The update was not signed.".into());
    }
    let Some(want) = sum_for(&sums, name) else {
        drop_package(&path);
        return Found::Failed("Could not check the update.".into());
    };
    let Ok(got) = sha256_file(&path) else {
        drop_package(&path);
        return Found::Failed("Could not check the update.".into());
    };
    if !want.eq_ignore_ascii_case(&got) {
        drop_package(&path);
        return Found::Failed("The update did not match.".into());
    }
    let version = signed.to_string();
    let Ok(mut guard) = READY.lock() else {
        drop_package(&path);
        return Found::Failed("Could not save the update.".into());
    };
    *guard = Some(Ready {
        version: version.clone(),
        path,
        kind,
    });
    Found::Ready(version)
}

#[cfg(feature = "no-self-update")]
pub fn launch(rt: tokio::runtime::Handle, on_error: impl FnOnce(String) + Send + 'static) {
    let _ = (rt, on_error);
}

#[cfg(not(feature = "no-self-update"))]
pub fn launch(rt: tokio::runtime::Handle, on_error: impl FnOnce(String) + Send + 'static) {
    let ready = READY.lock().expect("update").take();
    let Some(ready) = ready else {
        return;
    };
    let restore = ready.clone_ready();
    rt.spawn(async move {
        let result = tokio::task::spawn_blocking(move || install(&ready)).await;
        let failed = match result {
            Ok(Ok(())) => None,
            Ok(Err(message)) => Some(message),
            Err(_) => Some("Could not apply the update.".into()),
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(message) = failed {
                *READY.lock().expect("update") = Some(restore);
                on_error(message);
            } else {
                let _ = slint::quit_event_loop();
            }
        });
    });
}

struct Release {
    tag: String,
    assets: std::collections::HashMap<String, String>,
}

fn fetch_latest() -> Result<Release, String> {
    let response = agent(Duration::from_secs(20))
        .get(LATEST)
        .set("User-Agent", "ryme")
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|_| "no release".to_string())?;
    let value: serde_json::Value = response.into_json().map_err(|_| "no release".to_string())?;
    let tag = value
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if tag.is_empty() {
        return Err("no release".into());
    }
    let mut assets = std::collections::HashMap::new();
    if let Some(list) = value.get("assets").and_then(|v| v.as_array()) {
        for item in list {
            let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(url) = item.get("browser_download_url").and_then(|v| v.as_str()) else {
                continue;
            };
            assets.insert(name.to_string(), url.to_string());
        }
    }
    Ok(Release { tag, assets })
}

const MAX_UPDATE: u64 = 80 * 1024 * 1024;

fn download(url: &str, dest: &Path) -> Result<(), String> {
    if !allowed(url) {
        return Err("unexpected download".into());
    }
    let response = agent(Duration::from_secs(180))
        .get(url)
        .set("User-Agent", "ryme")
        .call()
        .map_err(|_| "download failed".to_string())?;
    if let Some(len) = response
        .header("content-length")
        .and_then(|value| value.parse::<u64>().ok())
    {
        if len > MAX_UPDATE {
            return Err("the update is too large".into());
        }
    }
    save_limited(&mut response.into_reader(), dest, MAX_UPDATE)
}

fn save_limited(reader: &mut impl Read, dest: &Path, max: u64) -> Result<(), String> {
    let partial = dest.with_extension("partial");
    let mut file = File::create(&partial).map_err(|_| "could not save the update".to_string())?;
    let mut buf = [0_u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|_| "download failed".to_string())?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > max {
            drop(file);
            let _ = fs::remove_file(&partial);
            return Err("the update is too large".into());
        }
        file.write_all(&buf[..n])
            .map_err(|_| "download failed".to_string())?;
    }
    file.flush().ok();
    drop(file);
    fs::rename(&partial, dest).map_err(|_| "could not save the update".to_string())?;
    Ok(())
}

fn install(ready: &Ready) -> Result<(), String> {
    match ready.kind {
        Kind::WindowsSetup => install_setup(&ready.path),
        Kind::Replace => install_replace(&ready.path),
        Kind::Deb => install_deb(&ready.path),
        Kind::Pacman => install_pacman(&ready.path),
        Kind::Disk => install_disk(&ready.path),
    }
}

fn install_setup(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED: u32 = 0x0000_0008 | 0x0000_0200 | 0x0100_0000;
        crate::single::release();
        std::process::Command::new(path)
            .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
            .creation_flags(DETACHED)
            .spawn()
            .map_err(|_| "could not start the installer".to_string())?;
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("could not start the installer".into())
    }
}

fn install_replace(new_file: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|_| "could not find Ryme".to_string())?;
    if app_bundle(&exe).is_some() {
        return Err("This Mac build has to be updated from the disk image.".into());
    }
    let backup = exe.with_extension("previous");
    fs::copy(&exe, &backup).map_err(|_| "could not save the update".to_string())?;
    let staged = exe.with_extension("new");
    fs::copy(new_file, &staged).map_err(|_| "could not save the update".to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
            .map_err(|_| "could not save the update".to_string())?;
    }
    if fs::rename(&staged, &exe).is_err() {
        let _ = fs::copy(&backup, &exe);
        return Err("could not replace Ryme".into());
    }
    if std::process::Command::new(&exe)
        .arg("--handoff")
        .spawn()
        .is_err()
    {
        let _ = fs::copy(&backup, &exe);
        return Err("could not restart Ryme".into());
    }
    crate::single::release();
    Ok(())
}

fn install_disk(dmg: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|_| "could not find Ryme".to_string())?;
    let Some(app) = app_bundle(&exe) else {
        return Err("Open the Ryme disk image and drag it to Applications.".into());
    };
    let mount = crate::local::update_dir()
        .ok_or_else(|| "could not save the update".to_string())?
        .join("mount");
    let _ = fs::remove_dir_all(&mount);
    fs::create_dir_all(&mount).map_err(|_| "could not save the update".to_string())?;
    let attached = std::process::Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-mountpoint"])
        .arg(&mount)
        .arg(dmg)
        .status()
        .map_err(|_| "could not open the update".to_string())?;
    if !attached.success() {
        return Err("could not open the update".into());
    }
    let incoming = mount.join("Ryme.app");
    let parent = app
        .parent()
        .ok_or_else(|| "could not replace Ryme".to_string())?;
    let staged = parent.join("Ryme.app.next");
    let backup = parent.join("Ryme.app.previous");
    let _ = fs::remove_dir_all(&staged);
    let copied = std::process::Command::new("ditto")
        .arg(&incoming)
        .arg(&staged)
        .status();
    let _ = std::process::Command::new("hdiutil")
        .args(["detach", "-force"])
        .arg(&mount)
        .status();
    if !matches!(copied, Ok(status) if status.success()) {
        let _ = fs::remove_dir_all(&staged);
        return Err("could not save the update".into());
    }
    let _ = fs::remove_dir_all(&backup);
    if fs::rename(&app, &backup).is_err() {
        let _ = fs::remove_dir_all(&staged);
        return Err("could not replace Ryme".into());
    }
    if fs::rename(&staged, &app).is_err() {
        let _ = fs::rename(&backup, &app);
        return Err("could not replace Ryme".into());
    }
    if std::process::Command::new("open")
        .arg(&app)
        .args(["--args", "--handoff"])
        .spawn()
        .is_err()
    {
        let _ = fs::remove_dir_all(&app);
        let _ = fs::rename(&backup, &app);
        return Err("could not restart Ryme".into());
    }
    crate::single::release();
    Ok(())
}

fn app_bundle(exe: &Path) -> Option<PathBuf> {
    let mut cur = exe.parent()?;
    loop {
        if cur.extension().and_then(|ext| ext.to_str()) == Some("app") {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
}

fn install_deb(path: &Path) -> Result<(), String> {
    install_system(path, "dpkg", &["-i"])
}

fn install_pacman(path: &Path) -> Result<(), String> {
    install_system(path, "pacman", &["-U", "--noconfirm"])
}

fn install_system(path: &Path, program: &str, args: &[&str]) -> Result<(), String> {
    let relaunch = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ryme"));
    let status = std::process::Command::new("pkexec")
        .arg(program)
        .args(args)
        .arg(path)
        .status()
        .map_err(|_| "could not start the installer".to_string())?;
    if !status.success() {
        return Err("The update was not installed.".into());
    }
    std::process::Command::new(&relaunch)
        .arg("--handoff")
        .spawn()
        .map_err(|_| "Ryme was updated. Open it again.".to_string())?;
    crate::single::release();
    Ok(())
}

fn asset() -> Option<(&'static str, Kind)> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    return Some(("Ryme-Setup-x64.exe", Kind::WindowsSetup));
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        if can_replace_exe() {
            return Some(("ryme-x86_64-unknown-linux-gnu", Kind::Replace));
        }
        if arch_linux() {
            return Some(("ryme-x86_64.pkg.tar.zst", Kind::Pacman));
        }
        Some(("ryme-amd64.deb", Kind::Deb))
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return Some(("Ryme-mac-arm64.dmg", Kind::Disk));
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return Some(("Ryme-mac-intel.dmg", Kind::Disk));
    #[cfg(not(any(
        all(windows, target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
    )))]
    return None;
}

#[cfg(target_os = "linux")]
fn arch_linux() -> bool {
    fs::read_to_string("/etc/os-release")
        .ok()
        .is_some_and(|text| arch_like_release(&text))
}

#[cfg(any(test, target_os = "linux"))]
fn arch_like_release(text: &str) -> bool {
    let mut id = "";
    let mut like = "";
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("ID=") {
            id = value.trim().trim_matches('"');
        } else if let Some(value) = line.strip_prefix("ID_LIKE=") {
            like = value.trim().trim_matches('"');
        }
    }
    id == "arch" || like.split_whitespace().any(|part| part == "arch")
}

#[cfg(target_os = "linux")]
fn can_replace_exe() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let probe = dir.join(".ryme-update-probe");
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(probe);
            true
        }
        Err(_) => false,
    }
}

fn allowed(url: &str) -> bool {
    url.starts_with("https://github.com/elvonpiko/ryme/releases/download/")
        || url.starts_with("https://release-assets.githubusercontent.com/")
        || url.starts_with("https://objects.githubusercontent.com/")
}

fn agent(read: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(read)
        .timeout_write(Duration::from_secs(30))
        .build()
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() != 128 || bytes.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(64);
    let mut index = 0;
    while index < bytes.len() {
        let hi = nibble(bytes[index])?;
        let lo = nibble(bytes[index + 1])?;
        out.push((hi << 4) | lo);
        index += 2;
    }
    Some(out)
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn signed_release(sums: &str) -> Option<&str> {
    for line in sums.lines() {
        if let Some(version) = line.strip_prefix("# ryme-release ") {
            let version = version.trim();
            let version = version.strip_prefix('v').unwrap_or(version);
            if strict_tag(version) {
                return Some(version);
            }
            return None;
        }
    }
    None
}

fn strict_tag(value: &str) -> bool {
    let value = value.trim();
    let value = value.strip_prefix('v').unwrap_or(value);
    let mut parts = value.split('.');
    let ok = |part: Option<&str>| {
        part.is_some_and(|part| {
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && (part == "0" || !part.starts_with('0'))
        })
    };
    ok(parts.next()) && ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}

fn sum_for<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let file = parts.next()?;
        if file == name {
            return Some(hash);
        }
    }
    None
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    fn parse(value: &str) -> Option<[u64; 3]> {
        let value = value.trim().trim_start_matches('v');
        let value = value.split('-').next().unwrap_or(value);
        let mut parts = value.split('.');
        Some([
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next().unwrap_or("0").parse().ok()?,
        ])
    }
    match (parse(latest), parse(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

impl Ready {
    fn clone_ready(&self) -> Ready {
        Ready {
            version: self.version.clone(),
            path: self.path.clone(),
            kind: self.kind,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        allowed, app_bundle, arch_like_release, decode_hex, drop_package, is_newer, save_limited,
        signed_release, strict_tag, sum_for,
    };
    use std::io::Cursor;
    use std::path::Path;

    #[test]
    fn a_newer_tag_is_newer() {
        assert!(is_newer("v0.1.2", "0.1.1"));
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(!is_newer("0.1.1", "0.1.1"));
        assert!(!is_newer("v0.1.0", "0.1.1"));
    }

    #[test]
    fn sums_match_the_release_file() {
        let sums = "# ryme-release 0.1.50\nabc  ryme-amd64.deb\ndef  Ryme-Setup-x64.exe\n";
        assert_eq!(sum_for(sums, "Ryme-Setup-x64.exe"), Some("def"));
        assert_eq!(sum_for(sums, "missing"), None);
    }

    #[test]
    fn a_signed_release_line_names_the_version() {
        let sums = "# ryme-release 0.1.50\nabc  ryme-amd64.deb\n";
        assert_eq!(signed_release(sums), Some("0.1.50"));
        assert_eq!(signed_release("abc  ryme-amd64.deb\n"), None);
        assert_eq!(signed_release("# ryme-release latest\n"), None);
        assert_eq!(signed_release("# ryme-release v0.1.50\n"), Some("0.1.50"));
        assert!(strict_tag("v0.1.50"));
        assert!(strict_tag("0.1.50"));
        assert!(!strict_tag("0.1"));
        assert!(!strict_tag("0.1.50-beta"));
        assert!(!strict_tag("00.01.50"));
        assert!(!strict_tag("vv0.1.50"));
    }

    #[test]
    fn arch_and_arch_like_releases_use_pacman() {
        assert!(arch_like_release("ID=arch\n"));
        assert!(arch_like_release("ID=manjaro\nID_LIKE=arch\n"));
        assert!(arch_like_release("ID=\"endeavouros\"\nID_LIKE=\"arch\"\n"));
        assert!(!arch_like_release("ID=ubuntu\nID_LIKE=debian\n"));
        assert!(!arch_like_release("ID=debian\n"));
    }

    #[test]
    fn a_signature_is_64_bytes_of_hex() {
        assert!(decode_hex(&"ab".repeat(64)).unwrap().len() == 64);
        assert!(decode_hex("abcd").is_none());
        assert!(decode_hex(&"zz".repeat(64)).is_none());
    }

    #[test]
    fn an_executable_inside_the_bundle_is_not_the_bundle() {
        let exe = Path::new("/Applications/Ryme.app/Contents/MacOS/Ryme");
        assert_eq!(
            app_bundle(exe).as_deref(),
            Some(Path::new("/Applications/Ryme.app"))
        );
        assert!(app_bundle(Path::new("/usr/bin/ryme")).is_none());
    }

    #[test]
    fn downloads_stay_on_the_release() {
        assert!(allowed(
            "https://github.com/elvonpiko/ryme/releases/download/v0.1.2/Ryme-Setup-x64.exe"
        ));
        assert!(!allowed("https://example.com/Ryme-Setup-x64.exe"));
    }

    #[test]
    fn a_download_larger_than_the_cap_is_not_kept() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("ryme-update-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join("blob");
        let mut big = Cursor::new(vec![1u8; 32]);
        let err = save_limited(&mut big, &dest, 8).unwrap_err();
        assert!(err.contains("too large"));
        assert!(!dest.exists());
        assert!(!dest.with_extension("partial").exists());
        let mut small = Cursor::new(b"ryme".to_vec());
        save_limited(&mut small, &dest, 8).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"ryme");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_check_deletes_the_downloaded_package() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("ryme-drop-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("ryme-amd64.deb");
        std::fs::write(&path, b"pkg").unwrap();
        drop_package(&path);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "no-self-update")]
    #[test]
    fn a_packager_build_does_not_self_update() {
        match super::check() {
            super::Found::Failed(message) => assert!(message.contains("does not update")),
            super::Found::Current => panic!("packager build reported current"),
            super::Found::Ready(_) => panic!("packager build offered an update"),
        }
    }
}
