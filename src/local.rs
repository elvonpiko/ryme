use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

pub struct Saved {
    pub name: String,
    pub invite: String,
    pub channel: String,
    pub resume: bool,
    /// Older versions kept noise suppression here as a switch. See [`denoise_mode`].
    pub denoise: bool,
    pub muted: bool,
    pub deaf: bool,
    pub ptt: bool,
    /// Secret from the last Welcome. A later hello uses it to replace that session.
    pub ticket: [u8; 32],
}

#[derive(Clone, Copy)]
pub struct Level {
    pub gain: f32,
    pub quiet: bool,
}

pub fn load() -> Option<Saved> {
    parse(&fs::read_to_string(path()?).ok()?)
}

fn parse(text: &str) -> Option<Saved> {
    let mut lines = text.lines();
    if lines.next()? != "v1" {
        return None;
    }
    let name = lines.next()?.to_string();
    let invite = lines.next()?.to_string();
    let channel = lines.next().unwrap_or("Lobby").to_string();
    let resume = lines.next().is_some_and(|line| line == "1");
    let denoise = lines.next().map(|line| line != "0").unwrap_or(true);
    let muted = lines.next().map(|line| line == "1").unwrap_or(false);
    let deaf = lines.next().map(|line| line == "1").unwrap_or(false);
    let ptt = lines.next().map(|line| line == "1").unwrap_or(false);
    let ticket = lines.next().and_then(decode_hex).unwrap_or([0; 32]);
    if name.is_empty() || invite.is_empty() || name.contains('\n') || invite.contains('\n') {
        return None;
    }
    Some(Saved {
        name,
        invite,
        channel,
        resume,
        denoise,
        muted,
        deaf,
        ptt,
        ticket,
    })
}

pub fn store(saved: &Saved) {
    let Some(path) = path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    let body = format!(
        "v1\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        saved.name,
        saved.invite,
        saved.channel,
        if saved.resume { "1" } else { "0" },
        if saved.denoise { "1" } else { "0" },
        if saved.muted { "1" } else { "0" },
        if saved.deaf { "1" } else { "0" },
        if saved.ptt { "1" } else { "0" },
        hex_encode(&saved.ticket)
    );
    let _ = write_private(&path, body.as_bytes());
}

fn path() -> Option<PathBuf> {
    Some(dir()?.join("session"))
}

pub(crate) fn update_dir() -> Option<PathBuf> {
    let dir = dir()?.join("update");
    fs::create_dir_all(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    Some(dir)
}

/// This install's stable id. Other people store a volume against it.
/// The card this install shows to one server. A different host sees a different
/// value, so rooms on unrelated servers cannot be tied together by it.
pub fn card_for(server: &[u8; 32]) -> u64 {
    let mut message = [0u8; 44];
    message[..12].copy_from_slice(b"ryme-card-v1");
    message[12..].copy_from_slice(server);
    let digest = hmac_sha256(&card().to_le_bytes(), &message);
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    let mixed = u64::from_le_bytes(bytes);
    if mixed == 0 {
        1
    } else {
        mixed
    }
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for index in 0..64 {
        ipad[index] ^= block[index];
        opad[index] ^= block[index];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    outer.finalize().into()
}

pub fn card() -> u64 {
    if let Some(card) = read_card() {
        return card;
    }
    let card = fresh_card();
    write_card(card);
    card
}

fn read_card() -> Option<u64> {
    let text = fs::read_to_string(dir()?.join("card")).ok()?;
    let card = u64::from_str_radix(text.trim(), 16).ok()?;
    (card != 0).then_some(card)
}

fn write_card(card: u64) {
    let Some(path) = dir().map(|dir| dir.join("card")) else {
        return;
    };
    let _ = write_private(&path, format!("{card:016x}\n").as_bytes());
}

fn fresh_card() -> u64 {
    let mut bytes = [0u8; 8];
    fill_random(&mut bytes);
    let card = u64::from_le_bytes(bytes);
    if card == 0 {
        1
    } else {
        card
    }
}

fn fill_random(bytes: &mut [u8]) {
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
            if file.read_exact(bytes).is_ok() {
                return;
            }
        }
    }
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        extern "system" {
            fn SystemFunction036(buf: *mut u8, len: u32) -> u8;
        }
        let ok = unsafe { SystemFunction036(bytes.as_mut_ptr(), bytes.len() as u32) };
        if ok != 0 {
            return;
        }
    }
    panic!("operating system random failed");
}

pub fn load_levels(server: &[u8; 32]) -> HashMap<u64, Level> {
    let Some(text) = dir().and_then(|dir| fs::read_to_string(dir.join("levels")).ok()) else {
        return HashMap::new();
    };
    let server = hex_encode(server);
    let mut levels = HashMap::new();
    for line in text.lines().skip(1) {
        let mut parts = line.split(' ');
        let Some(fp) = parts.next() else { continue };
        if fp != server {
            continue;
        }
        let Some(card) = parts
            .next()
            .and_then(|word| u64::from_str_radix(word, 16).ok())
        else {
            continue;
        };
        let Some(gain) = parts.next().and_then(|word| word.parse::<i32>().ok()) else {
            continue;
        };
        let quiet = parts.next() == Some("1");
        levels.insert(
            card,
            Level {
                gain: (gain as f32 / 1000.0).clamp(0.0, 2.0),
                quiet,
            },
        );
    }
    levels
}

pub fn store_levels(server: &[u8; 32], levels: &HashMap<u64, Level>) {
    let Some(path) = dir().map(|dir| dir.join("levels")) else {
        return;
    };
    let mut kept = Vec::new();
    if let Ok(text) = fs::read_to_string(&path) {
        let server_hex = hex_encode(server);
        for line in text.lines().skip(1) {
            if line.split(' ').next() != Some(server_hex.as_str()) && !line.is_empty() {
                kept.push(line.to_string());
            }
        }
    }
    let mut body = String::from("v1\n");
    for line in kept {
        body.push_str(&line);
        body.push('\n');
    }
    let server_hex = hex_encode(server);
    let mut rows: Vec<_> = levels.iter().collect();
    rows.sort_by_key(|(card, _)| *card);
    for (card, level) in rows {
        let gain = (level.gain.clamp(0.0, 2.0) * 1000.0).round() as i32;
        body.push_str(&format!(
            "{server_hex} {card:016x} {gain} {}\n",
            if level.quiet { "1" } else { "0" }
        ));
    }
    let _ = write_private(&path, body.as_bytes());
}

fn decode_hex(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for index in 0..32 {
        let hi = nibble(bytes[index * 2])?;
        let lo = nibble(bytes[index * 2 + 1])?;
        out[index] = (hi << 4) | lo;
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

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
thread_local! {
    static TEST_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(path) = TEST_DIR.with(|slot| slot.borrow().clone()) {
        return Some(path);
    }
    let mut base = data_home()?;
    base.push("ryme");
    Some(base)
}

fn data_home() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        return std::env::var_os("APPDATA").map(PathBuf::from);
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = std::env::var_os("XDG_DATA_HOME") {
            return Some(PathBuf::from(dir));
        }
        let mut home = PathBuf::from(std::env::var_os("HOME")?);
        home.push(".local");
        home.push("share");
        Some(home)
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
    }
    let tmp = temp_path(path);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    Ok(())
}

pub struct AudioPref {
    pub input: String,
    pub output: String,
    pub key: char,
    pub aec: bool,
    /// 0 = Off, 1 = Balanced (default), 2 = Strong.
    pub denoise_mode: u8,
    pub minimize_to_tray: bool,
}

pub fn load_audio() -> AudioPref {
    let text = dir()
        .and_then(|dir| fs::read_to_string(dir.join("audio")).ok())
        .unwrap_or_default();
    parse_audio(&text)
}

fn parse_audio(text: &str) -> AudioPref {
    let mut lines = text.lines();
    let input = device_name(lines.next().unwrap_or("default"));
    let output = device_name(lines.next().unwrap_or("default"));
    let key = lines
        .next()
        .and_then(|line| line.chars().next())
        .filter(|ch| ch.is_ascii_alphabetic())
        .map(|ch| ch.to_ascii_uppercase())
        .unwrap_or('V');
    // Line 4 was the speakerphone switch. It is read past so the lines after it
    // keep their places.
    let _legacy_speakerphone = lines.next();
    let aec = lines.next().map(|line| line != "0").unwrap_or(true);
    let denoise_mode = match lines.next() {
        Some("0") => 0,
        Some("2") => 2,
        _ => 1,
    };
    // Consume legacy line 7 (`low_latency`) so older config files keep line 8
    // (`minimize_to_tray`) aligned without failing to load.
    let _legacy_low_latency = lines.next();
    let minimize_to_tray = lines.next().map(|line| line != "0").unwrap_or(true);
    AudioPref {
        input,
        output,
        key,
        aec,
        denoise_mode,
        minimize_to_tray,
    }
}

fn format_audio(pref: &AudioPref) -> String {
    let key = if pref.key.is_ascii_alphabetic() {
        pref.key.to_ascii_uppercase()
    } else {
        'V'
    };
    let mode = pref.denoise_mode.min(2);
    format!(
        "{}\n{}\n{key}\n0\n{}\n{mode}\n0\n{}\n",
        device_name(&pref.input),
        device_name(&pref.output),
        if pref.aec { "1" } else { "0" },
        if pref.minimize_to_tray { "1" } else { "0" },
    )
}

pub fn store_audio(pref: &AudioPref) {
    let Some(path) = dir().map(|dir| dir.join("audio")) else {
        return;
    };
    let body = format_audio(pref);
    let _ = write_private(&path, body.as_bytes());
}

/// The noise suppression mode to start with. The mode lives in the audio file.
/// An older file can still hold the switch that came before it, and off there
/// stays off.
pub fn denoise_mode(saved_on: bool, mode: u8) -> u8 {
    if saved_on {
        mode.min(2)
    } else {
        0
    }
}

fn device_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() || name.contains(['\n', '\r']) {
        "default".to_string()
    } else {
        name.to_string()
    }
}

pub struct Switches {
    pub muted: bool,
    pub deaf: bool,
    pub ptt: bool,
    pub denoise: bool,
}

pub fn load_switches() -> Option<Switches> {
    let text = fs::read_to_string(dir()?.join("switches")).ok()?;
    let mut lines = text.lines();
    if lines.next()? != "v1" {
        return None;
    }
    Some(Switches {
        muted: lines.next().is_some_and(|line| line == "1"),
        deaf: lines.next().is_some_and(|line| line == "1"),
        ptt: lines.next().is_some_and(|line| line == "1"),
        denoise: lines.next().map(|line| line != "0").unwrap_or(true),
    })
}

pub fn store_switches(switches: &Switches) {
    let Some(path) = dir().map(|dir| dir.join("switches")) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let body = format!(
        "v1\n{}\n{}\n{}\n{}\n",
        if switches.muted { "1" } else { "0" },
        if switches.deaf { "1" } else { "0" },
        if switches.ptt { "1" } else { "0" },
        if switches.denoise { "1" } else { "0" }
    );
    let _ = write_private(&path, body.as_bytes());
}

/// Remove the saved invite and resume ticket. Device and mute files stay.
pub fn forget_session() -> bool {
    let Some(path) = path() else {
        return false;
    };
    if !path.exists() {
        return true;
    }
    fs::remove_file(path).is_ok()
}

/// The clickable list of old invites is gone. Drop the file so it cannot return.
pub fn forget_servers() {
    if let Some(path) = dir().map(|dir| dir.join("servers")) {
        let _ = fs::remove_file(path);
    }
}

/// A second launch, or a ryme:// open, leaves the link here for the running card.
pub fn stage_invite(invite: &str) {
    let invite = invite.trim();
    if !invite.starts_with("ryme://") || invite.contains(char::is_whitespace) {
        return;
    }
    let Some(path) = dir().map(|dir| dir.join("open-invite")) else {
        return;
    };
    let _ = write_private(&path, invite.as_bytes());
}

pub fn take_staged_invite() -> Option<String> {
    let path = dir()?.join("open-invite");
    let text = fs::read_to_string(&path).ok()?;
    let _ = fs::remove_file(path);
    let text = text.trim().to_string();
    text.starts_with("ryme://").then_some(text)
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::parse;

    #[test]
    fn an_older_session_stays_quiet_about_the_microphone() {
        let saved = parse("v1\nMara\nryme://127.0.0.1:1542/#ab\nLobby\n1\n1\n").unwrap();
        assert!(!saved.muted);
        assert!(!saved.deaf);
        assert!(!saved.ptt);
        assert!(saved.denoise);
    }

    #[test]
    fn microphone_switches_roundtrip() {
        let saved = parse("v1\nMara\nryme://h:1/#ab\nRanked\n1\n0\n1\n0\n1\n").unwrap();
        assert!(saved.muted);
        assert!(!saved.deaf);
        assert!(saved.ptt);
        assert!(!saved.denoise);
        assert_eq!(saved.channel, "Ranked");
    }

    pub(crate) struct TempDataDir(pub(crate) std::path::PathBuf);

    impl TempDataDir {
        pub(crate) fn enter() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("ryme-local-test-{pid}-{id}"));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp local test dir");
            super::TEST_DIR.with(|slot| {
                *slot.borrow_mut() = Some(path.clone());
            });
            Self(path)
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            super::TEST_DIR.with(|slot| {
                *slot.borrow_mut() = None;
            });
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_server_card_is_not_the_global_card_and_changes_with_the_server() {
        let guard = TempDataDir::enter();
        let home = [1u8; 32];
        let other = [2u8; 32];
        let first = super::card_for(&home);
        let second = super::card_for(&other);
        assert_ne!(first, 0);
        assert_ne!(second, 0);
        assert_ne!(first, second);
        assert_eq!(first, super::card_for(&home));
        assert_ne!(first, super::card());
        assert!(guard.0.join("card").exists());
    }

    #[test]
    fn an_older_audio_pref_uses_new_defaults_and_roundtrips() {
        let legacy = super::parse_audio("mic0\nspk0\nb\n1\n");
        assert_eq!(legacy.input, "mic0");
        assert_eq!(legacy.output, "spk0");
        assert_eq!(legacy.key, 'B');
        assert!(legacy.aec);
        assert_eq!(legacy.denoise_mode, 1);
        assert!(legacy.minimize_to_tray);

        // Existing v0.2.0 config with legacy `low_latency = 1` still loads cleanly
        // and preserves `minimize_to_tray = 0` on line 8.
        let v020 = super::parse_audio("mic0\nspk0\nV\n0\n1\n2\n1\n0\n");
        assert_eq!(v020.denoise_mode, 2);
        assert!(!v020.minimize_to_tray);

        let custom = super::AudioPref {
            input: "mic1".into(),
            output: "spk1".into(),
            key: 'g',
            aec: false,
            denoise_mode: 2,
            minimize_to_tray: false,
        };
        let parsed = super::parse_audio(&super::format_audio(&custom));
        assert_eq!(parsed.key, 'G');
        assert!(!parsed.aec);
        assert_eq!(parsed.denoise_mode, 2);
        assert!(!parsed.minimize_to_tray);
    }

    /// Write one file the way an older version left it.
    fn old_file(home: &TempDataDir, name: &str, text: &str) {
        std::fs::write(home.0.join(name), text).expect("write old file");
    }

    fn mode_at_start() -> u8 {
        let saved = super::load().expect("the session loads");
        super::denoise_mode(saved.denoise, super::load_audio().denoise_mode)
    }

    #[test]
    fn an_old_file_with_the_noise_switch_off_starts_with_suppression_off() {
        let home = TempDataDir::enter();
        // Before the three modes the audio file had four lines and no mode.
        old_file(&home, "audio", "mic0\nspk0\nB\n1\n");
        old_file(
            &home,
            "session",
            "v1\nMara\nryme://h:1/#ab\nLobby\n1\n0\n1\n0\n1\n",
        );
        assert_eq!(mode_at_start(), 0);
        // With the switch on, or from a file older than the switch, it stays on.
        old_file(&home, "session", "v1\nMara\nryme://h:1/#ab\nLobby\n1\n1\n");
        assert_eq!(mode_at_start(), 1);
        old_file(&home, "session", "v1\nMara\nryme://h:1/#ab\nLobby\n1\n");
        assert_eq!(mode_at_start(), 1);
        // A mode picked in 0.2 is kept, and so is Off.
        old_file(&home, "session", "v1\nMara\nryme://h:1/#ab\nLobby\n1\n1\n");
        old_file(&home, "audio", "mic0\nspk0\nV\n0\n1\n2\n0\n1\n");
        assert_eq!(mode_at_start(), 2);
        old_file(&home, "audio", "mic0\nspk0\nV\n0\n1\n0\n0\n1\n");
        assert_eq!(mode_at_start(), 0);
    }

    #[test]
    fn settings_from_0_2_keep_everything_through_a_load_and_a_save() {
        let home = TempDataDir::enter();
        let ticket = "ab".repeat(32);
        let server = [7u8; 32];
        let fp = "07".repeat(32);
        old_file(
            &home,
            "session",
            &format!("v1\nMara\nryme://h:1/#ab\nRanked\n1\n0\n1\n1\n1\n{ticket}\n"),
        );
        // Speakerphone on, echo cancellation off, strong, tray off.
        old_file(&home, "audio", "plughw:1,0\nplughw:2,0\nG\n1\n0\n2\n1\n0\n");
        old_file(
            &home,
            "levels",
            &format!("v1\n{fp} 00000000000000aa 1500 1\n"),
        );
        for _ in 0..2 {
            let saved = super::load().expect("the session loads");
            assert_eq!(saved.name, "Mara");
            assert_eq!(saved.invite, "ryme://h:1/#ab");
            assert_eq!(saved.channel, "Ranked");
            assert!(saved.resume && saved.muted && saved.deaf && saved.ptt);
            assert!(!saved.denoise);
            assert_eq!(saved.ticket, [0xab; 32]);
            let audio = super::load_audio();
            assert_eq!(audio.input, "plughw:1,0");
            assert_eq!(audio.output, "plughw:2,0");
            assert_eq!(audio.key, 'G');
            assert!(!audio.aec);
            assert_eq!(audio.denoise_mode, 2);
            assert!(!audio.minimize_to_tray);
            let levels = super::load_levels(&server);
            assert_eq!(levels[&0xaa].gain, 1.5);
            assert!(levels[&0xaa].quiet);
            // The second pass reads what this version wrote.
            super::store(&saved);
            super::store_audio(&audio);
            super::store_levels(&server, &levels);
        }
    }

    #[test]
    fn a_short_or_damaged_file_still_loads() {
        let saved = parse("v1\nMara\nryme://h:1/#ab\n").unwrap();
        assert_eq!(saved.name, "Mara");
        assert!(!saved.resume);
        assert!(saved.denoise);
        for text in ["", "\n", "mic0", "mic0\nspk0\n7\nx\ny\nz\n\n"] {
            let audio = super::parse_audio(text);
            assert_eq!(audio.key, 'V');
            assert!(audio.aec);
            assert_eq!(audio.denoise_mode, 1);
            assert!(audio.minimize_to_tray);
        }
        let home = TempDataDir::enter();
        old_file(&home, "switches", "v1\n1\n");
        let switches = super::load_switches().expect("the switches load");
        assert!(switches.muted);
        assert!(!switches.deaf && !switches.ptt);
        assert!(switches.denoise);
    }

    #[test]
    fn hmac_sha256_matches_the_known_answer() {
        let digest = super::hmac_sha256(b"key", b"The quick brown fox jumps over the lazy dog");
        assert_eq!(
            digest,
            [
                0xf7, 0xbc, 0x83, 0xf4, 0x30, 0x53, 0x84, 0x24, 0xb1, 0x32, 0x98, 0xe6, 0xaa, 0x6f,
                0xb1, 0x43, 0xef, 0x4d, 0x59, 0xa1, 0x49, 0x46, 0x17, 0x59, 0x97, 0x47, 0x9d, 0xbc,
                0x2d, 0x1a, 0x3c, 0xd8,
            ]
        );
    }
}
