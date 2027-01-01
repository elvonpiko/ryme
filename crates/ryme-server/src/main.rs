use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ryme_server::{Door, HealthHandle, Identity, Server};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_HEALTH_CONNECTIONS: usize = 8;

/// Resolve Tokio worker thread count from `RYME_WORKERS`, falling back to a
/// lean default tuned for small SBCs (e.g. Raspberry Pi Zero 2W).
pub(crate) fn worker_count(env: Option<&str>, cpus: usize) -> usize {
    if let Some(raw) = env {
        if let Ok(parsed) = raw.trim().parse::<usize>() {
            if parsed > 0 {
                return parsed.clamp(1, 64);
            }
        }
    }
    let cpus = cpus.max(1);
    if cpus <= 4 {
        cpus.clamp(1, 2)
    } else {
        cpus.min(4)
    }
}

fn main() -> anyhow::Result<()> {
    let data = PathBuf::from(std::env::var("RYME_DATA").unwrap_or_else(|_| "ryme-data".into()));
    let bind = std::env::var("RYME_BIND").unwrap_or_else(|_| "0.0.0.0:1542".to_string());
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let workers = worker_count(std::env::var("RYME_WORKERS").ok().as_deref(), cpus);
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--sign-sums") {
        let sums = args.get(1).cloned().ok_or_else(|| {
            anyhow::anyhow!("usage: ryme-server --sign-sums SHA256SUMS key.pkcs8")
        })?;
        let key_path = args.get(2).cloned().ok_or_else(|| {
            anyhow::anyhow!("usage: ryme-server --sign-sums SHA256SUMS key.pkcs8")
        })?;
        let key = std::fs::read(&key_path)?;
        let message = std::fs::read(&sums)?;
        let signature =
            ryme_server::sign_sums(&key, &message).map_err(|err| anyhow::anyhow!(err))?;
        let sig = format!("{sums}.sig");
        std::fs::write(&sig, hex_of(&signature))?;
        println!("{sig}");
        return Ok(());
    }
    if args.first().map(String::as_str) == Some("--stats") {
        if args.len() > 1 {
            return Err(anyhow::anyhow!("usage: ryme-server --stats"));
        }
        let live = ask_host(&data, "status").ok();
        println!("{}", format_stats_json(&bind, workers, live.as_deref()));
        return Ok(());
    }
    if let Some(line) = host_request(&args)? {
        let reply = ask_host(&data, &line)?;
        println!("{reply}");
        if reply.starts_with("error ") {
            std::process::exit(1);
        }
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_target(false)
        .with_max_level(tracing::Level::INFO)
        .init();
    let addr: SocketAddr = bind.parse()?;
    let health_bind = match std::env::var("RYME_HEALTH_BIND") {
        Ok(raw) if !raw.trim().is_empty() => Some(raw.trim().parse::<SocketAddr>()?),
        _ => None,
    };
    let rotate = args.iter().any(|arg| arg == "--new-invite");
    if rotate {
        if let Ok(reply) = ask_host(&data, "rotate") {
            println!("{reply}");
            if reply.starts_with("error ") {
                std::process::exit(1);
            }
            return Ok(());
        }
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;
    runtime.block_on(run_server(addr, data, rotate, workers, health_bind))
}

async fn run_server(
    addr: SocketAddr,
    data: PathBuf,
    rotate: bool,
    workers: usize,
    health_bind: Option<SocketAddr>,
) -> anyhow::Result<()> {
    let started = Instant::now();
    prepare_rooms(&data)?;
    let identity = Identity::load_or_create(&data)?;
    let door = if rotate {
        tracing::info!(
            "new invite, previous links no longer connect; the certificate is unchanged"
        );
        Door::rotate(&data)?
    } else {
        Door::load_or_create(&data)?
    };
    let host_addr = ryme_server::admin_addr(&data);
    let server = Server::bind_identity(addr, identity, door, Some(host_addr), Some(data.clone()))?;
    let rooms = channels_from(&data)?;
    if data.join("room-list").exists() && !rooms.is_empty() {
        server.replace_rooms(rooms);
    } else {
        for name in rooms {
            server.allow(&name);
        }
    }
    if let Some(health_addr) = health_bind {
        let listener = std::net::TcpListener::bind(health_addr)?;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let handle = server.health_handle();
        tokio::spawn(serve_health(listener, handle, workers, started));
    }
    let (host, port) = published(addr);
    let udp_port = server.port();
    let tcp_port = udp_port;
    let health_label = health_bind
        .map(|a| a.to_string())
        .unwrap_or_else(|| "disabled".to_string());
    tracing::info!(
        %addr,
        %host,
        port,
        udp_port,
        tcp_port,
        workers,
        protocol_version = ryme_proto::PROTOCOL_VERSION,
        rss_kb = ryme_server::rss_kb(),
        health_bind = %health_label,
        path = %data.display(),
        release = ryme_server::RELEASE,
        "listening on udp and tcp"
    );
    println!("{}", server.invite_on(&host, port));
    server.remember_public(&host, port);
    tokio::select! {
        _ = server.serve() => {}
        _ = told_to_stop() => {
            tracing::info!("stopping");
            server.close().await;
        }
    }
    Ok(())
}

/// Ctrl-C, or SIGTERM from systemd or docker. In a container this is process 1,
/// and the kernel ignores a SIGTERM there unless somebody listens for it.
async fn told_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => return,
                Ok(()) = tokio::signal::ctrl_c() => return,
            }
        }
    }
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn serve_health(
    listener: tokio::net::TcpListener,
    handle: HealthHandle,
    workers: usize,
    started: Instant,
) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_HEALTH_CONNECTIONS));
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            drop(sock);
            continue;
        };
        let handle = handle.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = sock.set_nodelay(true);
            let mut buf = [0u8; 1024];
            let mut len = 0usize;
            loop {
                let remaining = &mut buf[len..];
                if remaining.is_empty() {
                    break;
                }
                let read = tokio::time::timeout(Duration::from_secs(2), sock.read(remaining)).await;
                match read {
                    Ok(Ok(n)) if n > 0 => {
                        len += n;
                        if buf[..len].contains(&b'\n') {
                            break;
                        }
                    }
                    _ => return,
                }
            }
            let text = String::from_utf8_lossy(&buf[..len]);
            let request_line = text.lines().next().unwrap_or("");
            let body = handle.health_json(workers, started);
            let response = health_response(request_line, &body);
            let _ =
                tokio::time::timeout(Duration::from_secs(2), sock.write_all(response.as_bytes()))
                    .await;
        });
    }
}

fn health_response(request_line: &str, body: &str) -> String {
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("");
    if path == "/health" && (method == "GET" || method == "HEAD") {
        let payload = if method == "HEAD" { "" } else { body };
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            body.len()
        )
    } else {
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
    }
}

fn format_stats_json(bind: &str, workers: usize, live_status: Option<&str>) -> String {
    let (users, rooms, uptime_s) = live_status
        .and_then(parse_live_status)
        .unwrap_or((None, None, None));
    let mut out = format!(
        "{{\"release\":\"{}\",\"protocol_version\":{},\"workers\":{},\"rss_kb\":{},\"bind\":\"{}\"",
        ryme_server::RELEASE,
        ryme_proto::PROTOCOL_VERSION,
        workers,
        ryme_server::rss_kb(),
        json_escape(bind),
    );
    if let Some(users) = users {
        out.push_str(&format!(",\"users\":{users}"));
    }
    if let Some(rooms) = rooms {
        out.push_str(&format!(",\"rooms\":{rooms}"));
    }
    if let Some(uptime_s) = uptime_s {
        out.push_str(&format!(",\"uptime_s\":{uptime_s}"));
    }
    out.push('}');
    out
}

fn parse_live_status(reply: &str) -> Option<(Option<usize>, Option<usize>, Option<u64>)> {
    let first = reply.lines().next()?.trim();
    if !first.starts_with("ok ") {
        return None;
    }
    let mut users = None;
    let mut rooms = None;
    let mut uptime_s = None;
    for part in first.split_whitespace().skip(1) {
        if let Some(val) = part.strip_prefix("users=") {
            users = val.parse().ok();
        } else if let Some(val) = part.strip_prefix("people=") {
            if users.is_none() {
                users = val.parse().ok();
            }
        } else if let Some(val) = part.strip_prefix("rooms=") {
            rooms = val.parse().ok();
        } else if let Some(val) = part.strip_prefix("uptime_s=") {
            uptime_s = val.parse().ok();
        }
    }
    Some((users, rooms, uptime_s))
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// One host command from the process that has the data directory. The key
/// stays on this machine. `drop` ends a session. `ban` refuses that card
/// until `unban`. `lock` refuses new people; someone already in can reconnect.
fn host_request(args: &[String]) -> anyhow::Result<Option<String>> {
    if args.is_empty()
        || args
            .iter()
            .any(|arg| arg == "--new-invite" || arg == "--sign-sums" || arg == "--stats")
    {
        return Ok(None);
    }
    let mut rest = args.iter();
    let Some(arg) = rest.next() else {
        return Ok(None);
    };
    let line = if arg == "--drop" {
        let id = rest
            .next()
            .ok_or_else(|| anyhow::anyhow!("usage: ryme-server --drop ID"))?;
        format!("drop {id}")
    } else if let Some(id) = arg.strip_prefix("--drop=") {
        format!("drop {id}")
    } else if arg == "--lock" {
        "lock".into()
    } else if arg == "--unlock" {
        "unlock".into()
    } else if arg == "--ban" {
        let card = rest
            .next()
            .ok_or_else(|| anyhow::anyhow!("usage: ryme-server --ban CARD"))?;
        format!("ban {card}")
    } else if let Some(card) = arg.strip_prefix("--ban=") {
        format!("ban {card}")
    } else if arg == "--unban" {
        let card = rest
            .next()
            .ok_or_else(|| anyhow::anyhow!("usage: ryme-server --unban CARD"))?;
        format!("unban {card}")
    } else if let Some(card) = arg.strip_prefix("--unban=") {
        format!("unban {card}")
    } else if arg == "--rotate" {
        "rotate".into()
    } else if arg == "--status" {
        "status".into()
    } else {
        return Err(anyhow::anyhow!(
            "unknown argument {arg}. host commands are --drop, --lock, --unlock, --ban, --unban, --rotate, --status, --stats"
        ));
    };
    if rest.next().is_some() {
        return Err(anyhow::anyhow!("unexpected extra argument"));
    }
    Ok(Some(line))
}

fn ask_host(data: &Path, line: &str) -> anyhow::Result<String> {
    let bytes = std::fs::read(data.join("host.key"))?;
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("host key is unreadable"))?;
    let addr = ryme_server::admin_addr(data);
    let mut sock = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(2))?;
    sock.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
    use std::io::{Read, Write};
    sock.write_all(&key)?;
    sock.write_all(line.as_bytes())?;
    if !line.ends_with('\n') {
        sock.write_all(b"\n")?;
    }
    let mut reply = String::new();
    sock.read_to_string(&mut reply)?;
    let reply = reply.trim().to_string();
    if reply.is_empty() {
        return Err(anyhow::anyhow!("the server did not answer"));
    }
    Ok(reply)
}

fn hex_of(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// A data directory that has never held a certificate is a fresh server.
/// It starts with Room 1 and Room 2. The marker makes a later restart keep
/// that list instead of putting Lobby back.
fn prepare_rooms(dir: &Path) -> anyhow::Result<()> {
    if dir.join("cert.der").exists() || dir.join("channels").exists() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("channels"), "Room 1\nRoom 2\n")?;
    std::fs::write(dir.join("room-list"), "")?;
    Ok(())
}

/// One channel name per line in `<data>/channels`. Without `room-list`,
/// Lobby stays open and these names are extra rooms.
fn channels_from(dir: &Path) -> anyhow::Result<Vec<String>> {
    let Ok(text) = std::fs::read_to_string(dir.join("channels")) else {
        return Ok(Vec::new());
    };
    let mut rooms = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let name = ryme_proto::clean_label(line, ryme_proto::MAX_CHANNEL).map_err(|_| {
            anyhow::anyhow!("channels line {} is not a room name: {line}", number + 1)
        })?;
        rooms.push(name);
    }
    Ok(rooms)
}

/// `RYME_PUBLIC` is `host` or `host:port`. The host is what friends connect to.
/// An address with colons, such as `2001:db8::1`, is a host and keeps the bind port.
/// `[2001:db8::1]:41234` sets both.
fn published(bind: SocketAddr) -> (String, u16) {
    let Ok(raw) = std::env::var("RYME_PUBLIC") else {
        return (public_host(bind), bind.port());
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return (public_host(bind), bind.port());
    }
    if let Some(rest) = raw.strip_prefix('[') {
        if let Some((host, port)) = rest.split_once("]:") {
            if let Ok(port) = port.parse::<u16>() {
                if port != 0 && !host.is_empty() {
                    return (host.to_string(), port);
                }
            }
        }
    }
    if let Some((host, port)) = raw.rsplit_once(':') {
        if !host.is_empty() && !host.contains(':') {
            if let Ok(port) = port.parse::<u16>() {
                if port != 0 {
                    return (host.to_string(), port);
                }
            }
        }
    }
    (raw.to_string(), bind.port())
}

fn public_host(addr: SocketAddr) -> String {
    match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => "0.0.0.0".to_string(),
        IpAddr::V6(ip) if ip.is_unspecified() => "::".to_string(),
        ip => ip.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_count_respects_env_and_sbc_defaults() {
        assert_eq!(worker_count(None, 0), 1);
        assert_eq!(worker_count(None, 1), 1);
        assert_eq!(worker_count(None, 2), 2);
        assert_eq!(worker_count(None, 4), 2);
        assert_eq!(worker_count(None, 8), 4);
        assert_eq!(worker_count(Some("1"), 8), 1);
        assert_eq!(worker_count(Some(" 6 "), 2), 6);
        assert_eq!(worker_count(Some("128"), 4), 64);
        assert_eq!(worker_count(Some("0"), 8), 4);
        assert_eq!(worker_count(Some("-2"), 4), 2);
        assert_eq!(worker_count(Some("nope"), 4), 2);
    }

    #[test]
    fn stats_json_includes_core_fields_and_merges_live_status() {
        let offline = format_stats_json("0.0.0.0:1542", 2, None);
        assert!(
            offline.starts_with('{') && offline.ends_with('}'),
            "{offline}"
        );
        assert!(offline.contains(&format!("\"release\":\"{}\"", ryme_server::RELEASE)));
        assert!(offline.contains(&format!(
            "\"protocol_version\":{}",
            ryme_proto::PROTOCOL_VERSION
        )));
        assert!(offline.contains("\"workers\":2"));
        assert!(offline.contains("\"rss_kb\":"));
        assert!(offline.contains("\"bind\":\"0.0.0.0:1542\""));
        assert!(!offline.contains("\"users\":"));

        let live = format_stats_json(
            "[::]:1542",
            2,
            Some("ok release=0.1.51 people=3 users=3 locked=false rooms=2 protocol_version=2 rss_kb=4096 uptime_s=42\n1\tMara\tLobby"),
        );
        assert!(live.contains("\"users\":3"), "{live}");
        assert!(live.contains("\"rooms\":2"), "{live}");
        assert!(live.contains("\"uptime_s\":42"), "{live}");

        let legacy = format_stats_json(
            "127.0.0.1:1542",
            1,
            Some("ok release=0.1.51 people=5 locked=false rooms=1"),
        );
        assert!(legacy.contains("\"users\":5"), "{legacy}");
        assert!(legacy.contains("\"rooms\":1"), "{legacy}");
        assert!(!legacy.contains("\"uptime_s\":"), "{legacy}");

        let errored = format_stats_json("0.0.0.0:1542", 2, Some("error unknown command"));
        assert!(!errored.contains("\"users\":"));
    }

    #[test]
    fn health_response_serves_health_and_rejects_other_paths() {
        let body = "{\"ok\":true}";
        let ok = health_response("GET /health HTTP/1.1", body);
        assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(ok.contains("Content-Length: 11\r\n"));
        assert!(ok.ends_with(body));

        let head = health_response("HEAD /health?verbose=1 HTTP/1.1", body);
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Length: 11\r\n"));
        assert!(head.ends_with("\r\n\r\n"));

        let missing = health_response("GET /metrics HTTP/1.1", body);
        assert!(missing.starts_with("HTTP/1.1 404 Not Found\r\n"));
    }

    #[test]
    fn rss_kb_reports_memory_on_linux_and_zero_elsewhere() {
        #[cfg(target_os = "linux")]
        assert!(ryme_server::rss_kb() > 0);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(ryme_server::rss_kb(), 0);
    }

    #[test]
    fn a_missing_host_argument_is_rejected() {
        let err = host_request(&["--drop".into()]).unwrap_err();
        assert!(err.to_string().contains("usage"));
        assert!(host_request(&["--nope".into()]).is_err());
        assert_eq!(
            host_request(&["--lock".into()]).unwrap().as_deref(),
            Some("lock")
        );
        assert!(host_request(&["--new-invite".into()]).unwrap().is_none());
        assert!(host_request(&["--stats".into()]).unwrap().is_none());
        assert_eq!(
            host_request(&["--status".into()]).unwrap().as_deref(),
            Some("status")
        );
    }

    #[test]
    fn a_fresh_directory_starts_with_two_rooms() {
        let dir = std::env::temp_dir().join(format!("ryme-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        prepare_rooms(&dir).unwrap();
        assert_eq!(
            channels_from(&dir).unwrap(),
            vec!["Room 1".to_string(), "Room 2".to_string()]
        );
        assert!(dir.join("room-list").exists());
        std::fs::write(dir.join("cert.der"), b"kept").unwrap();
        std::fs::write(dir.join("channels"), "Night\n").unwrap();
        prepare_rooms(&dir).unwrap();
        assert_eq!(channels_from(&dir).unwrap(), vec!["Night".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_channels_file_lists_extra_rooms() {
        let dir = std::env::temp_dir().join(format!("ryme-channels-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("channels"), "# note\n\nRanked\n  Night  \n").unwrap();
        assert_eq!(
            channels_from(&dir).unwrap(),
            vec!["Ranked".to_string(), "Night".to_string()]
        );
        std::fs::write(dir.join("channels"), "Ranked\nBad\tRoom\n").unwrap();
        let err = channels_from(&dir).unwrap_err();
        assert!(err.to_string().contains("line 2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_public_address_replaces_the_bind_address() {
        let bind: SocketAddr = "0.0.0.0:1542".parse().unwrap();
        temp_env("RYME_PUBLIC", None);
        assert_eq!(published(bind), ("0.0.0.0".into(), 1542));
        temp_env("RYME_PUBLIC", Some("voice.example"));
        assert_eq!(published(bind), ("voice.example".into(), 1542));
        temp_env("RYME_PUBLIC", Some("voice.example:41234"));
        assert_eq!(published(bind), ("voice.example".into(), 41234));
        temp_env("RYME_PUBLIC", Some("[2001:db8::5]:9999"));
        assert_eq!(published(bind), ("2001:db8::5".into(), 9999));
        temp_env("RYME_PUBLIC", Some("2001:db8::5"));
        assert_eq!(published(bind), ("2001:db8::5".into(), 1542));
        temp_env("RYME_PUBLIC", None);
    }

    fn temp_env(key: &str, value: Option<&str>) {
        unsafe {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}
