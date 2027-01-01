use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use ryme_proto::{
    decode_tagged, encode_server, encode_tagged, stamp_speaker, take_client_frame, ClientFrame,
    ClientMsg, ProtoError, ServerMsg, TCP_CONTROL, TCP_VOICE,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::watch;

use crate::hub::{Hub, Step};
use crate::identity;
use crate::queue::{self, FairReceiver, FairSender};

/// Room history is up to 200 lines, sent when someone joins. The queue has to
/// hold that burst. A line that does not fit is dropped. Anything else that does
/// not fit ends the call, because the client would be wrong from then on.
const CONTROL_QUEUE: usize = 256;
/// Places that history leaves free for the frames that matter.
const CONTROL_SPARE: usize = 32;
const VOICE_PER_SPEAKER: usize = 8;
// One packet per speaker in a full room is too few when the writer is late.
// The age limit still drops anything older than 100 ms.
const VOICE_PER_LISTENER: usize = 256;
const MAX_CONNECTIONS: usize = 64;
/// Handshakes that have not finished yet. They must not take a seat.
const MAX_HANDSHAKES: usize = 64;
/// One address must not fill the server. A tunnel or a household NAT can still
/// hold a full room, with places left for people who reconnect or move to QUIC
/// before their old connection is closed.
const MAX_PER_IP_CONNECTIONS: usize = 48;
const MAX_PER_IP_HANDSHAKES: usize = 16;
const CONTROL_PER_SECOND: u32 = 30;
// A TCP read can deliver a backlog in one go. The outbound queue keeps the
// newest frames of that burst. This cap only stops a flood.
const VOICE_PER_SECOND: u32 = 500;
/// Host control is loopback only. A local flood must not spawn unbounded tasks.
const MAX_HOST_CONNECTIONS: usize = 8;
const ADMIT_WAIT: Duration = Duration::from_secs(5);
// A slow TCP write must not be cancelled. Two seconds was cutting a voice
// frame in half on a laggy link and the session then dropped and reconnected.
const WRITE_WAIT: Duration = Duration::from_secs(15);
/// A failed accept usually means there are no free sockets. Asking again at once
/// would only keep a core busy.
pub(crate) const ACCEPT_AGAIN: Duration = Duration::from_millis(50);

static OPEN: AtomicUsize = AtomicUsize::new(0);
static HANDSHAKES: AtomicUsize = AtomicUsize::new(0);
static PER_IP: LazyLock<Mutex<HashMap<IpAddr, (usize, usize)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct Pipes {
    control: Sender<ServerMsg>,
    voice: FairSender<Bytes>,
    close: Sender<()>,
}

#[derive(Clone)]
pub(crate) struct Recipient {
    pub(crate) id: u32,
    pub(crate) voice: FairSender<Bytes>,
}

/// Precomputed speaker -> recipient snapshot read on the voice hot path under a
/// shared `RwLock`, avoiding the global `Mutex<World>` on every datagram.
pub(crate) struct VoiceRoutes {
    table: std::sync::RwLock<HashMap<u32, Arc<[Recipient]>>>,
}

impl VoiceRoutes {
    fn new() -> Self {
        Self {
            table: std::sync::RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn targets(&self, from: u32) -> Option<Arc<[Recipient]>> {
        let table = self
            .table
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        table.get(&from).cloned()
    }

    fn replace(&self, next: HashMap<u32, Arc<[Recipient]>>) {
        let mut table = self
            .table
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        *table = next;
    }
}

pub(crate) struct World {
    hub: Hub,
    pipes: HashMap<u32, Pipes>,
    routes: Arc<VoiceRoutes>,
    data: Option<std::path::PathBuf>,
    published: Option<Published>,
    started: Instant,
}

struct Published {
    fingerprint: [u8; 32],
    host: String,
    port: u16,
}

impl World {
    fn new(pass: [u8; 32], data: Option<std::path::PathBuf>) -> Self {
        let mut hub = Hub::new(pass);
        if let Some(dir) = &data {
            if std::fs::read(dir.join("locked")).is_ok() {
                hub.set_locked(true);
            }
            if let Ok(text) = std::fs::read_to_string(dir.join("banned")) {
                for line in text.lines() {
                    if let Ok(card) = line.trim().parse::<u64>() {
                        hub.ban(card);
                    }
                }
            }
            if let Ok(text) = std::fs::read_to_string(dir.join("seats")) {
                let now = unix_now();
                for line in text.lines() {
                    if let Some((card, resume, prior, until)) = parse_seat(line) {
                        if until > now {
                            hub.restore_seat(card, resume, prior, Duration::from_secs(until - now));
                        }
                    }
                }
            }
        }
        let mut world = Self {
            hub,
            pipes: HashMap::new(),
            routes: Arc::new(VoiceRoutes::new()),
            data,
            published: None,
            started: Instant::now(),
        };
        world.store_seats();
        world
    }

    pub(crate) fn voice_routes(&self) -> Arc<VoiceRoutes> {
        Arc::clone(&self.routes)
    }

    pub(crate) fn stats(&self) -> (usize, usize, u64) {
        (
            self.hub.room_count(),
            self.hub.user_count(),
            self.started.elapsed().as_secs(),
        )
    }

    fn sync_voice_routes(&self) {
        let map = self.hub.voice_route_map();
        let mut next = HashMap::with_capacity(map.len());
        for (speaker, peer_ids) in map {
            let recipients: Arc<[Recipient]> = peer_ids
                .into_iter()
                .filter_map(|peer_id| {
                    self.pipes.get(&peer_id).map(|pipes| Recipient {
                        id: peer_id,
                        voice: pipes.voice.clone(),
                    })
                })
                .collect();
            if !recipients.is_empty() {
                next.insert(speaker, recipients);
            }
        }
        self.routes.replace(next);
    }

    fn handle(&mut self, user: Option<u32>, msg: ClientMsg, pipes: &Pipes) -> Option<u32> {
        let affects_routes = !matches!(
            msg,
            ClientMsg::Chat { .. } | ClientMsg::Ping { .. } | ClientMsg::Probe { .. }
        );
        let admitted = if user.is_none() {
            if let ClientMsg::Hello { name, card, .. } = &msg {
                Some((name.clone(), *card))
            } else {
                None
            }
        } else {
            None
        };
        let step = self.hub.handle(user, msg);
        if let (Some((name, card)), Some(id)) = (admitted, step.user_id) {
            tracing::info!(id, card = format!("{card:016x}"), %name, "admitted");
        }
        if let Some(old) = step.replace {
            if let Some(old_pipes) = self.pipes.remove(&old) {
                let _ = old_pipes.close.try_send(());
            }
        }
        if let Some(id) = step.user_id {
            if self.hub.has_user(id) {
                self.pipes.insert(id, pipes.clone());
            } else {
                self.pipes.remove(&id);
            }
        }
        if affects_routes {
            self.sync_voice_routes();
        }
        self.dispatch(&step, pipes);
        self.store_seats();
        step.user_id
    }

    fn confirm(&mut self, id: u32) {
        self.hub.confirm(id);
        self.store_seats();
    }

    fn allow(&mut self, name: &str) {
        self.hub.allow(name);
    }

    fn replace_rooms(&mut self, rooms: Vec<String>) {
        self.hub.replace_rooms(rooms);
        self.sync_voice_routes();
    }

    /// The old connection ends after its seat has moved. That hang-up must not
    /// drop the connection that took the seat.
    fn holds(&self, id: u32, pipes: &Pipes) -> bool {
        self.pipes
            .get(&id)
            .is_some_and(|held| held.close.same_channel(&pipes.close))
    }

    fn disconnect(&mut self, id: u32) {
        let notices = self.hub.disconnect(id);
        self.pipes.remove(&id);
        self.sync_voice_routes();
        for (peer, msg) in notices {
            if let Some(pipes) = self.pipes.get(&peer) {
                offer_control(pipes, msg);
            }
        }
        self.store_seats();
    }

    fn kick(&mut self, id: u32) {
        if let Some(pipes) = self.pipes.get(&id) {
            let _ = pipes.close.try_send(());
        }
        let notices = self.hub.forget(id);
        self.pipes.remove(&id);
        self.sync_voice_routes();
        for (peer, msg) in notices {
            if let Some(pipes) = self.pipes.get(&peer) {
                offer_control(pipes, msg);
            }
        }
        self.store_seats();
    }

    fn set_locked(&mut self, locked: bool) -> Result<(), String> {
        self.hub.set_locked(locked);
        let Some(dir) = &self.data else {
            return Ok(());
        };
        let path = dir.join("locked");
        if locked {
            std::fs::write(&path, b"1\n").map_err(|err| format!("could not save the lock: {err}"))
        } else if path.exists() {
            std::fs::remove_file(path).map_err(|err| format!("could not clear the lock: {err}"))
        } else {
            Ok(())
        }
    }

    fn ban_card(&mut self, card: u64, banned: bool) -> Result<(), String> {
        if banned {
            self.hub.ban(card);
            let ids: Vec<u32> = self
                .hub_cards()
                .into_iter()
                .filter(|(_, existing)| *existing == card)
                .map(|(id, _)| id)
                .collect();
            for id in ids {
                self.kick(id);
            }
        } else {
            self.hub.unban(card);
        }
        self.store_bans()?;
        self.store_seats();
        Ok(())
    }

    fn store_seats(&mut self) {
        let Some(dir) = &self.data else {
            return;
        };
        let mut lines = String::new();
        let now = unix_now();
        for (card, resume, prior, left) in self.hub.held_seats() {
            let until = now.saturating_add(left.as_secs().max(1));
            lines.push_str(&format!(
                "{card} {} {} {until}\n",
                hex32(&resume),
                prior.as_ref().map(hex32).unwrap_or_else(|| "-".into())
            ));
        }
        if let Err(err) = write_private(&dir.join("seats"), lines.as_bytes()) {
            tracing::warn!(%err, "could not save who may reconnect");
        }
    }

    fn hub_cards(&self) -> Vec<(u32, u64)> {
        self.hub.cards()
    }

    fn store_bans(&self) -> Result<(), String> {
        let Some(dir) = &self.data else {
            return Ok(());
        };
        let mut lines = String::new();
        for card in self.hub.banned_cards() {
            lines.push_str(&format!("{card}\n"));
        }
        std::fs::write(dir.join("banned"), lines)
            .map_err(|err| format!("could not save the ban list: {err}"))
    }

    fn dispatch(&self, step: &Step, self_pipes: &Pipes) {
        for msg in &step.to_self {
            offer_control(self_pipes, msg.clone());
        }
        for (peer, msg) in &step.to_others {
            if let Some(pipes) = self.pipes.get(peer) {
                offer_control(pipes, msg.clone());
            }
        }
    }
}

fn hex32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn parse32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in text.as_bytes().chunks(2).enumerate() {
        let hex = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(hex, 16).ok()?;
    }
    Some(out)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// Card, current ticket, earlier ticket, and the unix second the grant ends.
type SavedSeat = (u64, [u8; 32], Option<[u8; 32]>, u64);

fn parse_seat(line: &str) -> Option<SavedSeat> {
    let mut parts = line.split_whitespace();
    let card = parts.next()?.parse().ok()?;
    let resume = parse32(parts.next()?)?;
    let prior = match parts.next()? {
        "-" => None,
        text => Some(parse32(text)?),
    };
    let until = parts.next()?.parse().ok()?;
    if parts.next().is_some() || card == 0 || resume == [0; 32] {
        return None;
    }
    Some((card, resume, prior, until))
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_file_name({
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        name
    });
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    use std::io::Write;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn bump_ip(ip: IpAddr, handshake: bool, up: bool) -> bool {
    let mut map = PER_IP.lock().unwrap_or_else(|poison| poison.into_inner());
    let slot = map.entry(ip).or_insert((0, 0));
    let count = if handshake { &mut slot.1 } else { &mut slot.0 };
    if up {
        let cap = if handshake {
            MAX_PER_IP_HANDSHAKES
        } else {
            MAX_PER_IP_CONNECTIONS
        };
        if *count >= cap {
            return false;
        }
        *count += 1;
        true
    } else {
        *count = count.saturating_sub(1);
        if slot.0 == 0 && slot.1 == 0 {
            map.remove(&ip);
        }
        true
    }
}

/// Take a connection slot. False when the server is already full.
pub(crate) fn claim_connection(ip: IpAddr) -> bool {
    let open = OPEN.fetch_add(1, Ordering::Relaxed);
    if open >= MAX_CONNECTIONS {
        OPEN.fetch_sub(1, Ordering::Relaxed);
        return false;
    }
    if !bump_ip(ip, false, true) {
        OPEN.fetch_sub(1, Ordering::Relaxed);
        return false;
    }
    true
}

pub(crate) fn release_connection(ip: IpAddr) {
    OPEN.fetch_sub(1, Ordering::Relaxed);
    let _ = bump_ip(ip, false, false);
}

/// A TCP handshake that has not finished. False when too many are already open.
pub(crate) fn claim_handshake(ip: IpAddr) -> bool {
    let open = HANDSHAKES.fetch_add(1, Ordering::Relaxed);
    if open >= MAX_HANDSHAKES {
        HANDSHAKES.fetch_sub(1, Ordering::Relaxed);
        return false;
    }
    if !bump_ip(ip, true, true) {
        HANDSHAKES.fetch_sub(1, Ordering::Relaxed);
        return false;
    }
    true
}

pub(crate) fn release_handshake(ip: IpAddr) {
    HANDSHAKES.fetch_sub(1, Ordering::Relaxed);
    let _ = bump_ip(ip, true, false);
}

/// Holds a handshake slot until this is dropped, including when the task panics.
pub(crate) struct HandshakeSeat {
    ip: IpAddr,
}

impl HandshakeSeat {
    pub(crate) fn hold(ip: IpAddr) -> Self {
        Self { ip }
    }
}

impl Drop for HandshakeSeat {
    fn drop(&mut self) {
        release_handshake(self.ip);
    }
}

/// Holds a connection seat until this is dropped, including when the task panics.
pub(crate) struct ConnectionSeat {
    ip: IpAddr,
}

impl ConnectionSeat {
    pub(crate) fn hold(ip: IpAddr) -> Self {
        Self { ip }
    }
}

impl Drop for ConnectionSeat {
    fn drop(&mut self) {
        release_connection(self.ip);
    }
}

#[derive(Debug)]
enum FrameAction {
    Continue,
    Close,
    FlushAndClose,
}

pub async fn run(conn: quinn::Connection, world: Arc<Mutex<World>>) {
    let peer = conn.remote_address();
    tracing::info!(%peer, "connected");
    let (fail_tx, mut fail_rx) = watch::channel(false);
    let admitted = tokio::time::Instant::now() + ADMIT_WAIT;
    let accepted = tokio::time::timeout(ADMIT_WAIT, conn.accept_bi()).await;
    let Ok(Ok((send, mut recv))) = accepted else {
        tracing::info!(%peer, "disconnected");
        conn.close(quinn::VarInt::from_u32(0), b"bye");
        return;
    };

    let (control_tx, control_rx) = tokio::sync::mpsc::channel(CONTROL_QUEUE);
    let (voice_tx, voice_rx) =
        queue::fair(VOICE_PER_SPEAKER, VOICE_PER_LISTENER, queue::VOICE_MAX_AGE);
    let (close_tx, mut close_rx) = tokio::sync::mpsc::channel(1);
    let pipes = Pipes {
        control: control_tx,
        voice: voice_tx,
        close: close_tx,
    };
    let mut control_task = tokio::spawn(write_control(send, control_rx, fail_tx.clone()));
    let voice_task = tokio::spawn(write_datagrams(conn.clone(), voice_rx, fail_tx));
    let routes = world.lock().expect("hub").voice_routes();

    let mut user_id = None;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let mut pace = Pace::new();
    let mut flush_control = false;
    loop {
        if user_id.is_none() && tokio::time::Instant::now() >= admitted {
            break;
        }
        tokio::select! {
            _ = fail_rx.changed() => break,
            _ = close_rx.recv() => break,
            _ = tokio::time::sleep_until(admitted), if user_id.is_none() => break,
            read = recv.read(&mut tmp) => {
                match read {
                    Ok(Some(n)) if n > 0 => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.len() > ryme_proto::MAX_FRAME + 4 {
                            break;
                        }
                        match drain_frames(&mut buf, &world, &mut user_id, &pipes, &mut pace, None)
                        {
                            Ok(FrameAction::Continue) => {}
                            Ok(FrameAction::FlushAndClose) | Err(ProtoError::Version) => {
                                flush_control = true;
                                break;
                            }
                            Ok(FrameAction::Close) | Err(_) => break,
                        }
                    }
                    _ => break,
                }
            }
            datagram = conn.read_datagram() => {
                match datagram {
                    Ok(packet) => {
                        if user_id.is_none() && ryme_proto::decode_probe(&packet).is_some() {
                            if pace.allow(true) {
                                let _ = conn.send_datagram(packet);
                            }
                            continue;
                        }
                        // A burst over the cap is discarded. Hanging up here is
                        // what made a live microphone reconnect every few seconds.
                        if !pace.allow(true) {
                            continue;
                        }
                        let Some(id) = user_id else { continue };
                        deliver_voice(&routes, id, packet);
                    }
                    Err(_) => break,
                }
            }
        }
    }

    if let Some(id) = user_id {
        let mut world = world.lock().expect("hub");
        if world.holds(id, &pipes) {
            world.disconnect(id);
        }
    }
    drop(pipes);
    if flush_control {
        if tokio::time::timeout(Duration::from_millis(400), &mut control_task)
            .await
            .is_err()
        {
            control_task.abort();
        }
        // Give the peer a moment to receive the finished control stream
        // (version Reject or logout Left) before APPLICATION_CLOSE tears down QUIC.
        tokio::select! {
            _ = conn.closed() => {}
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    } else {
        control_task.abort();
    }
    voice_task.abort();
    conn.close(quinn::VarInt::from_u32(0), b"bye");
    tracing::info!(%peer, "disconnected");
}

fn drain_frames(
    buf: &mut Vec<u8>,
    world: &Arc<Mutex<World>>,
    user_id: &mut Option<u32>,
    pipes: &Pipes,
    pace: &mut Pace,
    pong: Option<&watch::Sender<Option<u64>>>,
) -> Result<FrameAction, ProtoError> {
    // A join sent together with the hello says nothing about the welcome.
    let welcomed = *user_id;
    loop {
        match take_client_frame(buf) {
            Err(ProtoError::Version) => {
                let _ = pipes.control.try_send(ServerMsg::Reject {
                    reason: format!(
                        "incompatible protocol version (server speaks protocol v{})",
                        ryme_proto::PROTOCOL_VERSION
                    ),
                });
                return Err(ProtoError::Version);
            }
            Err(err) => return Err(err),
            Ok(None) => return Ok(FrameAction::Continue),
            Ok(Some((ClientFrame::Refused, n))) => {
                buf.drain(..n);
                // A bad line is a no. It is not a reason to drop the call.
                let _ = pipes.control.try_send(ServerMsg::Reject {
                    reason: "message was not sent".into(),
                });
                continue;
            }
            Ok(Some((ClientFrame::Message(msg), n))) => {
                buf.drain(..n);
                if let ClientMsg::Ping { token } = msg {
                    // The TCP writer sends this ahead of voice. A full control
                    // queue must not be the only way a ping is answered.
                    if let Some(pong) = pong {
                        let _ = pong.send(Some(token));
                    } else {
                        let _ = pipes.control.try_send(ServerMsg::Pong { token });
                    }
                    // A ping keeps the saved seat fresh. It does not prove the
                    // welcome arrived, so the earlier ticket stays good.
                    if user_id.is_some() {
                        world.lock().expect("hub").store_seats();
                    }
                    continue;
                }
                if let ClientMsg::Probe { pass, nonce } = msg {
                    // A probe must not take the seat. The live call stays up
                    // until a datagram echo has proved this path.
                    if !pace.allow(false) {
                        return Ok(FrameAction::Close);
                    }
                    let ack = world.lock().expect("hub").hub.admits(&pass);
                    let reply = if ack {
                        ServerMsg::ProbeAck { nonce }
                    } else {
                        ServerMsg::Reject {
                            reason: "invite was retired".into(),
                        }
                    };
                    let _ = pipes.control.try_send(reply);
                    continue;
                }
                if !pace.allow(false) {
                    return Ok(FrameAction::Close);
                }
                let is_logout = matches!(msg, ClientMsg::Logout);
                let mut world = world.lock().expect("hub");
                if let Some(id) = welcomed {
                    world.confirm(id);
                }
                if let Some(id) = world.handle(*user_id, msg, pipes) {
                    *user_id = Some(id);
                }
                if is_logout {
                    // World::handle called hub.forget(id), removed pipes, and queued
                    // ServerMsg::Left. Clear user_id so teardown does not run disconnect.
                    *user_id = None;
                    return Ok(FrameAction::FlushAndClose);
                }
            }
        }
    }
}

async fn write_control(
    mut send: quinn::SendStream,
    mut control_rx: Receiver<ServerMsg>,
    fail: watch::Sender<bool>,
) {
    loop {
        let Some(msg) = control_rx.recv().await else {
            break;
        };
        let Ok(frame) = encode_server(&msg) else {
            let _ = fail.send(true);
            break;
        };
        let wrote = tokio::time::timeout(WRITE_WAIT, send.write_all(&frame)).await;
        if !matches!(wrote, Ok(Ok(()))) {
            let _ = fail.send(true);
            break;
        }
    }
    let _ = send.finish();
}

async fn write_datagrams(
    conn: quinn::Connection,
    mut voice_rx: FairReceiver<Bytes>,
    fail: watch::Sender<bool>,
) {
    loop {
        let Some((_speaker, packet)) = voice_rx.recv().await else {
            break;
        };
        if conn.send_datagram(packet).is_err() {
            // A full datagram buffer drops this packet. Closing here would
            // end the call. A dead connection is the case that stops the writer.
            if conn.close_reason().is_some() {
                let _ = fail.send(true);
                break;
            }
        }
    }
}

fn deliver_voice(routes: &VoiceRoutes, from: u32, packet: Bytes) {
    if !ryme_proto::voice_ok(&packet) {
        return;
    }
    let Some(targets) = routes.targets(from) else {
        return;
    };
    if targets.is_empty() {
        return;
    }
    let mut mut_buf = match packet.try_into_mut() {
        Ok(buf) => buf,
        Err(shared) => bytes::BytesMut::from(&shared[..]),
    };
    if stamp_speaker(&mut mut_buf, from).is_err() {
        return;
    }
    let stamped = mut_buf.freeze();
    for recipient in targets.iter() {
        debug_assert_ne!(recipient.id, from);
        recipient.voice.offer(from, stamped.clone());
    }
}

#[cfg(test)]
fn offer_voice(voice: &FairSender<Bytes>, packet: Bytes) {
    let Some(speaker) = packet.get(1..5) else {
        return;
    };
    let Ok(speaker) = speaker.try_into() else {
        return;
    };
    voice.offer(u32::from_le_bytes(speaker), packet);
}

pub(crate) async fn run_tcp<S>(peer: SocketAddr, stream: S, world: Arc<Mutex<World>>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tracing::info!(%peer, transport = "tcp", "connected");
    let (fail_tx, mut fail_rx) = watch::channel(false);
    let (mut read, write) = tokio::io::split(stream);
    let (control_tx, control_rx) = tokio::sync::mpsc::channel(CONTROL_QUEUE);
    let (voice_tx, voice_rx) =
        queue::fair(VOICE_PER_SPEAKER, VOICE_PER_LISTENER, queue::VOICE_MAX_AGE);
    let (close_tx, mut close_rx) = tokio::sync::mpsc::channel(1);
    let pipes = Pipes {
        control: control_tx,
        voice: voice_tx,
        close: close_tx,
    };
    let (pong_tx, pong_rx) = watch::channel(None::<u64>);
    let mut writer = tokio::spawn(write_tcp(write, control_rx, voice_rx, fail_tx, pong_rx));
    let routes = world.lock().expect("hub").voice_routes();

    let admitted = tokio::time::Instant::now() + ADMIT_WAIT;
    let mut user_id = None;
    let mut buf = bytes::BytesMut::new();
    let mut tmp = [0u8; 2048];
    let mut pace = Pace::new();
    let mut flush_control = false;
    loop {
        if user_id.is_none() && tokio::time::Instant::now() >= admitted {
            break;
        }
        tokio::select! {
            _ = fail_rx.changed() => break,
            _ = close_rx.recv() => break,
            _ = tokio::time::sleep_until(admitted), if user_id.is_none() => break,
            // A client pings every second. One that has gone quiet, as a laptop
            // that slept, would otherwise stay in the room.
            read = tokio::time::timeout(WRITE_WAIT, read_some(&mut read, &mut tmp)) => {
                let Ok(read) = read else { break };
                match read {
                    Ok(n) if n > 0 => {
                        buf.extend_from_slice(&tmp[..n]);
                        match drain_tcp(
                            &mut buf,
                            &world,
                            &routes,
                            &mut user_id,
                            &pipes,
                            &mut pace,
                            &pong_tx,
                        ) {
                            Ok(FrameAction::Continue) => {}
                            Ok(FrameAction::FlushAndClose) | Err(ProtoError::Version) => {
                                flush_control = true;
                                break;
                            }
                            Ok(FrameAction::Close) | Err(_) => break,
                        }
                    }
                    _ => break,
                }
            }
        }
    }

    if let Some(id) = user_id {
        let mut world = world.lock().expect("hub");
        if world.holds(id, &pipes) {
            world.disconnect(id);
        }
    }
    drop(pipes);
    if flush_control {
        if tokio::time::timeout(Duration::from_millis(400), &mut writer)
            .await
            .is_err()
        {
            writer.abort();
        }
    } else {
        writer.abort();
    }
    tracing::info!(%peer, transport = "tcp", "disconnected");
}

fn drain_tcp(
    buf: &mut bytes::BytesMut,
    world: &Arc<Mutex<World>>,
    routes: &VoiceRoutes,
    user_id: &mut Option<u32>,
    pipes: &Pipes,
    pace: &mut Pace,
    pong: &watch::Sender<Option<u64>>,
) -> Result<FrameAction, ProtoError> {
    use bytes::Buf;
    loop {
        let (tag, consumed) = match decode_tagged(buf) {
            Ok(Some((tag, _payload, n))) => (tag, n),
            Ok(None) => return Ok(FrameAction::Continue),
            Err(_) => return Ok(FrameAction::Close),
        };
        let mut frame = if consumed == buf.len() {
            std::mem::take(buf)
        } else {
            buf.split_to(consumed)
        };
        frame.advance(3);
        match tag {
            TCP_CONTROL => {
                let mut body = frame.to_vec();
                match drain_frames(&mut body, world, user_id, pipes, pace, Some(pong)) {
                    Ok(FrameAction::Continue) if body.is_empty() => {}
                    Ok(FrameAction::FlushAndClose) => return Ok(FrameAction::FlushAndClose),
                    Ok(_) => return Ok(FrameAction::Close),
                    Err(err) => return Err(err),
                }
            }
            TCP_VOICE => {
                if !pace.allow(true) {
                    continue;
                }
                let Some(id) = *user_id else { continue };
                deliver_voice(routes, id, frame.freeze());
            }
            _ => return Ok(FrameAction::Close),
        }
    }
}

async fn read_some<R>(read: &mut R, tmp: &mut [u8]) -> std::io::Result<usize>
where
    R: AsyncRead + Unpin,
{
    read.read(tmp).await
}

async fn write_tcp<W>(
    mut write: W,
    mut control_rx: Receiver<ServerMsg>,
    mut voice_rx: FairReceiver<Bytes>,
    fail: watch::Sender<bool>,
    mut pong_rx: watch::Receiver<Option<u64>>,
) where
    W: AsyncWrite + Unpin,
{
    loop {
        tokio::select! {
            biased;
            changed = pong_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let Some(token) = *pong_rx.borrow_and_update() else {
                    continue;
                };
                let Ok(frame) = encode_server(&ServerMsg::Pong { token }) else {
                    let _ = fail.send(true);
                    break;
                };
                if !write_tagged(&mut write, TCP_CONTROL, &frame).await {
                    let _ = fail.send(true);
                    break;
                }
            }
            msg = control_rx.recv() => {
                let Some(msg) = msg else { break };
                let Ok(frame) = encode_server(&msg) else {
                    let _ = fail.send(true);
                    break;
                };
                if !write_tagged(&mut write, TCP_CONTROL, &frame).await {
                    let _ = fail.send(true);
                    break;
                }
            }
            packet = voice_rx.recv() => {
                let Some((_speaker, packet)) = packet else { break };
                // The queue already dropped frames that waited too long.
                // A write that does not finish is a stuck writer. Closing is
                // the only safe step: another frame on a partial tag would
                // corrupt the byte stream.
                let started = tokio::time::Instant::now();
                let wrote = tokio::time::timeout(WRITE_WAIT, write_frame(&mut write, TCP_VOICE, &packet)).await;
                if started.elapsed() > Duration::from_millis(200) {
                    tracing::info!(
                        ms = started.elapsed().as_millis() as u64,
                        "voice write"
                    );
                }
                if !matches!(wrote, Ok(Ok(()))) {
                    tracing::info!("voice writer stalled, closing the connection");
                    let _ = fail.send(true);
                    break;
                }
            }
        }
    }
}

async fn write_frame<W>(write: &mut W, tag: u8, payload: &[u8]) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let frame = encode_tagged(tag, payload)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "frame"))?;
    write.write_all(&frame).await?;
    write.flush().await
}

async fn write_tagged<W>(write: &mut W, tag: u8, payload: &[u8]) -> bool
where
    W: AsyncWrite + Unpin,
{
    let wrote = tokio::time::timeout(WRITE_WAIT, write_frame(write, tag, payload)).await;
    matches!(wrote, Ok(Ok(())))
}

fn offer_control(pipes: &Pipes, msg: ServerMsg) {
    if matches!(msg, ServerMsg::Past { .. }) && pipes.control.capacity() <= CONTROL_SPARE {
        return;
    }
    if pipes.control.try_send(msg).is_err() {
        let _ = pipes.close.try_send(());
    }
}

struct Pace {
    window: Instant,
    control: u32,
    voice: u32,
}

impl Pace {
    fn new() -> Self {
        Self {
            window: Instant::now(),
            control: 0,
            voice: 0,
        }
    }

    fn allow(&mut self, voice: bool) -> bool {
        if self.window.elapsed() >= Duration::from_secs(1) {
            self.window = Instant::now();
            self.control = 0;
            self.voice = 0;
        }
        if voice {
            self.voice += 1;
            self.voice <= VOICE_PER_SECOND
        } else {
            self.control += 1;
            self.control <= CONTROL_PER_SECOND
        }
    }
}

pub(crate) fn world(pass: [u8; 32], data: Option<std::path::PathBuf>) -> Arc<Mutex<World>> {
    Arc::new(Mutex::new(World::new(pass, data)))
}

pub(crate) fn allow(world: &Mutex<World>, name: &str) {
    world.lock().expect("hub").allow(name);
}

pub(crate) fn replace_rooms(world: &Mutex<World>, rooms: Vec<String>) {
    world.lock().expect("hub").replace_rooms(rooms);
}

pub(crate) fn stats(world: &Mutex<World>) -> (usize, usize, u64) {
    world.lock().expect("hub").stats()
}

pub(crate) fn note_published(world: &Mutex<World>, fingerprint: [u8; 32], host: String, port: u16) {
    world.lock().expect("hub").published = Some(Published {
        fingerprint,
        host,
        port,
    });
}

/// Loopback port for this data directory. Two servers on one machine do not
/// share a control socket.
pub fn admin_addr(data: &std::path::Path) -> SocketAddr {
    let text = data.to_string_lossy();
    let mut hash = 2166136261u32;
    for byte in text.bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(16777619);
    }
    let port = 20000 + (hash % 20000) as u16;
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn apply_host(text: &str, world: &Mutex<World>) -> String {
    let text = text.trim();
    let mut hub = world.lock().expect("hub");
    let result = if let Some(raw) = text.strip_prefix("drop ") {
        match raw.parse::<u32>() {
            Ok(id) if hub.hub.has_user(id) => {
                hub.kick(id);
                Ok("ok".to_string())
            }
            Ok(_) => Err("no such session".to_string()),
            Err(_) => Err("usage: drop <id>".to_string()),
        }
    } else if text == "lock" {
        hub.set_locked(true).map(|()| "ok".to_string())
    } else if text == "unlock" {
        hub.set_locked(false).map(|()| "ok".to_string())
    } else if let Some(raw) = text.strip_prefix("ban ") {
        match parse_card(raw) {
            Some(card) => hub.ban_card(card, true).map(|()| "ok".to_string()),
            None => Err("usage: ban <card>".to_string()),
        }
    } else if let Some(raw) = text.strip_prefix("unban ") {
        match parse_card(raw) {
            Some(card) => hub.ban_card(card, false).map(|()| "ok".to_string()),
            None => Err("usage: unban <card>".to_string()),
        }
    } else if text == "rotate" {
        rotate_invite(&mut hub)
    } else if text == "status" {
        let rows = hub.hub.roster();
        let mut lines = vec![format!(
            "ok release={} people={} users={} locked={} rooms={} protocol_version={} rss_kb={} uptime_s={}",
            crate::RELEASE,
            rows.len(),
            rows.len(),
            hub.hub.is_locked(),
            hub.hub.room_count(),
            ryme_proto::PROTOCOL_VERSION,
            crate::rss_kb(),
            hub.started.elapsed().as_secs(),
        )];
        for (id, name, room) in rows {
            lines.push(format!("{id}\t{name}\t{room}"));
        }
        Ok(lines.join("\n"))
    } else {
        Err("unknown command".to_string())
    };
    match result {
        Ok(line) => line,
        Err(reason) => format!("error {reason}"),
    }
}

fn rotate_invite(world: &mut World) -> Result<String, String> {
    let Some(dir) = world.data.clone() else {
        return Err("this server has no data directory".into());
    };
    let door = identity::Door::rotate(&dir).map_err(|err| err.to_string())?;
    world.hub.set_pass(door.pass);
    let invite = world
        .published
        .as_ref()
        .map(|place| identity::invite_url(&place.host, place.port, &place.fingerprint, &door.pass))
        .unwrap_or_default();
    tracing::info!("invite rotated");
    Ok(if invite.is_empty() {
        "ok".to_string()
    } else {
        format!("ok {invite}")
    })
}

/// A card from the server log. Sixteen hex digits, or a decimal number.
fn parse_card(text: &str) -> Option<u64> {
    let text = text.trim();
    let card = if let Some(hex) = text.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).ok()?
    } else if text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        u64::from_str_radix(text, 16).ok()?
    } else {
        text.parse().ok()?
    };
    (card != 0).then_some(card)
}

/// Local control socket. The first 32 bytes are the host key. Then one line:
/// `drop <id>`, `lock`, `unlock`, `ban <card>`, or `unban <card>`.
/// Anything else is ignored. The host key never leaves this machine.
/// Extra connections past the cap are closed, not queued.
pub(crate) async fn listen_host(addr: SocketAddr, key: [u8; 32], world: Arc<Mutex<World>>) {
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(_) => {
            tracing::info!(%addr, "host control not listening");
            return;
        }
    };
    tracing::info!(%addr, "host control listening");
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_HOST_CONNECTIONS));
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            tokio::time::sleep(ACCEPT_AGAIN).await;
            continue;
        };
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            tracing::info!("host control refused, too many connections");
            drop(sock);
            continue;
        };
        let world = Arc::clone(&world);
        tokio::spawn(async move {
            let _permit = permit;
            let _ = sock.set_nodelay(true);
            let mut got = [0u8; 32];
            let read =
                tokio::time::timeout(Duration::from_secs(2), read_exact(&mut sock, &mut got));
            if !matches!(read.await, Ok(Ok(()))) || !identity::same(&got, &key) {
                return;
            }
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            while line.len() < 64 {
                let read =
                    tokio::time::timeout(Duration::from_secs(2), read_exact(&mut sock, &mut byte));
                if !matches!(read.await, Ok(Ok(()))) {
                    return;
                }
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
            }
            let Ok(text) = std::str::from_utf8(&line) else {
                return;
            };
            let reply = apply_host(text, &world);
            let mut bytes = reply.into_bytes();
            bytes.push(b'\n');
            let _ = tokio::time::timeout(Duration::from_secs(2), sock.write_all(&bytes)).await;
        });
    }
}

async fn read_exact(sock: &mut tokio::net::TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    sock.read_exact(buf).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_command_reports_success_or_the_reason() {
        let world = world([7; 32], None);
        assert_eq!(apply_host("nope", &world), "error unknown command");
        assert_eq!(apply_host("drop 4", &world), "error no such session");
        assert_eq!(apply_host("drop x", &world), "error usage: drop <id>");
        assert_eq!(apply_host("lock", &world), "ok");
        assert_eq!(apply_host("unlock", &world), "ok");
        assert_eq!(apply_host("ban nope", &world), "error usage: ban <card>");
        let status = apply_host("status", &world);
        assert!(status.starts_with("ok release="), "{status}");
        assert!(status.contains("people=0"));
        assert!(status.contains("users=0"));
        assert!(status.contains("rooms=1"));
        assert!(status.contains(&format!(
            "protocol_version={}",
            ryme_proto::PROTOCOL_VERSION
        )));
        assert!(status.contains("rss_kb="));
        assert!(status.contains("uptime_s="));
        assert!(status.contains("locked=false"));
        assert!(!status.contains("ticket"));
    }

    struct TestSeat {
        pipes: Pipes,
        _control_rx: Receiver<ServerMsg>,
        voice_rx: FairReceiver<Bytes>,
        close_rx: Receiver<()>,
    }

    fn test_seat() -> TestSeat {
        let (control, control_rx) = tokio::sync::mpsc::channel(8);
        let (voice, voice_rx) = queue::fair(4, 16, queue::VOICE_MAX_AGE);
        let (close, close_rx) = tokio::sync::mpsc::channel(1);
        TestSeat {
            pipes: Pipes {
                control,
                voice,
                close,
            },
            _control_rx: control_rx,
            voice_rx,
            close_rx,
        }
    }

    fn valid_voice(claimed_speaker: u32, seq: u32) -> Bytes {
        Bytes::from(
            ryme_proto::encode_voice(&ryme_proto::VoicePacket {
                speaker: claimed_speaker,
                seq,
                timestamp: seq * 960,
                flags: 0,
                payload: vec![seq as u8, 2, 3],
            })
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn voice_routes_stay_consistent_across_lifecycle_and_rooms() {
        let world = world([7; 32], None);
        let routes = world.lock().expect("hub").voice_routes();
        world.lock().expect("hub").allow("Ranked");

        let mut mara_seat = test_seat();
        let mut jonas_seat = test_seat();
        let mut kit_seat = test_seat();

        let mara = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Mara".into(),
                    card: 1,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &mara_seat.pipes,
            )
            .unwrap();
        let mara_resume = match mara_seat._control_rx.try_recv().unwrap() {
            ServerMsg::Welcome { resume, .. } => resume,
            other => panic!("expected welcome, got {other:?}"),
        };
        let jonas = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Jonas".into(),
                    card: 2,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &jonas_seat.pipes,
            )
            .unwrap();
        let kit = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Kit".into(),
                    card: 3,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &kit_seat.pipes,
            )
            .unwrap();

        assert!(routes.targets(mara).is_none());
        world.lock().expect("hub").handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
            &mara_seat.pipes,
        );
        // Alone in room: omitted so hot path drops immediately.
        assert!(routes.targets(mara).is_none());

        world.lock().expect("hub").handle(
            Some(jonas),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
            &jonas_seat.pipes,
        );
        world.lock().expect("hub").handle(
            Some(kit),
            ClientMsg::Join {
                channel: "Ranked".into(),
            },
            &kit_seat.pipes,
        );
        let mara_targets = routes.targets(mara).unwrap();
        assert_eq!(mara_targets.len(), 1);
        assert_eq!(mara_targets[0].id, jonas);
        assert!(routes.targets(kit).is_none());

        // Forwarded packet stamps real speaker and skips other rooms.
        deliver_voice(&routes, mara, valid_voice(999, 1));
        let (speaker, got) = jonas_seat.voice_rx.recv().await.unwrap();
        assert_eq!(speaker, mara);
        assert_eq!(ryme_proto::decode_voice(&got).unwrap().speaker, mara);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), kit_seat.voice_rx.recv())
                .await
                .is_err()
        );

        // Invalid packet drops before routing.
        deliver_voice(&routes, mara, Bytes::from_static(&[0, 1, 2]));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), jonas_seat.voice_rx.recv())
                .await
                .is_err()
        );

        // Mute removes speaker entry; unmute restores it.
        world.lock().expect("hub").handle(
            Some(mara),
            ClientMsg::Mute { muted: true },
            &mara_seat.pipes,
        );
        assert!(routes.targets(mara).is_none());
        deliver_voice(&routes, mara, valid_voice(mara, 2));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), jonas_seat.voice_rx.recv())
                .await
                .is_err()
        );
        world.lock().expect("hub").handle(
            Some(mara),
            ClientMsg::Mute { muted: false },
            &mara_seat.pipes,
        );
        assert!(routes.targets(mara).is_some());

        // Deafen removes listener from peers' targets; deafened user can still talk.
        world.lock().expect("hub").handle(
            Some(jonas),
            ClientMsg::Deafen { deafened: true },
            &jonas_seat.pipes,
        );
        assert!(routes.targets(mara).is_none());
        assert_eq!(routes.targets(jonas).unwrap()[0].id, mara);
        world.lock().expect("hub").handle(
            Some(jonas),
            ClientMsg::Deafen { deafened: false },
            &jonas_seat.pipes,
        );
        assert_eq!(routes.targets(mara).unwrap()[0].id, jonas);

        // Leave clears routes for the room.
        world
            .lock()
            .expect("hub")
            .handle(Some(mara), ClientMsg::Leave, &mara_seat.pipes);
        assert!(routes.targets(mara).is_none());
        assert!(routes.targets(jonas).is_none());

        // Rejoin then replace via resume secret closes old session and swaps routes.
        world.lock().expect("hub").handle(
            Some(mara),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
            &mara_seat.pipes,
        );
        let mara2_seat = test_seat();
        let mara2 = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Mara".into(),
                    card: 1,
                    pass: [7; 32],
                    resume: mara_resume,
                },
                &mara2_seat.pipes,
            )
            .unwrap();
        assert_eq!(mara_seat.close_rx.try_recv(), Ok(()));
        assert_eq!(mara2, mara);
        assert_eq!(routes.targets(jonas).unwrap()[0].id, mara);
        world.lock().expect("hub").handle(
            Some(mara2),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
            &mara2_seat.pipes,
        );
        assert_eq!(routes.targets(jonas).unwrap()[0].id, mara2);

        // Kick clears routes.
        world.lock().expect("hub").kick(mara2);
        assert!(routes.targets(mara2).is_none());
        assert!(routes.targets(jonas).is_none());

        // Logout clears routes and drops pipes entry.
        let mut mara3_seat = test_seat();
        let mara3 = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Mara".into(),
                    card: 1,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &mara3_seat.pipes,
            )
            .unwrap();
        world.lock().expect("hub").handle(
            Some(mara3),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
            &mara3_seat.pipes,
        );
        assert!(routes.targets(mara3).is_some());
        world
            .lock()
            .expect("hub")
            .handle(Some(mara3), ClientMsg::Logout, &mara3_seat.pipes);
        assert!(routes.targets(mara3).is_none());
        assert!(routes.targets(jonas).is_none());
        assert!(!world.lock().expect("hub").pipes.contains_key(&mara3));
        assert!(mara3_seat._control_rx.try_recv().is_ok());

        // Disconnect clears routes.
        let mara4_seat = test_seat();
        let mara4 = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Mara".into(),
                    card: 1,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &mara4_seat.pipes,
            )
            .unwrap();
        world.lock().expect("hub").handle(
            Some(mara4),
            ClientMsg::Join {
                channel: "Lobby".into(),
            },
            &mara4_seat.pipes,
        );
        world.lock().expect("hub").disconnect(mara4);
        assert!(routes.targets(mara4).is_none());
        assert!(routes.targets(jonas).is_none());

        // replace_rooms preserves existing consistency.
        world
            .lock()
            .expect("hub")
            .replace_rooms(vec!["Lobby".into(), "Night".into()]);
        assert!(routes.targets(jonas).is_none());
    }

    fn greet(world: &Mutex<World>, name: &str, card: u64, pipes: &Pipes) -> u32 {
        let hello = ClientMsg::Hello {
            name: name.into(),
            card,
            pass: [7; 32],
            resume: [0; 32],
        };
        let id = world.lock().unwrap().handle(None, hello, pipes);
        id.expect("admitted")
    }

    /// Two rooms full of history do not fit in the queue together. Losing old
    /// lines is fine. Losing the call over them is not.
    #[test]
    fn looking_into_two_busy_rooms_does_not_hang_up() {
        let world = world([7; 32], None);
        world.lock().unwrap().allow("Ranked");
        let (control, mut control_rx) = tokio::sync::mpsc::channel(CONTROL_QUEUE);
        let (voice, _voice_rx) = queue::fair(4, 16, queue::VOICE_MAX_AGE);
        let (close, mut close_rx) = tokio::sync::mpsc::channel(1);
        let pipes = Pipes {
            control,
            voice,
            close,
        };
        let join = |room: &str| ClientMsg::Join {
            channel: room.into(),
        };
        let mara = greet(&world, "Mara", 1, &pipes);
        for room in ["Lobby", "Ranked"] {
            world.lock().unwrap().handle(Some(mara), join(room), &pipes);
            for line in 0..200 {
                let text = format!("{line}");
                let mut world = world.lock().unwrap();
                world.handle(Some(mara), ClientMsg::Chat { text }, &pipes);
                while control_rx.try_recv().is_ok() {}
            }
        }
        let _ = close_rx.try_recv();
        for room in ["Lobby", "Ranked"] {
            world.lock().unwrap().handle(Some(mara), join(room), &pipes);
        }
        assert!(close_rx.try_recv().is_err(), "the call was hung up");
        let mut rooms = Vec::new();
        while let Ok(msg) = control_rx.try_recv() {
            if let ServerMsg::Joined { channel, .. } = msg {
                rooms.push(channel);
            }
        }
        assert_eq!(rooms, ["Lobby", "Ranked"]);
    }

    /// Broken and random frames, before and after a hello. Each connection has
    /// to end or go on. None may panic, keep its person, or poison the lock.
    #[tokio::test]
    async fn rubbish_on_tcp_ends_only_that_connection() {
        let world = world([7; 32], None);
        let peer = SocketAddr::from(([203, 0, 113, 50], 1));
        let mut dice = 0x9E37_79B9_7F4A_7C15u64;
        let mut roll = move || {
            dice ^= dice << 13;
            dice ^= dice >> 7;
            dice ^= dice << 17;
            dice
        };
        let frame = |msg: &ClientMsg| {
            encode_tagged(TCP_CONTROL, &ryme_proto::encode_client(msg).unwrap()).unwrap()
        };
        for round in 0..400u64 {
            let (mut client, server) = tokio::io::duplex(64 * 1024);
            let session = tokio::spawn(run_tcp(peer, server, Arc::clone(&world)));
            let mut sent = Vec::new();
            if round % 2 == 0 {
                sent.extend(frame(&ClientMsg::Hello {
                    name: "noise".into(),
                    card: round + 1,
                    pass: [7; 32],
                    resume: [0; 32],
                }));
                sent.extend(frame(&ClientMsg::Join {
                    channel: "Lobby".into(),
                }));
            }
            let whole = sent.len();
            sent.extend(frame(&ClientMsg::Chat { text: "hi".into() }));
            sent.extend(encode_tagged(TCP_VOICE, &valid_voice(1, 1)).unwrap());
            match round % 4 {
                // Real frames with a few bytes changed.
                0 | 1 => {
                    for _ in 0..4 {
                        let at = whole + roll() as usize % (sent.len() - whole);
                        sent[at] = roll() as u8;
                    }
                }
                // Anything at all.
                _ => sent.extend((0..roll() % 3000).map(|_| roll() as u8)),
            }
            let _ = client.write_all(&sent).await;
            drop(client);
            session.await.expect("the session panicked");
        }
        let world = world.lock().expect("not poisoned");
        assert_eq!(world.stats().1, 0);
        assert!(world.pipes.is_empty());
    }

    #[tokio::test]
    async fn deliver_voice_stamps_shared_bytes_without_mutating_caller_copy() {
        let world = world([7; 32], None);
        let routes = world.lock().expect("hub").voice_routes();
        let mara_seat = test_seat();
        let mut jonas_seat = test_seat();
        let mara = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Mara".into(),
                    card: 1,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &mara_seat.pipes,
            )
            .unwrap();
        let jonas = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Jonas".into(),
                    card: 2,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &jonas_seat.pipes,
            )
            .unwrap();
        for (id, pipes) in [(mara, &mara_seat.pipes), (jonas, &jonas_seat.pipes)] {
            world.lock().expect("hub").handle(
                Some(id),
                ClientMsg::Join {
                    channel: "Lobby".into(),
                },
                pipes,
            );
        }
        let original = valid_voice(777, 9);
        deliver_voice(&routes, mara, original.clone());
        let (_speaker, got) = jonas_seat.voice_rx.recv().await.unwrap();
        assert_eq!(ryme_proto::decode_voice(&original).unwrap().speaker, 777);
        assert_eq!(ryme_proto::decode_voice(&got).unwrap().speaker, mara);
    }

    #[tokio::test]
    async fn drain_tcp_forwards_voice_and_stamps_speaker() {
        let world = world([7; 32], None);
        let routes = world.lock().expect("hub").voice_routes();
        let mara_seat = test_seat();
        let mut jonas_seat = test_seat();
        let mara = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Mara".into(),
                    card: 1,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &mara_seat.pipes,
            )
            .unwrap();
        let jonas = world
            .lock()
            .expect("hub")
            .handle(
                None,
                ClientMsg::Hello {
                    name: "Jonas".into(),
                    card: 2,
                    pass: [7; 32],
                    resume: [0; 32],
                },
                &jonas_seat.pipes,
            )
            .unwrap();
        for (id, pipes) in [(mara, &mara_seat.pipes), (jonas, &jonas_seat.pipes)] {
            world.lock().expect("hub").handle(
                Some(id),
                ClientMsg::Join {
                    channel: "Lobby".into(),
                },
                pipes,
            );
        }
        let mut buf =
            bytes::BytesMut::from(&encode_tagged(TCP_VOICE, &valid_voice(555, 3)).unwrap()[..]);
        let (pong_tx, _pong_rx) = watch::channel(None);
        let mut pace = Pace::new();
        let mut user_id = Some(mara);
        assert!(matches!(
            drain_tcp(
                &mut buf,
                &world,
                &routes,
                &mut user_id,
                &mara_seat.pipes,
                &mut pace,
                &pong_tx,
            )
            .unwrap(),
            FrameAction::Continue
        ));
        assert!(buf.is_empty());
        let (speaker, got) = jonas_seat.voice_rx.recv().await.unwrap();
        assert_eq!(speaker, mara);
        assert_eq!(ryme_proto::decode_voice(&got).unwrap().speaker, mara);
    }

    #[tokio::test]
    async fn host_control_refuses_connections_past_the_cap() {
        let world = world([7; 32], None);
        let key = [9u8; 32];
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        tokio::spawn(listen_host(addr, key, Arc::clone(&world)));

        let reply = host_command(addr, &key, "lock").await.unwrap();
        assert_eq!(reply, "ok");
        assert!(world.lock().expect("hub").hub.is_locked());

        let mut held = Vec::new();
        for _ in 0..MAX_HOST_CONNECTIONS {
            held.push(connect_host(addr).await);
        }
        wait_until_host_full(addr, &key).await;

        let mut extra = connect_host(addr).await;
        extra.write_all(&key).await.ok();
        extra.write_all(b"unlock\n").await.ok();
        let mut got = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_millis(400), extra.read_to_end(&mut got)).await;
        assert!(
            matches!(closed, Ok(Ok(_)) | Ok(Err(_))),
            "an extra host connection must be closed"
        );
        assert!(
            !got.starts_with(b"ok"),
            "an extra host connection must be closed"
        );
        assert!(world.lock().expect("hub").hub.is_locked());

        drop(held);
        let reply = retry_host_command(addr, &key, "unlock").await;
        assert_eq!(reply, "ok");
        assert!(!world.lock().expect("hub").hub.is_locked());
    }

    async fn wait_until_host_full(addr: SocketAddr, key: &[u8; 32]) {
        for _ in 0..50 {
            let mut extra = connect_host(addr).await;
            extra.write_all(key).await.ok();
            extra.write_all(b"status\n").await.ok();
            let mut got = Vec::new();
            let closed =
                tokio::time::timeout(Duration::from_millis(200), extra.read_to_end(&mut got)).await;
            if matches!(closed, Ok(Ok(_)) | Ok(Err(_))) && !got.starts_with(b"ok") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("host control did not fill the connection cap");
    }

    async fn retry_host_command(addr: SocketAddr, key: &[u8; 32], command: &str) -> String {
        for _ in 0..50 {
            if let Ok(Ok(reply)) =
                tokio::time::timeout(Duration::from_millis(400), host_command(addr, key, command))
                    .await
            {
                if reply == "ok" || reply.starts_with("error ") {
                    return reply;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("host command did not complete");
    }

    async fn connect_host(addr: SocketAddr) -> tokio::net::TcpStream {
        for _ in 0..50 {
            if let Ok(sock) = tokio::net::TcpStream::connect(addr).await {
                return sock;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("host control did not start");
    }

    async fn host_command(
        addr: SocketAddr,
        key: &[u8; 32],
        command: &str,
    ) -> std::io::Result<String> {
        let mut sock = connect_host(addr).await;
        sock.write_all(key).await?;
        sock.write_all(command.as_bytes()).await?;
        sock.write_all(b"\n").await?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            sock.read_exact(&mut byte).await?;
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        String::from_utf8(line)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
    }

    #[test]
    fn one_address_cannot_take_every_handshake() {
        let ip = "203.0.113.9".parse().unwrap();
        let mut held = Vec::new();
        for _ in 0..MAX_PER_IP_HANDSHAKES {
            assert!(claim_handshake(ip));
            held.push(HandshakeSeat::hold(ip));
        }
        assert!(!claim_handshake(ip));
        drop(held);
        assert!(claim_handshake(ip));
        release_handshake(ip);
    }

    #[test]
    fn one_address_cannot_take_every_connection() {
        let home = "203.0.113.10".parse().unwrap();
        let other = "203.0.113.11".parse().unwrap();
        // Other tests connect at the same time, so their places are not used up.
        for _ in 0..MAX_PER_IP_CONNECTIONS {
            assert!(bump_ip(home, false, true));
        }
        assert!(!claim_connection(home));
        assert!(claim_connection(other));
        release_connection(other);
        for _ in 0..MAX_PER_IP_CONNECTIONS {
            bump_ip(home, false, false);
        }
        assert!(claim_connection(home));
        release_connection(home);
    }

    #[test]
    fn a_different_control_version_is_refused_in_words() {
        let world = world([7; 32], None);
        let (control, mut rx) = tokio::sync::mpsc::channel(4);
        let (voice, _voice_rx) = queue::fair(1, 1, Duration::from_millis(100));
        let (close, _close_rx) = tokio::sync::mpsc::channel(1);
        let pipes = Pipes {
            control,
            voice,
            close,
        };
        let mut user_id = None;
        let mut pace = Pace::new();
        let mut buf = vec![5, 0, 0, 0, 9, 1, 2, 3, 4];
        let err =
            drain_frames(&mut buf, &world, &mut user_id, &pipes, &mut pace, None).unwrap_err();
        assert!(matches!(err, ProtoError::Version));
        match rx.try_recv().unwrap() {
            ServerMsg::Reject { reason } => assert!(reason.contains("version"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn two_data_directories_do_not_share_an_admin_port() {
        let one = admin_addr(std::path::Path::new("/var/lib/ryme"));
        let two = admin_addr(std::path::Path::new("/tmp/other-ryme"));
        assert_ne!(one.port(), two.port());
        assert_eq!(one, admin_addr(std::path::Path::new("/var/lib/ryme")));
        assert!(one.ip().is_loopback());
    }

    #[tokio::test]
    async fn two_speakers_both_wait_for_one_listener() {
        let (tx, mut rx) = queue::fair(4, 16, queue::VOICE_MAX_AGE);
        offer_voice(&tx, Bytes::from(speaker_packet(1, b"a")));
        offer_voice(&tx, Bytes::from(speaker_packet(2, b"b")));
        let (first, _) = rx.recv().await.unwrap();
        let (second, _) = rx.recv().await.unwrap();
        assert_eq!([first, second], [1, 2]);
    }

    fn speaker_packet(speaker: u32, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![1];
        packet.extend_from_slice(&speaker.to_le_bytes());
        packet.extend_from_slice(&[0; 9]);
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn a_client_past_the_rate_is_not_allowed_another_frame() {
        let mut pace = Pace::new();
        for _ in 0..CONTROL_PER_SECOND {
            assert!(pace.allow(false));
        }
        assert!(!pace.allow(false));
        for _ in 0..VOICE_PER_SECOND {
            assert!(pace.allow(true));
        }
        assert!(!pace.allow(true));
    }

    #[test]
    fn a_card_from_the_log_is_hex() {
        assert_eq!(parse_card("0000000000000004"), Some(4));
        assert_eq!(parse_card("4"), Some(4));
        assert_eq!(parse_card("0"), None);
        assert_eq!(parse_card("zz"), None);
    }
}
