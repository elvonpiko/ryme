use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ryme_proto::{
    decode_server_frame, decode_tagged, encode_client, encode_tagged, parse_invite, ClientMsg,
    Member, ServerMsg, TCP_CONTROL, TCP_VOICE,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::identity::{client_config, tls_client_config};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub user_id: u32,
    pub name: String,
    pub muted: bool,
    pub card: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Joined {
        channel: String,
        members: Vec<Peer>,
        rooms: Vec<String>,
    },
    PeerJoined {
        user_id: u32,
        name: String,
        card: u64,
        muted: bool,
    },
    PeerLeft {
        user_id: u32,
    },
    Chat {
        user_id: u32,
        text: String,
    },
    /// A line already in the channel when this client arrived.
    Past {
        name: String,
        text: String,
        mine: bool,
    },
    Muted {
        user_id: u32,
        muted: bool,
    },
    Left,
    Rejected {
        reason: String,
    },
    Disconnected,
    /// The call left TCP. Voice uses the same packet on the QUIC socket.
    Moved {
        user_id: u32,
        resume: [u8; 32],
    },
}

enum Cmd {
    Chat(String),
    Mute(bool),
    Deafen(bool),
    Join(String),
    Leave,
    Logout,
}

pub struct Live {
    pub me: u32,
    pub channel: String,
    pub members: Vec<Peer>,
    pub rooms: Vec<String>,
    pub link: Link,
    pub events: UnboundedReceiver<Event>,
    /// Datagrams in and out. The audio thread owns this; control stays on `link`.
    pub voice: VoicePipe,
    /// Secret for the next hello, so a reconnect replaces this session.
    pub resume: [u8; 32],
    /// The QUIC handshake did not finish, so this session is TLS on TCP.
    pub tcp: bool,
    /// Latest round trip. `None` until the first sample.
    pub delay: tokio::sync::watch::Receiver<Option<RoundTrip>>,
}

/// One round-trip sample. An older reply bumps `beat` and leaves `ms` alone,
/// so a late echo cannot paint a second, larger number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundTrip {
    pub beat: u64,
    pub ms: u32,
}

/// Voice packets cross here so the audio thread never waits on the socket.
/// Both transports write the same packet into `incoming`. `outgoing` can move
/// from the TCP queue to QUIC without the audio thread noticing.
#[derive(Clone)]
pub struct VoicePipe {
    incoming: Arc<Inbox>,
    outgoing: Arc<Mutex<Outbox>>,
    /// False while the room is changing. Queued frames are dropped instead of
    /// arriving in the next room.
    pass: Arc<AtomicBool>,
    queued: Arc<AtomicU64>,
    handed: Arc<AtomicU64>,
}

/// 32 people talking for 160 ms.
const INBOX: usize = 256;

/// Packets the audio thread has not taken yet, and when each one arrived. That
/// time is taken here because the audio thread may look a little later. A full
/// inbox drops the oldest.
struct Inbox {
    cap: usize,
    items: std::sync::Mutex<std::collections::VecDeque<(Instant, Vec<u8>)>>,
}

impl Inbox {
    fn new(cap: usize) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            cap: cap.max(1),
            items: std::sync::Mutex::new(std::collections::VecDeque::new()),
        })
    }

    fn push(&self, packet: Vec<u8>) {
        let mut items = self.items.lock().unwrap();
        while items.len() >= self.cap {
            items.pop_front();
        }
        items.push_back((Instant::now(), packet));
    }

    fn pop(&self) -> Option<(Instant, Vec<u8>)> {
        self.items.lock().unwrap().pop_front()
    }
}

#[derive(Clone)]
enum Outbox {
    /// A full queue drops the oldest frame. Frames older than the voice budget
    /// are dropped when the socket task reads them.
    Fresh(crate::queue::NewestSender<Vec<u8>>),
}

/// The bench waits on this. The audio thread uses [`VoicePipe::send`] instead,
/// which never blocks.
pub struct VoiceQueue {
    inner: Outbox,
    queued: Arc<AtomicU64>,
}

impl VoiceQueue {
    pub async fn send(&self, packet: Vec<u8>) -> Result<(), LinkError> {
        match &self.inner {
            Outbox::Fresh(tx) => {
                tx.offer(packet);
                self.queued.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }
    }
}

impl VoicePipe {
    pub fn send(&self, packet: Vec<u8>) {
        if !self.pass.load(Ordering::Relaxed) {
            return;
        }
        match &*self.outgoing.lock().unwrap() {
            Outbox::Fresh(tx) => {
                tx.offer(packet);
                self.queued.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Frames accepted into the send queue, and frames actually written to the socket.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.queued.load(Ordering::Relaxed),
            self.handed.load(Ordering::Relaxed),
        )
    }

    /// A sender the bench can move onto its own task. On QUIC, waiting here
    /// means a slow path is not counted as sent. On TCP the queue keeps the
    /// newest frames and this returns as soon as the frame is accepted.
    pub fn queue(&self) -> VoiceQueue {
        VoiceQueue {
            inner: self.outgoing.lock().unwrap().clone(),
            queued: Arc::clone(&self.queued),
        }
    }

    /// The next packet and when it arrived.
    pub fn try_recv(&self) -> Option<(Instant, Vec<u8>)> {
        self.incoming.pop()
    }
}

/// Where commands go, and what the user last asked for. One lock covers both:
/// a change is either in the state a move to QUIC starts from, or in the queue
/// that the new connection reads.
struct Desk {
    cmd: UnboundedSender<Cmd>,
    channel: String,
    muted: bool,
    deafened: bool,
}

/// Events on their way to the app. Entering a room brings its history, also
/// when the call only moved to QUIC. Lines that were shown are left out then.
#[derive(Clone)]
struct Feed {
    events: UnboundedSender<Event>,
    shown: Arc<Mutex<Shown>>,
}

struct Shown {
    room: String,
    /// Lines of this room the app has.
    lines: usize,
    /// How many of the lines that come next are among them.
    skip: usize,
}

impl Feed {
    fn new(events: UnboundedSender<Event>, room: String) -> Self {
        Self {
            events,
            shown: Arc::new(Mutex::new(Shown {
                room,
                lines: 0,
                skip: 0,
            })),
        }
    }

    /// False when the app no longer listens.
    fn send(&self, event: Event) -> bool {
        let mut shown = self.shown.lock().unwrap();
        match &event {
            // History only ever comes after a join.
            Event::Joined { channel, .. } => {
                if *channel != shown.room {
                    shown.room = channel.clone();
                    shown.lines = 0;
                }
                shown.skip = shown.lines;
            }
            Event::Past { .. } if shown.skip > 0 => {
                shown.skip -= 1;
                return true;
            }
            Event::Past { .. } | Event::Chat { .. } => shown.lines += 1,
            Event::Left => {
                shown.room.clear();
                shown.lines = 0;
            }
            _ => {}
        }
        self.events.send(event).is_ok()
    }
}

#[derive(Clone)]
pub struct Link {
    desk: Arc<Mutex<Desk>>,
    feed: Feed,
    incoming: Arc<Inbox>,
    outgoing: Arc<Mutex<Outbox>>,
    resume: Arc<Mutex<[u8; 32]>>,
    /// The TCP socket dying after QUIC has the seat is not a dropped call.
    quiet: Arc<AtomicBool>,
    voice_pass: Arc<AtomicBool>,
    handed: Arc<AtomicU64>,
    stop: tokio::sync::watch::Sender<bool>,
    delay: tokio::sync::watch::Sender<Option<RoundTrip>>,
}

impl Link {
    fn command(&self, cmd: Cmd) {
        if matches!(cmd, Cmd::Leave | Cmd::Join(_)) {
            self.voice_pass.store(false, Ordering::Relaxed);
        }
        if matches!(cmd, Cmd::Logout) {
            let _ = self.stop.send(true);
        }
        let mut desk = self.desk.lock().unwrap();
        match &cmd {
            Cmd::Join(channel) => desk.channel = channel.clone(),
            Cmd::Leave => desk.channel.clear(),
            Cmd::Mute(muted) => desk.muted = *muted,
            Cmd::Deafen(deafened) => desk.deafened = *deafened,
            Cmd::Chat(_) | Cmd::Logout => {}
        }
        let _ = desk.cmd.send(cmd);
    }

    pub fn chat(&self, text: impl Into<String>) {
        self.command(Cmd::Chat(text.into()));
    }

    pub fn mute(&self, muted: bool) {
        self.command(Cmd::Mute(muted));
    }

    pub fn deafen(&self, deafened: bool) {
        self.command(Cmd::Deafen(deafened));
    }

    pub fn join(&self, channel: impl Into<String>) {
        self.command(Cmd::Join(channel.into()));
    }

    pub fn leave(&self) {
        self.command(Cmd::Leave);
    }

    pub fn logout(&self) {
        self.command(Cmd::Logout);
    }

    /// Voice may leave the machine again. Called once the asked room is confirmed.
    pub fn release_voice(&self) {
        self.voice_pass.store(true, Ordering::Relaxed);
    }

    /// Stop every dial this call still has open.
    pub fn cancel(&self) {
        let _ = self.stop.send(true);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LinkError {
    Invite,
    Unreachable,
    Timeout,
    Pin,
    Address,
    Rejected(String),
}

const TCP_AFTER: Duration = Duration::from_millis(300);
/// A name can have several addresses, and one of them may lead nowhere. The
/// next one is tried beside it after this long.
const NEXT_ADDRESS: Duration = Duration::from_millis(500);
/// Outgoing voice queue depth: 12 × 20 ms = 240 ms with drop-oldest semantics so
/// transient TCP stalls never drop the newest frame.
const TCP_VOICE_QUEUE: usize = 12;
/// Maximum age for queued outgoing TCP voice frames (240 ms matches queue depth
/// so a short TCP retransmit stall can recover without leaving stale lag).
const TCP_VOICE_MAX_AGE: Duration = Duration::from_millis(240);
const WRITE_WAIT: Duration = Duration::from_secs(15);
const LOGOUT_ACK_TIMEOUT: Duration = Duration::from_millis(150);

/// One transport handshake, run on its own. A cancelled race is not a result.
#[derive(Debug)]
pub struct HandshakeReport {
    pub transport: &'static str,
    pub address: SocketAddr,
    pub outcome: &'static str,
    pub millis: u128,
}

pub async fn probe_invite(invite: &str) -> Result<Vec<HandshakeReport>, LinkError> {
    let parsed = parse_invite(invite).map_err(|_| LinkError::Invite)?;
    let addrs = addresses(&parsed.host, parsed.port).await?;
    let mut reports = Vec::new();
    for addr in addrs {
        let started = Instant::now();
        let quic = dial(addr, parsed.fingerprint).await;
        reports.push(HandshakeReport {
            transport: "quic",
            address: addr,
            outcome: match &quic {
                Ok(_) => "ok",
                Err(err) => outcome(err),
            },
            millis: started.elapsed().as_millis(),
        });
        if let Ok((endpoint, conn)) = quic {
            let media_started = Instant::now();
            let media = probe_media(&conn, parsed.pass).await;
            reports.push(HandshakeReport {
                transport: "media",
                address: addr,
                outcome: match &media {
                    Ok(()) => "ok",
                    Err(err) => outcome(err),
                },
                millis: media_started.elapsed().as_millis(),
            });
            conn.close(quinn::VarInt::from_u32(0), b"probe");
            endpoint.close(quinn::VarInt::from_u32(0), b"probe");
        }
        let started = Instant::now();
        let tcp = dial_tcp(addr, parsed.fingerprint).await;
        reports.push(HandshakeReport {
            transport: "tcp",
            address: addr,
            outcome: match &tcp {
                Ok(_) => "ok",
                Err(err) => outcome(err),
            },
            millis: started.elapsed().as_millis(),
        });
        drop(tcp);
    }
    Ok(reports)
}

fn outcome(err: &LinkError) -> &'static str {
    match err {
        LinkError::Timeout => "timeout",
        LinkError::Pin => "pin",
        LinkError::Address => "address",
        LinkError::Invite => "invite",
        LinkError::Rejected(_) => "rejected",
        LinkError::Unreachable => "unreachable",
    }
}

fn diag(addr: SocketAddr, transport: &str, result: &str, millis: u128) {
    if std::env::var_os("RYME_DIAG").is_some() {
        eprintln!("ryme: {transport} {addr} {result} {millis}ms");
    }
}

enum Opened {
    /// The QUIC handshake finished. `tcp` is still dialing until media is proved.
    Quic {
        endpoint: quinn::Endpoint,
        conn: quinn::Connection,
        tcp: tokio::task::JoinHandle<
            Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, LinkError>,
        >,
    },
    /// TCP answered first. `quic` is still dialing.
    Tcp {
        stream: Box<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>,
        quic: tokio::task::JoinHandle<Result<(quinn::Endpoint, quinn::Connection), LinkError>>,
    },
}

pub async fn connect(
    invite: &str,
    name: &str,
    card: u64,
    resume: [u8; 32],
) -> Result<Live, LinkError> {
    connect_room(invite, name, card, resume, Some("Lobby")).await
}

/// TLS on TCP only. A measurement can ask for this path on its own.
pub async fn connect_tcp_invite(
    invite: &str,
    name: &str,
    card: u64,
    resume: [u8; 32],
) -> Result<Live, LinkError> {
    let parsed = parse_invite(invite).map_err(|_| LinkError::Invite)?;
    let addrs = addresses(&parsed.host, parsed.port).await?;
    let mut last = LinkError::Unreachable;
    for addr in addrs {
        match dial_tcp(addr, parsed.fingerprint).await {
            Ok(stream) => {
                return finish_tcp(
                    stream,
                    name,
                    card,
                    parsed.pass,
                    resume,
                    Some("Lobby".to_string()),
                )
                .await;
            }
            Err(LinkError::Pin) => return Err(LinkError::Pin),
            Err(err) => last = err,
        }
    }
    Err(last)
}

/// A reconnect may ask for a room. If that name is gone, stay outside and
/// let the client pick again instead of entering a different room.
fn room_on_server(wanted: String, rooms: &[String]) -> Option<String> {
    rooms.iter().any(|room| room == &wanted).then_some(wanted)
}

/// `room` is the channel to enter with the hello. `None` stays connected and
/// outside every room, so a restore cannot transmit in Lobby first.
pub async fn connect_room(
    invite: &str,
    name: &str,
    card: u64,
    resume: [u8; 32],
    room: Option<&str>,
) -> Result<Live, LinkError> {
    let parsed = parse_invite(invite).map_err(|_| LinkError::Invite)?;
    let addrs = addresses(&parsed.host, parsed.port).await?;
    let room = room.map(str::to_string);
    let (addr, opened) = open_first(addrs, parsed.fingerprint).await?;
    match opened {
        Opened::Quic {
            endpoint,
            conn,
            tcp,
        } => {
            let quic = finish_quic(
                endpoint,
                conn,
                name,
                card,
                parsed.pass,
                resume,
                room.clone(),
            );
            match quic.await {
                Ok(live) => {
                    tcp.abort();
                    Ok(live)
                }
                Err(err @ (LinkError::Rejected(_) | LinkError::Pin)) => {
                    tcp.abort();
                    Err(err)
                }
                Err(err) => {
                    let Ok(Ok(stream)) = tcp.await else {
                        return Err(err);
                    };
                    let live = finish_tcp(stream, name, card, parsed.pass, resume, room).await?;
                    // The voice path was not proved. Keep trying it.
                    tokio::spawn(pursue_quic(
                        addr,
                        parsed.fingerprint,
                        name.to_string(),
                        card,
                        parsed.pass,
                        None,
                        live.link.clone(),
                    ));
                    Ok(live)
                }
            }
        }
        Opened::Tcp { stream, quic } => {
            let live = match finish_tcp(*stream, name, card, parsed.pass, resume, room).await {
                Ok(live) => live,
                Err(err) => {
                    quic.abort();
                    return Err(err);
                }
            };
            tokio::spawn(pursue_quic(
                addr,
                parsed.fingerprint,
                name.to_string(),
                card,
                parsed.pass,
                Some(quic),
                live.link.clone(),
            ));
            Ok(live)
        }
    }
}

/// The first address that answers with the right certificate. The others are
/// dropped before any of them says hello, so there is only ever one seat.
async fn open_first(
    addrs: Vec<SocketAddr>,
    fingerprint: [u8; 32],
) -> Result<(SocketAddr, Opened), LinkError> {
    let mut waiting = addrs.into_iter();
    let mut trying = tokio::task::JoinSet::new();
    let mut failed = None;
    loop {
        if let Some(addr) = waiting.next() {
            trying.spawn(async move { (addr, open(addr, fingerprint).await) });
        }
        tokio::select! {
            done = trying.join_next() => match done {
                Some(Ok((addr, Ok(opened)))) => return Ok((addr, opened)),
                // A wrong certificate is the answer worth showing.
                Some(Ok((_, Err(err)))) if failed != Some(LinkError::Pin) => failed = Some(err),
                Some(_) => {}
                None => return Err(failed.unwrap_or(LinkError::Unreachable)),
            },
            _ = tokio::time::sleep(NEXT_ADDRESS), if waiting.len() > 0 => {}
        }
    }
}

/// TLS on TCP, without trying QUIC. The integration test calls this.
#[cfg(test)]
pub(crate) async fn connect_tcp(
    addr: SocketAddr,
    fingerprint: [u8; 32],
    name: &str,
    card: u64,
    pass: [u8; 32],
    resume: [u8; 32],
) -> Result<Live, LinkError> {
    let stream = dial_tcp(addr, fingerprint).await?;
    finish_tcp(stream, name, card, pass, resume, Some("Lobby".into())).await
}

async fn open(addr: SocketAddr, fingerprint: [u8; 32]) -> Result<Opened, LinkError> {
    let quic_started = Instant::now();
    let mut quic = tokio::spawn(dial(addr, fingerprint));
    let tcp_started = Instant::now();
    let mut tcp = tokio::spawn(async move {
        tokio::time::sleep(TCP_AFTER).await;
        dial_tcp(addr, fingerprint).await
    });
    tokio::select! {
        q = &mut quic => match q {
            Ok(Ok((endpoint, conn))) => {
                diag(addr, "quic", "ok", quic_started.elapsed().as_millis());
                Ok(Opened::Quic {
                    endpoint,
                    conn,
                    tcp,
                })
            }
            Ok(Err(LinkError::Pin)) => {
                tcp.abort();
                diag(addr, "quic", "pin", quic_started.elapsed().as_millis());
                Err(LinkError::Pin)
            }
            Ok(Err(err)) => {
                diag(addr, "quic", outcome(&err), quic_started.elapsed().as_millis());
                match tcp.await {
                    Ok(Ok(stream)) => {
                        diag(addr, "tcp", "ok", tcp_started.elapsed().as_millis());
                        Ok(Opened::Tcp {
                            stream: Box::new(stream),
                            quic: tokio::spawn(async { Err(err) }),
                        })
                    }
                    Ok(Err(LinkError::Pin)) => Err(LinkError::Pin),
                    Ok(Err(tcp_err)) => {
                        diag(addr, "tcp", outcome(&tcp_err), tcp_started.elapsed().as_millis());
                        Err(err)
                    }
                    Err(_) => Err(err),
                }
            }
            Err(_) => Err(LinkError::Unreachable),
        },
        t = &mut tcp => match t {
            Ok(Ok(stream)) => {
                diag(addr, "tcp", "ok", tcp_started.elapsed().as_millis());
                diag(addr, "quic", "pending", quic_started.elapsed().as_millis());
                Ok(Opened::Tcp {
                    stream: Box::new(stream),
                    quic,
                })
            }
            Ok(Err(LinkError::Pin)) => {
                quic.abort();
                diag(addr, "tcp", "pin", tcp_started.elapsed().as_millis());
                Err(LinkError::Pin)
            }
            Ok(Err(tcp_err)) => {
                diag(addr, "tcp", outcome(&tcp_err), tcp_started.elapsed().as_millis());
                match quic.await {
                    Ok(Ok((endpoint, conn))) => {
                        diag(addr, "quic", "ok", quic_started.elapsed().as_millis());
                        Ok(Opened::Quic {
                            endpoint,
                            conn,
                            tcp: tokio::spawn(async { Err(tcp_err) }),
                        })
                    }
                    Ok(Err(err)) => {
                        diag(addr, "quic", outcome(&err), quic_started.elapsed().as_millis());
                        Err(err)
                    }
                    Err(_) => Err(LinkError::Unreachable),
                }
            }
            Err(_) => match quic.await {
                Ok(Ok((endpoint, conn))) => Ok(Opened::Quic {
                    endpoint,
                    conn,
                    tcp: tokio::spawn(async { Err(LinkError::Unreachable) }),
                }),
                Ok(Err(err)) => Err(err),
                Err(_) => Err(LinkError::Unreachable),
            },
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn seat(
    cmd: UnboundedSender<Cmd>,
    feed: Feed,
    incoming: Arc<Inbox>,
    outgoing: Outbox,
    resume: [u8; 32],
    channel: String,
    delay: tokio::sync::watch::Sender<Option<RoundTrip>>,
    stop: tokio::sync::watch::Sender<bool>,
) -> (Link, VoicePipe) {
    let outgoing = Arc::new(Mutex::new(outgoing));
    let link = Link {
        desk: Arc::new(Mutex::new(Desk {
            cmd,
            channel,
            muted: false,
            deafened: false,
        })),
        feed,
        incoming: Arc::clone(&incoming),
        outgoing: Arc::clone(&outgoing),
        resume: Arc::new(Mutex::new(resume)),
        quiet: Arc::new(AtomicBool::new(false)),
        voice_pass: Arc::new(AtomicBool::new(true)),
        handed: Arc::new(AtomicU64::new(0)),
        stop,
        delay,
    };
    let voice = VoicePipe {
        incoming,
        outgoing,
        pass: Arc::clone(&link.voice_pass),
        queued: Arc::new(AtomicU64::new(0)),
        handed: Arc::clone(&link.handed),
    };
    (link, voice)
}

async fn finish_quic(
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    name: &str,
    card: u64,
    pass: [u8; 32],
    resume: [u8; 32],
    room: Option<String>,
) -> Result<Live, LinkError> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|_| LinkError::Unreachable)?;
    if let Err(err) = prove_media(&conn, &mut send, &mut recv, pass).await {
        drop_quic(&endpoint, &conn);
        return Err(match err {
            LinkError::Rejected(reason) => LinkError::Rejected(reason),
            _ => LinkError::Unreachable,
        });
    }

    write_msg(
        &mut send,
        &ClientMsg::Hello {
            name: name.to_string(),
            card,
            pass,
            resume,
        },
    )
    .await?;
    let mut buf = Vec::new();
    let (me, resume, welcome_rooms) = match read_msg(&mut recv, &mut buf).await? {
        ServerMsg::Welcome {
            user_id,
            resume,
            rooms,
        } => (user_id, resume, rooms),
        ServerMsg::Reject { reason } => return Err(LinkError::Rejected(reason)),
        _ => return Err(LinkError::Unreachable),
    };

    let (channel, members, rooms) =
        if let Some(room) = room.and_then(|room| room_on_server(room, &welcome_rooms)) {
            write_msg(&mut send, &ClientMsg::Join { channel: room }).await?;
            match read_msg(&mut recv, &mut buf).await? {
                ServerMsg::Joined {
                    channel,
                    members,
                    rooms,
                } => (channel, peers(members), rooms),
                ServerMsg::Reject { reason } => return Err(LinkError::Rejected(reason)),
                _ => return Err(LinkError::Unreachable),
            }
        } else {
            (String::new(), Vec::new(), welcome_rooms)
        };

    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (event_tx, events) = unbounded_channel();
    let feed = Feed::new(event_tx, channel.clone());
    let (voice_out_tx, voice_out_rx) = crate::queue::newest(TCP_VOICE_QUEUE);
    let voice_in = Inbox::new(INBOX);
    let (delay_tx, delay) = tokio::sync::watch::channel(None);
    let (stop_tx, _stop_rx) = tokio::sync::watch::channel(false);
    let (link, voice) = seat(
        cmd_tx,
        feed.clone(),
        voice_in,
        Outbox::Fresh(voice_out_tx),
        resume,
        channel.clone(),
        delay_tx.clone(),
        stop_tx,
    );
    tokio::spawn(run(
        endpoint,
        conn,
        send,
        recv,
        buf,
        cmd_rx,
        feed,
        voice_out_rx,
        Arc::clone(&link.incoming),
        delay_tx,
        Arc::clone(&link.voice_pass),
        Arc::clone(&link.handed),
    ));

    Ok(Live {
        me,
        channel,
        members,
        rooms,
        link,
        events,
        voice,
        resume,
        tcp: false,
        delay,
    })
}

async fn finish_tcp(
    stream: tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
    name: &str,
    card: u64,
    pass: [u8; 32],
    resume: [u8; 32],
    room: Option<String>,
) -> Result<Live, LinkError> {
    let (mut read, mut write) = tokio::io::split(stream);
    let mut acc = Vec::new();
    write_control(
        &mut write,
        &ClientMsg::Hello {
            name: name.to_string(),
            card,
            pass,
            resume,
        },
    )
    .await?;
    let (me, resume, welcome_rooms) = match read_control(&mut read, &mut acc).await? {
        ServerMsg::Welcome {
            user_id,
            resume,
            rooms,
        } => (user_id, resume, rooms),
        ServerMsg::Reject { reason } => return Err(LinkError::Rejected(reason)),
        _ => return Err(LinkError::Unreachable),
    };
    let (channel, members, rooms) =
        if let Some(room) = room.and_then(|room| room_on_server(room, &welcome_rooms)) {
            write_control(&mut write, &ClientMsg::Join { channel: room }).await?;
            match read_control(&mut read, &mut acc).await? {
                ServerMsg::Joined {
                    channel,
                    members,
                    rooms,
                } => (channel, peers(members), rooms),
                ServerMsg::Reject { reason } => return Err(LinkError::Rejected(reason)),
                _ => return Err(LinkError::Unreachable),
            }
        } else {
            (String::new(), Vec::new(), welcome_rooms)
        };

    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (event_tx, events) = unbounded_channel();
    let feed = Feed::new(event_tx, channel.clone());
    let (voice_out_tx, voice_out_rx) = crate::queue::newest(TCP_VOICE_QUEUE);
    let voice_in = Inbox::new(INBOX);
    let (dead_tx, dead_rx) = tokio::sync::watch::channel(false);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let clock = std::time::Instant::now();
    let (pending_tx, pending_rx) = tokio::sync::watch::channel(Vec::<u64>::new());
    let (delay_tx, delay) = tokio::sync::watch::channel(None);
    let (link, voice) = seat(
        cmd_tx,
        feed.clone(),
        Arc::clone(&voice_in),
        Outbox::Fresh(voice_out_tx),
        resume,
        channel.clone(),
        delay_tx.clone(),
        stop_tx.clone(),
    );
    tokio::spawn(write_tcp_out(
        write,
        voice_out_rx,
        cmd_rx,
        dead_tx.clone(),
        stop_tx,
        clock,
        pending_tx,
        Arc::clone(&link.voice_pass),
        Arc::clone(&link.handed),
    ));
    tokio::spawn(read_tcp_in(
        read,
        acc,
        feed.clone(),
        voice_in,
        dead_tx,
        stop_rx,
        clock,
        pending_rx,
        delay_tx,
    ));
    tokio::spawn(watch_tcp(dead_rx, feed, Arc::clone(&link.quiet)));

    Ok(Live {
        me,
        channel,
        members,
        rooms,
        link,
        events,
        voice,
        resume,
        tcp: true,
        delay,
    })
}

async fn dial(
    addr: SocketAddr,
    fingerprint: [u8; 32],
) -> Result<(quinn::Endpoint, quinn::Connection), LinkError> {
    let bind: SocketAddr = bind_for(addr).parse().map_err(|_| LinkError::Address)?;
    let socket = std::net::UdpSocket::bind(bind).map_err(|_| LinkError::Address)?;
    crate::transport::set_dscp_ef_udp(&socket);
    let mut endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        std::sync::Arc::new(quinn::TokioRuntime),
    )
    .map_err(|_| LinkError::Address)?;
    endpoint
        .set_default_client_config(client_config(fingerprint).map_err(|_| LinkError::Unreachable)?);
    let connecting = endpoint
        .connect(addr, "ryme")
        .map_err(|_| LinkError::Unreachable)?;
    let conn = tokio::time::timeout(Duration::from_secs(4), connecting)
        .await
        .map_err(|_| LinkError::Timeout)?
        .map_err(classify_quic)?;
    Ok((endpoint, conn))
}

async fn dial_tcp(
    addr: SocketAddr,
    fingerprint: [u8; 32],
) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, LinkError> {
    let stream = tokio::time::timeout(Duration::from_secs(4), tokio::net::TcpStream::connect(addr))
        .await
        .map_err(|_| LinkError::Timeout)?
        .map_err(|_| LinkError::Unreachable)?;
    stream
        .set_nodelay(true)
        .map_err(|_| LinkError::Unreachable)?;
    crate::transport::set_dscp_ef_tcp(&stream);
    crate::transport::limit_unsent(&stream);
    let config = tls_client_config(fingerprint).map_err(|_| LinkError::Unreachable)?;
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let name =
        rustls::pki_types::ServerName::try_from("ryme").map_err(|_| LinkError::Unreachable)?;
    tokio::time::timeout(Duration::from_secs(4), connector.connect(name, stream))
        .await
        .map_err(|_| LinkError::Timeout)?
        .map_err(classify_tls)
}

async fn write_control<W>(write: &mut W, msg: &ClientMsg) -> Result<(), LinkError>
where
    W: AsyncWrite + Unpin,
{
    let frame = encode_client(msg).map_err(|_| LinkError::Unreachable)?;
    if write_one(write, TCP_CONTROL, &frame).await {
        Ok(())
    } else {
        Err(LinkError::Unreachable)
    }
}

async fn write_one<W>(write: &mut W, tag: u8, payload: &[u8]) -> bool
where
    W: AsyncWrite + Unpin,
{
    let Ok(frame) = encode_tagged(tag, payload) else {
        return false;
    };
    write.write_all(&frame).await.is_ok() && write.flush().await.is_ok()
}

async fn write_limited<W>(write: &mut W, tag: u8, payload: &[u8]) -> bool
where
    W: AsyncWrite + Unpin,
{
    matches!(
        tokio::time::timeout(WRITE_WAIT, write_one(write, tag, payload)).await,
        Ok(true)
    )
}

async fn read_control<R>(read: &mut R, acc: &mut Vec<u8>) -> Result<ServerMsg, LinkError>
where
    R: AsyncRead + Unpin,
{
    let mut tmp = [0u8; 2048];
    loop {
        if let Some(msg) = take_control(acc)? {
            return Ok(msg);
        }
        let n = tokio::time::timeout(Duration::from_secs(4), read.read(&mut tmp))
            .await
            .map_err(|_| LinkError::Timeout)?
            .map_err(|_| LinkError::Unreachable)?;
        if n == 0 {
            return Err(LinkError::Unreachable);
        }
        acc.extend_from_slice(&tmp[..n]);
    }
}

fn take_control(acc: &mut Vec<u8>) -> Result<Option<ServerMsg>, LinkError> {
    loop {
        match decode_tagged(acc).map_err(|_| LinkError::Unreachable)? {
            Some((tag, payload, n)) => {
                let owned = payload.to_vec();
                acc.drain(..n);
                if tag != TCP_CONTROL {
                    continue;
                }
                match decode_server_frame(&owned).map_err(|_| LinkError::Unreachable)? {
                    Some((msg, used)) if used == owned.len() => return Ok(Some(msg)),
                    _ => return Err(LinkError::Unreachable),
                }
            }
            None => return Ok(None),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn write_tcp_out<W>(
    mut write: W,
    mut voice_rx: crate::queue::NewestReceiver<Vec<u8>>,
    mut cmd_rx: UnboundedReceiver<Cmd>,
    dead: tokio::sync::watch::Sender<bool>,
    stop: tokio::sync::watch::Sender<bool>,
    clock: std::time::Instant,
    pending: tokio::sync::watch::Sender<Vec<u64>>,
    voice_pass: Arc<AtomicBool>,
    handed: Arc<AtomicU64>,
) where
    W: AsyncWrite + Unpin,
{
    let mut pulse = tokio::time::interval(Duration::from_secs(1));
    pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                if matches!(cmd, Cmd::Logout) {
                    let _ = stop.send(true);
                    if let Ok(frame) = encode_client(&ClientMsg::Logout) {
                        let _ = write_limited(&mut write, TCP_CONTROL, &frame).await;
                    }
                    let _ = tokio::time::timeout(Duration::from_millis(200), write.shutdown()).await;
                    return;
                }
                let Some(msg) = cmd_msg(cmd) else { continue };
                let Ok(frame) = encode_client(&msg) else { break };
                if !write_limited(&mut write, TCP_CONTROL, &frame).await {
                    break;
                }
            }
            _ = pulse.tick() => {
                let token = clock.elapsed().as_micros() as u64;
                let mut tokens = pending.borrow().clone();
                tokens.push(token);
                if tokens.len() > 4 {
                    tokens.remove(0);
                }
                let _ = pending.send(tokens);
                let Ok(frame) = encode_client(&ClientMsg::Ping { token }) else {
                    break;
                };
                if !write_limited(&mut write, TCP_CONTROL, &frame).await {
                    break;
                }
            }
            packet = voice_rx.recv_within(TCP_VOICE_MAX_AGE) => {
                match packet {
                    Some(packet) => {
                        if !voice_pass.load(Ordering::Relaxed) {
                            continue;
                        }
                        // A timed-out write may already have put bytes on the
                        // stream. The connection closes instead of sending
                        // another frame after that.
                        if !write_limited(&mut write, TCP_VOICE, &packet).await {
                            break;
                        }
                        handed.fetch_add(1, Ordering::Relaxed);
                    }
                    None => break,
                }
            }
        }
    }
    let _ = dead.send(true);
}

fn cmd_msg(cmd: Cmd) -> Option<ClientMsg> {
    Some(match cmd {
        Cmd::Chat(text) => ClientMsg::Chat { text },
        Cmd::Mute(muted) => ClientMsg::Mute { muted },
        Cmd::Deafen(deafened) => ClientMsg::Deafen { deafened },
        Cmd::Join(channel) => ClientMsg::Join { channel },
        Cmd::Leave => ClientMsg::Leave,
        Cmd::Logout => return None,
    })
}

/// No accepted pong for this long means the TCP path is quiet. The call
/// reconnects instead of sitting on a stale round trip.
const TCP_QUIET: Duration = Duration::from_secs(8);

#[allow(clippy::too_many_arguments)]
async fn read_tcp_in<R>(
    mut read: R,
    mut acc: Vec<u8>,
    events: Feed,
    voice_in: std::sync::Arc<Inbox>,
    dead: tokio::sync::watch::Sender<bool>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    clock: std::time::Instant,
    pending: tokio::sync::watch::Receiver<Vec<u64>>,
    delay: tokio::sync::watch::Sender<Option<RoundTrip>>,
) where
    R: AsyncRead + Unpin,
{
    let mut tmp = [0u8; 2048];
    let mut heard = std::time::Instant::now();
    let mut quiet = tokio::time::interval(Duration::from_secs(1));
    quiet.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    if !acc.is_empty() {
        match drain_tcp_in(&mut acc, &events, &voice_in, clock, &pending, &delay) {
            Ok(saw) => {
                if saw {
                    heard = std::time::Instant::now();
                }
            }
            Err(()) => {
                let _ = dead.send(true);
                return;
            }
        }
    }
    loop {
        if *stop.borrow() {
            return;
        }
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
            }
            _ = quiet.tick() => {
                if heard.elapsed() >= TCP_QUIET {
                    break;
                }
            }
            n = read.read(&mut tmp) => {
                let Ok(n) = n else {
                    break;
                };
                if n == 0 {
                    break;
                }
                acc.extend_from_slice(&tmp[..n]);
                match drain_tcp_in(&mut acc, &events, &voice_in, clock, &pending, &delay) {
                    Ok(saw) => {
                        if saw {
                            heard = std::time::Instant::now();
                        }
                    }
                    Err(()) => break,
                }
            }
        }
    }
    if !*stop.borrow() {
        let _ = dead.send(true);
    }
}

/// `Ok(true)` when this buffer carried one of our pongs.
fn drain_tcp_in(
    acc: &mut Vec<u8>,
    events: &Feed,
    voice_in: &Inbox,
    clock: std::time::Instant,
    pending: &tokio::sync::watch::Receiver<Vec<u64>>,
    delay: &tokio::sync::watch::Sender<Option<RoundTrip>>,
) -> Result<bool, ()> {
    let mut saw = false;
    loop {
        match decode_tagged(acc) {
            Ok(Some((tag, payload, n))) => {
                let owned = payload.to_vec();
                acc.drain(..n);
                // Voice, control, or a pong all mean the other side is still there.
                saw = true;
                if tag == TCP_VOICE {
                    voice_in.push(owned);
                    continue;
                }
                if tag != TCP_CONTROL {
                    return Err(());
                }
                let mut body = owned;
                if !drain(&mut body, events, |token| {
                    if note_pong(clock, pending, delay, token) {
                        saw = true;
                    }
                }) || !body.is_empty()
                {
                    return Err(());
                }
            }
            Ok(None) => return Ok(saw),
            Err(_) => return Err(()),
        }
    }
}

async fn watch_tcp(
    mut dead: tokio::sync::watch::Receiver<bool>,
    events: Feed,
    quiet: Arc<AtomicBool>,
) {
    if dead.changed().await.is_ok() && *dead.borrow() && !quiet.load(Ordering::SeqCst) {
        let _ = events.send(Event::Disconnected);
    }
}

const QUIC_RETRY: Duration = Duration::from_secs(2);

/// Keep dialing QUIC after TCP has the call. Move the seat once datagrams have
/// been seen in both directions and the server has answered hello and join.
async fn pursue_quic(
    addr: SocketAddr,
    fingerprint: [u8; 32],
    name: String,
    card: u64,
    pass: [u8; 32],
    mut inflight: Option<
        tokio::task::JoinHandle<Result<(quinn::Endpoint, quinn::Connection), LinkError>>,
    >,
    link: Link,
) {
    let mut misses = 0u32;
    loop {
        if *link.stop.borrow() {
            if let Some(task) = inflight.take() {
                task.abort();
            }
            return;
        }
        let dialed = if let Some(task) = inflight.take() {
            match task.await {
                Ok(result) => result,
                Err(_) => Err(LinkError::Unreachable),
            }
        } else {
            dial(addr, fingerprint).await
        };
        if *link.stop.borrow() {
            if let Ok((endpoint, conn)) = &dialed {
                conn.close(quinn::VarInt::from_u32(0), b"bye");
                endpoint.close(quinn::VarInt::from_u32(0), b"bye");
            }
            return;
        }
        match dialed {
            Ok((endpoint, conn)) => {
                match move_to_quic(endpoint, conn, &name, card, pass, &link).await {
                    Ok(()) => return,
                    Err(LinkError::Pin) | Err(LinkError::Rejected(_)) => return,
                    Err(_) => {}
                }
            }
            Err(LinkError::Pin) => return,
            Err(_) => {}
        }
        misses = misses.saturating_add(1);
        let wait = QUIC_RETRY.saturating_mul(1 << misses.min(4));
        let mut stop = link.stop.subscribe();
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return;
                }
            }
            _ = tokio::time::sleep(wait.min(Duration::from_secs(30))) => {}
        }
    }
}

fn both_ways(conn: &quinn::Connection) -> bool {
    let stats = conn.stats();
    stats.udp_rx.datagrams > 0 && stats.udp_tx.datagrams > 0
}

fn drop_quic(endpoint: &quinn::Endpoint, conn: &quinn::Connection) {
    conn.close(quinn::VarInt::from_u32(0), b"retry");
    endpoint.close(quinn::VarInt::from_u32(0), b"retry");
}

async fn move_to_quic(
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    name: &str,
    card: u64,
    pass: [u8; 32],
    link: &Link,
) -> Result<(), LinkError> {
    if !both_ways(&conn) {
        drop_quic(&endpoint, &conn);
        return Err(LinkError::Unreachable);
    }
    let (mut send, mut recv) = match conn.open_bi().await {
        Ok(streams) => streams,
        Err(_) => {
            drop_quic(&endpoint, &conn);
            return Err(LinkError::Unreachable);
        }
    };
    // Hello replaces the TCP seat. Do it only after a voice datagram has
    // echoed, so a failed check leaves the working call alone.
    if prove_media(&conn, &mut send, &mut recv, pass)
        .await
        .is_err()
    {
        drop_quic(&endpoint, &conn);
        return Err(LinkError::Unreachable);
    }
    if *link.stop.borrow() {
        drop_quic(&endpoint, &conn);
        return Err(LinkError::Rejected("stopped".into()));
    }
    link.quiet.store(true, Ordering::SeqCst);
    // From here on speech and commands wait for the new connection. The old
    // queues are kept, because the server may still refuse.
    let (voice_tx, mut voice_rx) = crate::queue::newest(TCP_VOICE_QUEUE);
    let (cmd_tx, mut cmd_rx) = unbounded_channel();
    let (old_cmd, mut opening, channel) = {
        let mut desk = link.desk.lock().unwrap();
        let mut opening = vec![ClientMsg::Hello {
            name: name.to_string(),
            card,
            pass,
            resume: *link.resume.lock().unwrap(),
        }];
        // Before the join, so nobody sees or hears a muted caller as open.
        if desk.muted {
            opening.push(ClientMsg::Mute { muted: true });
        }
        if desk.deafened {
            opening.push(ClientMsg::Deafen { deafened: true });
        }
        let old = std::mem::replace(&mut desk.cmd, cmd_tx);
        (old, opening, desk.channel.clone())
    };
    let old_voice = std::mem::replace(&mut *link.outgoing.lock().unwrap(), Outbox::Fresh(voice_tx));
    let rejoin = !channel.is_empty();
    if rejoin {
        opening.push(ClientMsg::Join { channel });
    }
    // One write, so the caller is out of the room for no longer than it takes
    // the server to read it.
    let hello: Vec<u8> = opening
        .iter()
        .filter_map(|msg| encode_client(msg).ok())
        .flatten()
        .collect();
    let mut buf = Vec::new();
    let answer = match send.write_all(&hello).await {
        Ok(()) => talk_until_answer(&conn, &mut recv, &mut buf, &mut voice_rx, link).await,
        Err(_) => Err(LinkError::Unreachable),
    };
    let (me, resume) = match answer {
        Ok(ServerMsg::Welcome {
            user_id, resume, ..
        }) => (user_id, resume),
        Ok(ServerMsg::Reject { reason }) => {
            // The TCP seat was not touched. Give it back what was said since.
            let mut desk = link.desk.lock().unwrap();
            while let Ok(cmd) = cmd_rx.try_recv() {
                let _ = old_cmd.send(cmd);
            }
            desk.cmd = old_cmd;
            drop(desk);
            *link.outgoing.lock().unwrap() = old_voice;
            link.quiet.store(false, Ordering::SeqCst);
            drop_quic(&endpoint, &conn);
            return Err(LinkError::Rejected(reason));
        }
        _ => return Err(lost_in_the_move(&endpoint, &conn, link)),
    };
    let mut joined = None;
    while rejoin && joined.is_none() {
        match talk_until_answer(&conn, &mut recv, &mut buf, &mut voice_rx, link).await {
            Ok(ServerMsg::Joined {
                channel,
                members,
                rooms,
            }) => {
                joined = Some(Event::Joined {
                    channel,
                    members: peers(members),
                    rooms,
                })
            }
            Ok(ServerMsg::Reject { reason }) => {
                link.desk.lock().unwrap().channel.clear();
                joined = Some(Event::Rejected { reason });
            }
            // The answer to the mute.
            Ok(_) => {}
            Err(_) => return Err(lost_in_the_move(&endpoint, &conn, link)),
        }
    }
    *link.resume.lock().unwrap() = resume;
    // Without these the TCP side closes.
    drop((old_cmd, old_voice));
    if let Some(event) = joined {
        link.feed.send(event);
    }
    link.feed.send(Event::Moved {
        user_id: me,
        resume,
    });
    // A hang-up during the move is the first thing the new connection reads.
    tokio::spawn(run(
        endpoint,
        conn,
        send,
        recv,
        buf,
        cmd_rx,
        link.feed.clone(),
        voice_rx,
        Arc::clone(&link.incoming),
        link.delay.clone(),
        Arc::clone(&link.voice_pass),
        Arc::clone(&link.handed),
    ));
    Ok(())
}

/// The server may have moved the seat, and the answer did not arrive. `quiet`
/// stays set, so the TCP side does not report the same call a second time.
fn lost_in_the_move(
    endpoint: &quinn::Endpoint,
    conn: &quinn::Connection,
    link: &Link,
) -> LinkError {
    drop_quic(endpoint, conn);
    link.feed.send(Event::Disconnected);
    LinkError::Rejected("disconnected".into())
}

/// The next control message. Voice goes both ways while it is on its way.
async fn talk_until_answer(
    conn: &quinn::Connection,
    recv: &mut quinn::RecvStream,
    buf: &mut Vec<u8>,
    voice: &mut crate::queue::NewestReceiver<Vec<u8>>,
    link: &Link,
) -> Result<ServerMsg, LinkError> {
    let answer = read_msg(recv, buf);
    tokio::pin!(answer);
    loop {
        tokio::select! {
            msg = &mut answer => return msg,
            Some(packet) = voice.recv_within(crate::queue::VOICE_MAX_AGE) => {
                if link.voice_pass.load(Ordering::Relaxed)
                    && conn.send_datagram(bytes::Bytes::from(packet)).is_ok()
                {
                    link.handed.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(packet) = conn.read_datagram() => link.incoming.push(packet.to_vec()),
        }
    }
}

async fn probe_media(conn: &quinn::Connection, pass: [u8; 32]) -> Result<(), LinkError> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|_| LinkError::Unreachable)?;
    prove_media(conn, &mut send, &mut recv, pass).await
}

async fn prove_media(
    conn: &quinn::Connection,
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    pass: [u8; 32],
) -> Result<(), LinkError> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos() as u64)
        .unwrap_or(1);
    write_msg(send, &ClientMsg::Probe { pass, nonce }).await?;
    let mut buf = Vec::new();
    match read_msg(recv, &mut buf).await? {
        ServerMsg::ProbeAck { nonce: got } if got == nonce => {}
        _ => return Err(LinkError::Unreachable),
    }
    let packet = ryme_proto::encode_probe(nonce);
    // One lost probe, or one lost answer, must not leave the call on TCP.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut again = Instant::now();
    while Instant::now() < deadline {
        if Instant::now() >= again {
            conn.send_datagram(bytes::Bytes::from(packet.clone()))
                .map_err(|_| LinkError::Unreachable)?;
            again = Instant::now() + Duration::from_millis(200);
        }
        let left = deadline
            .saturating_duration_since(Instant::now())
            .min(again.saturating_duration_since(Instant::now()));
        if let Ok(Ok(got)) = tokio::time::timeout(left, conn.read_datagram()).await {
            if ryme_proto::decode_probe(&got) == Some(nonce) {
                return Ok(());
            }
        }
    }
    Err(LinkError::Timeout)
}

fn classify_quic(err: quinn::ConnectionError) -> LinkError {
    if quic_pin(&err) || error_chain_has_pin(&err) {
        LinkError::Pin
    } else {
        LinkError::Unreachable
    }
}

fn classify_tls(err: std::io::Error) -> LinkError {
    // io::Error::source() skips the custom payload, so the rustls error is
    // only reachable through get_ref().
    if err
        .get_ref()
        .is_some_and(|inner| rustls_pin(inner) || error_chain_has_pin(inner))
    {
        LinkError::Pin
    } else {
        LinkError::Unreachable
    }
}

fn quic_pin(err: &quinn::ConnectionError) -> bool {
    match err {
        quinn::ConnectionError::TransportError(transport) => {
            // Quinn copies rustls::Error Display into TransportError.reason and
            // drops the original typed error, so this is the closest match left.
            transport
                .reason
                .contains(crate::identity::FINGERPRINT_MISMATCH)
        }
        _ => false,
    }
}

fn error_chain_has_pin(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(err);
    while let Some(item) = current {
        if rustls_pin(item) {
            return true;
        }
        if let Some(quic) = item.downcast_ref::<quinn::ConnectionError>() {
            if quic_pin(quic) {
                return true;
            }
        }
        current = item.source();
    }
    false
}

fn rustls_pin(err: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        err.downcast_ref::<rustls::Error>(),
        Some(rustls::Error::General(message)) if message == crate::identity::FINGERPRINT_MISMATCH
    )
}

fn bind_for(addr: SocketAddr) -> &'static str {
    if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    }
}

fn resolve_addresses(host: &str, port: u16) -> Result<Vec<SocketAddr>, LinkError> {
    let host = match host {
        "0.0.0.0" => "127.0.0.1",
        "::" | "[::]" => "::1",
        other => other,
    };
    let mut seen = Vec::new();
    for addr in (host, port)
        .to_socket_addrs()
        .map_err(|_| LinkError::Address)?
    {
        if !seen.contains(&addr) {
            seen.push(addr);
        }
    }
    if seen.is_empty() {
        Err(LinkError::Address)
    } else {
        Ok(seen)
    }
}

async fn addresses(host: &str, port: u16) -> Result<Vec<SocketAddr>, LinkError> {
    let host = host.to_string();
    tokio::task::spawn_blocking(move || resolve_addresses(&host, port))
        .await
        .map_err(|_| LinkError::Address)?
}

fn peers(members: Vec<Member>) -> Vec<Peer> {
    members
        .into_iter()
        .map(|member| Peer {
            user_id: member.user_id,
            name: member.name,
            muted: member.muted,
            card: member.card,
        })
        .collect()
}

async fn write_msg(send: &mut quinn::SendStream, msg: &ClientMsg) -> Result<(), LinkError> {
    let frame = encode_client(msg).map_err(|_| LinkError::Unreachable)?;
    send.write_all(&frame)
        .await
        .map_err(|_| LinkError::Unreachable)
}

async fn read_msg(recv: &mut quinn::RecvStream, buf: &mut Vec<u8>) -> Result<ServerMsg, LinkError> {
    let mut tmp = [0u8; 2048];
    loop {
        if let Some((msg, n)) = decode_server_frame(buf).map_err(|_| LinkError::Unreachable)? {
            buf.drain(..n);
            return Ok(msg);
        }
        let n = tokio::time::timeout(Duration::from_secs(4), recv.read(&mut tmp))
            .await
            .map_err(|_| LinkError::Timeout)?
            .map_err(|_| LinkError::Unreachable)?
            .ok_or(LinkError::Unreachable)?;
        buf.extend_from_slice(&tmp[..n]);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    mut buf: Vec<u8>,
    mut cmd_rx: UnboundedReceiver<Cmd>,
    events: Feed,
    mut voice_out: crate::queue::NewestReceiver<Vec<u8>>,
    voice_in: std::sync::Arc<Inbox>,
    delay: tokio::sync::watch::Sender<Option<RoundTrip>>,
    voice_pass: Arc<AtomicBool>,
    handed: Arc<AtomicU64>,
) {
    let mut tmp = [0u8; 2048];
    let mut intentional = false;
    let mut acked = false;
    let mut voice_open = true;
    if !drain(&mut buf, &events, |_| {}) {
        return;
    }
    let mut pulse = tokio::time::interval(Duration::from_secs(1));
    pulse.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = pulse.tick() => {
                let ms = u32::try_from(conn.rtt().as_millis()).unwrap_or(u32::MAX);
                let beat = delay
                    .borrow()
                    .map(|sample| sample.beat)
                    .unwrap_or(0)
                    .wrapping_add(1);
                let _ = delay.send(Some(RoundTrip {
                    beat,
                    ms: ms.min(9_999),
                }));
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                if !handle_cmd(&mut send, &mut recv, &mut buf, cmd, &mut intentional, &mut acked).await {
                    break;
                }
            }
            read = recv.read(&mut tmp) => {
                match read {
                    Ok(Some(n)) if n > 0 => {
                        buf.extend_from_slice(&tmp[..n]);
                        if !drain(&mut buf, &events, |_| {}) {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            datagram = conn.read_datagram() => {
                match datagram {
                    Ok(packet) => {
                        voice_in.push(packet.to_vec());
                    }
                    Err(_) => break,
                }
            }
            packet = voice_out.recv_within(crate::queue::VOICE_MAX_AGE), if voice_open => {
                match packet {
                    Some(packet) => {
                        if voice_pass.load(Ordering::Relaxed)
                            && conn.send_datagram(bytes::Bytes::from(packet)).is_ok()
                        {
                            handed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    None => voice_open = false,
                }
            }
        }
    }
    if intentional {
        // Dropping the socket is not enough when Logout was not ACKed. The
        // server keeps the member until this close frame arrives, or until
        // the idle timer gives up.
        conn.close(quinn::VarInt::from_u32(0), b"bye");
        if !acked {
            let _ = tokio::time::timeout(Duration::from_millis(400), endpoint.wait_idle()).await;
        }
    } else {
        let _ = events.send(Event::Disconnected);
    }
}

async fn handle_cmd(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    buf: &mut Vec<u8>,
    cmd: Cmd,
    intentional: &mut bool,
    acked: &mut bool,
) -> bool {
    let msg = match cmd {
        Cmd::Chat(text) => ClientMsg::Chat { text },
        Cmd::Mute(muted) => ClientMsg::Mute { muted },
        Cmd::Deafen(deafened) => ClientMsg::Deafen { deafened },
        Cmd::Join(channel) => ClientMsg::Join { channel },
        Cmd::Leave => ClientMsg::Leave,
        Cmd::Logout => {
            *intentional = true;
            let sent = write_msg(send, &ClientMsg::Logout).await.is_ok();
            let _ = send.finish();
            if sent {
                // Wait for ServerMsg::Left or control-stream EOF (bounded) so
                // CONNECTION_CLOSE cannot race ahead of Logout on slow links.
                *acked = wait_logout_ack(recv, buf).await;
            }
            return false;
        }
    };
    write_msg(send, &msg).await.is_ok()
}

async fn wait_logout_ack(recv: &mut quinn::RecvStream, buf: &mut Vec<u8>) -> bool {
    let mut tmp = [0u8; 512];
    tokio::time::timeout(LOGOUT_ACK_TIMEOUT, async {
        loop {
            loop {
                match decode_server_frame(buf) {
                    Ok(Some((ServerMsg::Left, n))) => {
                        buf.drain(..n);
                        return true;
                    }
                    Ok(Some((_, n))) => {
                        buf.drain(..n);
                    }
                    Ok(None) => break,
                    Err(_) => return false,
                }
            }
            match recv.read(&mut tmp).await {
                Ok(Some(n)) if n > 0 => {
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len() > ryme_proto::MAX_FRAME + 4 {
                        return false;
                    }
                }
                Ok(None) => return true,
                Ok(Some(_)) | Err(_) => return false,
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// `true` when `token` was one of ours. Only the newest outstanding ping
/// changes the displayed milliseconds. An older echo still counts as alive.
fn note_pong(
    clock: std::time::Instant,
    pending: &tokio::sync::watch::Receiver<Vec<u64>>,
    delay: &tokio::sync::watch::Sender<Option<RoundTrip>>,
    token: u64,
) -> bool {
    let newest = {
        let tokens = pending.borrow();
        if !tokens.contains(&token) {
            return false;
        }
        tokens.iter().copied().max().unwrap_or(token)
    };
    let now = clock.elapsed().as_micros() as u64;
    if token > now {
        return false;
    }
    let measured = u32::try_from((now - token) / 1000)
        .unwrap_or(u32::MAX)
        .min(9_999);
    let current = *delay.borrow();
    let sample = if token == newest {
        RoundTrip {
            beat: current
                .map(|sample| sample.beat)
                .unwrap_or(0)
                .wrapping_add(1),
            ms: measured,
        }
    } else if let Some(sample) = current {
        RoundTrip {
            beat: sample.beat.wrapping_add(1),
            ms: sample.ms,
        }
    } else {
        RoundTrip {
            beat: 1,
            ms: measured,
        }
    };
    let _ = delay.send(Some(sample));
    true
}

fn drain(buf: &mut Vec<u8>, events: &Feed, mut on_pong: impl FnMut(u64)) -> bool {
    loop {
        match decode_server_frame(buf) {
            Ok(Some((msg, n))) => {
                buf.drain(..n);
                let event = match msg {
                    ServerMsg::Joined {
                        channel,
                        members,
                        rooms,
                    } => Event::Joined {
                        channel,
                        members: peers(members),
                        rooms,
                    },
                    ServerMsg::PeerJoined {
                        user_id,
                        name,
                        card,
                        muted,
                    } => Event::PeerJoined {
                        user_id,
                        name,
                        card,
                        muted,
                    },
                    ServerMsg::PeerLeft { user_id } => Event::PeerLeft { user_id },
                    ServerMsg::Chat { user_id, text } => Event::Chat { user_id, text },
                    ServerMsg::Past { name, text, mine } => Event::Past { name, text, mine },
                    ServerMsg::Muted { user_id, muted } => Event::Muted { user_id, muted },
                    ServerMsg::Left => Event::Left,
                    ServerMsg::Reject { reason } => Event::Rejected { reason },
                    ServerMsg::Pong { token } => {
                        on_pong(token);
                        continue;
                    }
                    _ => continue,
                };
                if !events.send(event) {
                    return false;
                }
            }
            Ok(None) => return true,
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Server;

    async fn up() -> (u16, [u8; 32], [u8; 32], tokio::task::JoinHandle<()>) {
        let server = Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = server.port();
        let fingerprint = server.fingerprint();
        let pass = server.pass();
        let task = tokio::spawn(async move { server.serve().await });
        (port, fingerprint, pass, task)
    }

    #[test]
    fn a_tls_fingerprint_mismatch_is_a_pin_failure() {
        let tls = rustls::Error::General(crate::identity::FINGERPRINT_MISMATCH.into());
        let wrapped = std::io::Error::new(std::io::ErrorKind::InvalidData, tls);
        assert!(matches!(classify_tls(wrapped), LinkError::Pin));
        assert!(matches!(
            classify_tls(std::io::Error::other("connection reset")),
            LinkError::Unreachable
        ));
        assert!(matches!(
            classify_tls(std::io::Error::other("ryme fingerprint mismatch")),
            LinkError::Unreachable
        ));
    }

    #[test]
    fn a_full_inbox_keeps_the_newest_frame() {
        let inbox = Inbox::new(2);
        inbox.push(vec![1]);
        inbox.push(vec![2]);
        inbox.push(vec![3]);
        assert_eq!(inbox.pop().map(|(_, packet)| packet), Some(vec![2]));
        assert_eq!(inbox.pop().map(|(_, packet)| packet), Some(vec![3]));
    }

    fn invite(port: u16, fingerprint: [u8; 32], pass: [u8; 32]) -> String {
        crate::identity::invite_url("127.0.0.1", port, &fingerprint, &pass)
    }

    #[tokio::test]
    async fn connect_without_a_room_lists_rooms_and_stays_outside() {
        let (port, fingerprint, pass, _task) = up().await;
        let url = invite(port, fingerprint, pass);
        let mut live = connect_room(&url, "Mara", 1, [0; 32], None).await.unwrap();
        assert!(live.channel.is_empty());
        assert!(live.members.is_empty());
        assert_eq!(live.rooms, vec!["Lobby".to_string()]);
        live.link.join("Lobby");
        let joined = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
            .await
            .unwrap()
            .unwrap();
        match joined {
            Event::Joined { channel, rooms, .. } => {
                assert_eq!(channel, "Lobby");
                assert_eq!(rooms, vec!["Lobby".to_string()]);
            }
            other => panic!("expected a join after the room click, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_missing_saved_room_stays_outside() {
        let (port, fingerprint, pass, _task) = up().await;
        let url = invite(port, fingerprint, pass);
        let live = connect_room(&url, "Mara", 1, [0; 32], Some("Room 1"))
            .await
            .unwrap();
        assert!(live.channel.is_empty());
        assert!(live.members.is_empty());
        assert_eq!(live.rooms, vec!["Lobby".to_string()]);
    }

    #[tokio::test]
    async fn join_shows_you_and_a_bad_invite_fails() {
        match connect("nope", "Mara", 1, [0; 32]).await {
            Err(LinkError::Invite) => {}
            Err(err) => panic!("expected a bad invite, got {err:?}"),
            Ok(_) => panic!("bad invite connected"),
        }

        let (port, fingerprint, pass, _task) = up().await;
        let mut bad = fingerprint;
        bad[0] ^= 0xff;
        match connect(&invite(port, bad, pass), "Mara", 1, [0; 32]).await {
            Err(LinkError::Pin) => {}
            Err(err) => panic!("expected a refused pin, got {err:?}"),
            Ok(_) => panic!("wrong fingerprint connected"),
        }
        let url = invite(port, fingerprint, pass);
        let live = connect(&url, "Mara", 1, [0; 32]).await.unwrap();
        assert_eq!(live.channel, "Lobby");
        assert_eq!(live.members.len(), 1);
        assert_eq!(live.members[0].name, "Mara");
        assert_eq!(live.members[0].user_id, live.me);

        let unspecified = crate::identity::invite_url("0.0.0.0", port, &fingerprint, &pass);
        let again = connect(&unspecified, "Mara", 3, [0; 32]).await.unwrap();
        assert_eq!(again.members[0].name, "Mara");
    }

    #[tokio::test]
    async fn a_second_client_is_announced_and_logout_drops_them() {
        let (port, fingerprint, pass, _task) = up().await;
        let url = invite(port, fingerprint, pass);
        let mut mara = connect(&url, "Mara", 1, [0; 32]).await.unwrap();
        let jonas = connect(&url, "Jonas", 2, [0; 32]).await.unwrap();
        assert_eq!(jonas.members.len(), 2);

        let event = tokio::time::timeout(Duration::from_secs(2), mara.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event,
            Event::PeerJoined {
                user_id: jonas.me,
                name: "Jonas".into(),
                card: 2,
                muted: false,
            }
        );

        jonas.link.chat("pushing mid");
        let chat = tokio::time::timeout(Duration::from_secs(2), mara.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            chat,
            Event::Chat {
                user_id: jonas.me,
                text: "pushing mid".into(),
            }
        );

        jonas.link.logout();
        let left = tokio::time::timeout(Duration::from_secs(2), mara.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(left, Event::PeerLeft { user_id: jonas.me });
    }

    async fn send_host_cmd(addr: SocketAddr, key: &[u8; 32], cmd: &str) -> String {
        for _ in 0..50 {
            if let Ok(mut sock) = tokio::net::TcpStream::connect(addr).await {
                sock.write_all(key).await.unwrap();
                sock.write_all(cmd.as_bytes()).await.unwrap();
                sock.write_all(b"\n").await.unwrap();
                let mut reply = String::new();
                sock.read_to_string(&mut reply).await.unwrap();
                return reply.trim().to_string();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("host control did not start");
    }

    #[tokio::test]
    async fn logout_revokes_grant_without_race_at_high_rtt() {
        let identity = crate::identity::Identity::generate().unwrap();
        let door = crate::identity::Door::generate().unwrap();
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host_addr = probe.local_addr().unwrap();
        drop(probe);
        let host_key = door.host;
        let fingerprint = identity.fingerprint;
        let pass = door.pass;
        let server = Server::bind_identity(
            "127.0.0.1:0".parse().unwrap(),
            identity,
            door,
            Some(host_addr),
            None,
        )
        .unwrap();
        let port = server.port();
        tokio::spawn(async move { server.serve().await });

        let direct_url = invite(port, fingerprint, pass);
        let mut observer = connect(&direct_url, "Observer", 2, [0; 32]).await.unwrap();

        let relayed = crate::path::relay(
            SocketAddr::from(([127, 0, 0, 1], port)),
            crate::path::Path {
                delay: Duration::from_millis(120),
                jitter: Duration::ZERO,
                loss: 0.0,
            },
        )
        .await;
        let relayed_url =
            crate::identity::invite_url("127.0.0.1", relayed.port(), &fingerprint, &pass);
        let mara = tokio::time::timeout(
            Duration::from_secs(6),
            connect(&relayed_url, "Mara", 1, [0; 32]),
        )
        .await
        .expect("high-RTT connect timed out")
        .unwrap();
        assert!(!mara.tcp);
        let mara_id = mara.me;
        let mara_resume = mara.resume;

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    observer.events.recv().await,
                    Some(Event::PeerJoined { user_id, .. }) if user_id == mara_id
                ) {
                    break;
                }
            }
        })
        .await
        .expect("observer did not see Mara join");

        assert_eq!(send_host_cmd(host_addr, &host_key, "lock").await, "ok");

        let mut mara_events = mara.events;
        let mara_link = mara.link;
        drop(mara.voice);
        mara_link.logout();
        drop(mara_link);

        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = mara_events.recv().await {
                assert!(
                    !matches!(event, Event::Left | Event::Disconnected),
                    "unexpected logout event: {event:?}"
                );
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "high-RTT logout did not close client session"
        );

        match connect(&direct_url, "Mara", 1, mara_resume).await {
            Err(LinkError::Rejected(reason)) => assert_eq!(reason, "room is locked"),
            Err(err) => panic!("expected room is locked after logout, got {err:?}"),
            Ok(_) => panic!("logout left a reconnect grant on a locked server"),
        }

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    observer.events.recv().await,
                    Some(Event::PeerLeft { user_id }) if user_id == mara_id
                ) {
                    break;
                }
            }
        })
        .await
        .expect("observer did not see Mara leave");
    }

    #[tokio::test]
    async fn logout_exits_quickly_on_lan() {
        let (port, fingerprint, pass, _task) = up().await;
        let url = invite(port, fingerprint, pass);
        let mut mara = connect(&url, "Mara", 1, [0; 32]).await.unwrap();
        let jonas = connect(&url, "Jonas", 2, [0; 32]).await.unwrap();
        let jonas_id = jonas.me;

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(
                    mara.events.recv().await,
                    Some(Event::PeerJoined { user_id, .. }) if user_id == jonas_id
                ) {
                    break;
                }
            }
        })
        .await
        .expect("mara did not see jonas join");

        let mut jonas_events = jonas.events;
        let jonas_link = jonas.link;
        drop(jonas.voice);
        let started = Instant::now();
        jonas_link.logout();
        drop(jonas_link);
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = jonas_events.recv().await {
                assert!(
                    !matches!(event, Event::Left | Event::Disconnected),
                    "unexpected logout event: {event:?}"
                );
            }
        })
        .await;
        let elapsed = started.elapsed();
        assert!(closed.is_ok(), "LAN logout did not close client session");
        eprintln!("LAN logout exit: {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(50),
            "expected fast LAN logout (<10ms typical, <50ms CI bound), took {elapsed:?}"
        );

        let left = tokio::time::timeout(Duration::from_secs(2), mara.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(left, Event::PeerLeft { user_id: jonas_id });
    }

    #[tokio::test]
    async fn a_long_chat_is_refused_and_the_call_stays() {
        let (port, fingerprint, pass, _task) = up().await;
        let url = invite(port, fingerprint, pass);
        let name = "你".repeat(20);
        let mut live = connect(&url, &name, 1, [0; 32]).await.unwrap();
        assert_eq!(live.members[0].name, name);

        live.link.chat("   ");
        let refused = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            refused,
            Event::Rejected {
                reason: "message was not sent".into(),
            }
        );

        live.link.chat("a".repeat(401));
        let again = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(again, Event::Rejected { .. }),
            "a long line dropped the call: {again:?}"
        );

        live.link.chat("still here");
        let chat = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            chat,
            Event::Chat {
                user_id: live.me,
                text: "still here".into(),
            }
        );
    }

    #[tokio::test]
    async fn a_missing_channel_is_refused_and_lobby_stays() {
        let (port, fingerprint, pass, _task) = up().await;
        let url = invite(port, fingerprint, pass);
        let mut live = connect(&url, "Mara", 1, [0; 32]).await.unwrap();
        live.link.join("Nope");
        let refused = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            refused,
            Event::Rejected {
                reason: "no such channel".into(),
            }
        );
        live.link.chat("still here");
        let chat = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            chat,
            Event::Chat {
                user_id: live.me,
                text: "still here".into(),
            }
        );
    }

    #[tokio::test]
    async fn a_host_opened_channel_can_be_joined() {
        let server = Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        server.allow("Ranked");
        let port = server.port();
        let fingerprint = server.fingerprint();
        let pass = server.pass();
        tokio::spawn(async move { server.serve().await });
        let url = invite(port, fingerprint, pass);
        let mut live = connect(&url, "Mara", 1, [0; 32]).await.unwrap();
        live.link.join("Ranked");
        let joined = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
            .await
            .unwrap()
            .unwrap();
        match joined {
            Event::Joined { channel, rooms, .. } => {
                assert_eq!(channel, "Ranked");
                assert_eq!(rooms, vec!["Lobby".to_string(), "Ranked".to_string()]);
            }
            other => panic!("expected the host's channel, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_voice_packet_arrives_with_the_real_speaker() {
        let (port, fingerprint, pass, _task) = up().await;
        let url = invite(port, fingerprint, pass);
        let mara = connect(&url, "Mara", 1, [0; 32]).await.unwrap();
        let jonas = connect(&url, "Jonas", 2, [0; 32]).await.unwrap();

        let packet = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
            speaker: 99,
            seq: 7,
            timestamp: 7 * 480,
            flags: 0,
            payload: vec![1, 2, 3, 4],
        })
        .unwrap();
        mara.voice.send(packet);

        let start = std::time::Instant::now();
        let got = loop {
            if let Some((_, bytes)) = jonas.voice.try_recv() {
                break bytes;
            }
            if start.elapsed() > Duration::from_secs(2) {
                panic!("voice did not arrive");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let voice = ryme_proto::decode_voice(&got).unwrap();
        assert_eq!(voice.speaker, mara.me);
        assert_eq!(voice.seq, 7);
        assert_eq!(voice.payload, vec![1, 2, 3, 4]);
        assert!(mara.voice.try_recv().is_none());
        assert!(!mara.tcp);
    }

    async fn next_delay(delay: &mut tokio::sync::watch::Receiver<Option<RoundTrip>>) -> u32 {
        if let Some(sample) = *delay.borrow() {
            return sample.ms;
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                delay.changed().await.expect("delay watch");
                if let Some(sample) = *delay.borrow_and_update() {
                    return sample.ms;
                }
            }
        })
        .await
        .expect("delay sample")
    }

    #[test]
    fn an_older_pong_keeps_the_newest_round_trip() {
        let clock = std::time::Instant::now() - Duration::from_millis(800);
        let now = clock.elapsed().as_micros() as u64;
        let older = now - 600_000;
        let newer = now - 200_000;
        let (_pending_tx, pending) = tokio::sync::watch::channel(vec![older, newer]);
        let (delay_tx, delay) = tokio::sync::watch::channel(None);
        assert!(note_pong(clock, &pending, &delay_tx, newer));
        let first = (*delay.borrow()).expect("sample");
        assert!(note_pong(clock, &pending, &delay_tx, older));
        let second = (*delay.borrow()).expect("sample");
        assert_eq!(second.ms, first.ms);
        assert!(second.beat > first.beat);
        assert!(!note_pong(clock, &pending, &delay_tx, newer + 5));
        assert_eq!((*delay.borrow()).expect("sample").beat, second.beat);
    }

    #[tokio::test]
    async fn quic_reports_its_own_round_trip() {
        let (port, fingerprint, pass, _task) = up().await;
        let mut live = connect(&invite(port, fingerprint, pass), "Mara", 1, [0; 32])
            .await
            .unwrap();
        assert!(!live.tcp);
        let ms = next_delay(&mut live.delay).await;
        assert!(ms <= 9_999);
    }

    #[tokio::test]
    async fn tcp_echoes_a_round_trip_without_voice() {
        let (port, fingerprint, pass, _task) = up().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut live = connect_tcp(addr, fingerprint, "Mara", 1, pass, [0; 32])
            .await
            .unwrap();
        assert!(live.tcp);
        let ms = next_delay(&mut live.delay).await;
        assert!(ms <= 9_999);
    }

    #[tokio::test]
    async fn tcp_carries_voice_to_and_from_quic() {
        let (port, fingerprint, pass, _task) = up().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let tcp = connect_tcp(addr, fingerprint, "Ear", 2, pass, [0; 32])
            .await
            .unwrap();
        assert!(tcp.tcp);
        let url = invite(port, fingerprint, pass);
        let quic = connect(&url, "Mouth", 1, [0; 32]).await.unwrap();
        assert!(!quic.tcp);

        let from_quic = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
            speaker: 0,
            seq: 3,
            timestamp: 3 * 480,
            flags: 0,
            payload: vec![9, 9],
        })
        .unwrap();
        quic.voice.send(from_quic);
        let heard = wait_voice(&tcp).await;
        let heard = ryme_proto::decode_voice(&heard).unwrap();
        assert_eq!(heard.speaker, quic.me);
        assert_eq!(heard.payload, vec![9, 9]);

        let from_tcp = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
            speaker: 0,
            seq: 4,
            timestamp: 4 * 480,
            flags: 0,
            payload: vec![8, 8],
        })
        .unwrap();
        tcp.voice.send(from_tcp);
        let heard = wait_voice(&quic).await;
        let heard = ryme_proto::decode_voice(&heard).unwrap();
        assert_eq!(heard.speaker, tcp.me);
        assert_eq!(heard.payload, vec![8, 8]);
    }

    #[tokio::test]
    async fn a_tcp_call_moves_when_quic_flows_both_ways() {
        let (port, fingerprint, pass, _task) = up().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut live = connect_tcp(addr, fingerprint, "Mara", 7, pass, [0; 32])
            .await
            .unwrap();
        assert!(live.tcp);
        let link = live.link.clone();
        tokio::spawn(pursue_quic(
            addr,
            fingerprint,
            "Mara".into(),
            7,
            pass,
            None,
            link,
        ));
        let moved = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match live.events.recv().await {
                    Some(Event::Moved { user_id, resume }) => break (user_id, resume),
                    Some(Event::Disconnected) => panic!("the call dropped while moving"),
                    Some(_) => {}
                    None => panic!("events closed"),
                }
            }
        })
        .await
        .expect("quic did not take the call");
        assert_eq!(moved.0, live.me);
        assert_ne!(moved.1, [0; 32]);

        let url = invite(port, fingerprint, pass);
        let mut other = connect(&url, "Jonas", 8, [0; 32]).await.unwrap();
        let packet = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
            speaker: 0,
            seq: 1,
            timestamp: 480,
            flags: 0,
            payload: vec![4, 4],
        })
        .unwrap();
        other.voice.send(packet);
        let heard = ryme_proto::decode_voice(&wait_voice(&live).await).unwrap();
        assert_eq!(heard.payload, vec![4, 4]);

        live.link.chat("still here");
        let chat = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match other.events.recv().await {
                    Some(Event::Chat { user_id, text }) => break (user_id, text),
                    Some(_) => {}
                    None => panic!("events closed"),
                }
            }
        })
        .await
        .expect("chat");
        assert_eq!(chat.0, moved.0);
        assert_eq!(chat.1, "still here");
    }

    /// A TCP caller and somebody who watches, with a QUIC path that is 50 ms
    /// away. The move then takes long enough for things to happen in it.
    struct Moving {
        caller: Live,
        watcher: Live,
        quic: SocketAddr,
        fingerprint: [u8; 32],
        pass: [u8; 32],
        _server: tokio::task::JoinHandle<()>,
    }

    impl Moving {
        async fn start() -> Self {
            let (port, fingerprint, pass, _server) = up().await;
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            let path = crate::path::Path {
                delay: Duration::from_millis(50),
                jitter: Duration::ZERO,
                loss: 0.0,
            };
            let quic = crate::path::relay(addr, path).await;
            let url = invite(port, fingerprint, pass);
            let watcher = connect(&url, "Jonas", 8, [0; 32]).await.unwrap();
            let caller = connect_tcp(addr, fingerprint, "Mara", 7, pass, [0; 32])
                .await
                .unwrap();
            Self {
                caller,
                watcher,
                quic,
                fingerprint,
                pass,
                _server,
            }
        }

        fn go(&self) {
            tokio::spawn(pursue_quic(
                self.quic,
                self.fingerprint,
                "Mara".into(),
                7,
                self.pass,
                None,
                self.caller.link.clone(),
            ));
        }

        /// Everything the caller was told up to the move, and a little after it.
        async fn moved(&mut self) -> Vec<Event> {
            let mut seen = Vec::new();
            let wait = async {
                loop {
                    let event = self.caller.events.recv().await.expect("events closed");
                    assert_ne!(event, Event::Disconnected, "the call dropped");
                    let moved = matches!(event, Event::Moved { .. });
                    seen.push(event);
                    if moved {
                        break;
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("the call did not move");
            tokio::time::sleep(Duration::from_millis(300)).await;
            while let Ok(event) = self.caller.events.try_recv() {
                seen.push(event);
            }
            seen
        }
    }

    #[tokio::test]
    async fn a_muted_caller_is_never_open_during_the_move() {
        let mut call = Moving::start().await;
        call.caller.link.mute(true);
        call.caller.link.deafen(true);
        tokio::time::sleep(Duration::from_millis(100)).await;
        while call.watcher.events.try_recv().is_ok() {}
        call.go();
        call.moved().await;
        let mut arrivals = Vec::new();
        while let Ok(event) = call.watcher.events.try_recv() {
            match event {
                Event::PeerJoined { muted, .. } | Event::Muted { muted, .. } => {
                    arrivals.push(muted)
                }
                _ => {}
            }
        }
        assert_eq!(arrivals, [true], "the others saw the caller open");
        // Deafened as well: nothing is sent to this caller.
        let packet = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
            speaker: 0,
            seq: 1,
            timestamp: 480,
            flags: 0,
            payload: vec![4, 4],
        });
        call.watcher.voice.send(packet.unwrap());
        tokio::time::sleep(Duration::from_millis(200)).await;
        let heard = std::iter::from_fn(|| call.caller.voice.try_recv());
        let heard = heard.filter(|(_, packet)| ryme_proto::voice_ok(packet));
        assert_eq!(heard.count(), 0, "a deafened caller was sent voice");
    }

    #[tokio::test]
    async fn speech_and_chat_go_on_through_the_move() {
        let mut call = Moving::start().await;
        call.go();
        let voice = call.caller.voice.clone();
        let link = call.caller.link.clone();
        let over = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&over);
        let talking = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            let mut seq = 0u32;
            while !stop.load(Ordering::Relaxed) {
                tick.tick().await;
                let packet = ryme_proto::VoicePacket {
                    speaker: 0,
                    seq,
                    timestamp: seq * 960,
                    flags: 0,
                    payload: vec![1; 40],
                };
                voice.send(ryme_proto::encode_voice(&packet).unwrap());
                // The server takes 30 control frames a second.
                if seq % 4 == 0 {
                    link.chat(format!("{seq}"));
                }
                seq += 1;
            }
            seq
        });
        call.moved().await;
        over.store(true, Ordering::Relaxed);
        let sent = talking.await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut heard = Vec::new();
        while let Some((_, packet)) = call.watcher.voice.try_recv() {
            if let Ok(packet) = ryme_proto::decode_voice(&packet) {
                heard.push(packet.seq);
            }
        }
        let lost: Vec<u32> = (0..sent).filter(|seq| !heard.contains(seq)).collect();
        assert!(
            lost.is_empty(),
            "of {sent} frames these were lost: {lost:?}"
        );
        let mut lines = Vec::new();
        while let Ok(event) = call.watcher.events.try_recv() {
            if let Event::Chat { text, .. } = event {
                lines.push(text.parse::<u32>().unwrap());
            }
        }
        let said: Vec<u32> = (0..sent).step_by(4).collect();
        assert_eq!(lines, said);
    }

    #[tokio::test]
    async fn the_history_is_shown_once_when_a_call_moves() {
        let mut call = Moving::start().await;
        call.watcher.link.chat("one");
        call.caller.link.chat("two");
        tokio::time::sleep(Duration::from_millis(200)).await;
        call.go();
        let mut lines = Vec::new();
        for event in call.moved().await {
            match event {
                Event::Chat { text, .. } | Event::Past { text, .. } => lines.push(text),
                _ => {}
            }
        }
        lines.sort_unstable();
        assert_eq!(lines, ["one", "two"]);
    }

    /// Losing the race with the hang-up button must not leave a seat behind.
    #[tokio::test]
    async fn hanging_up_during_the_move_empties_the_seat() {
        for wait in [150u64, 250, 350, 450] {
            let mut call = Moving::start().await;
            call.go();
            tokio::time::sleep(Duration::from_millis(wait)).await;
            call.caller.link.logout();
            drop(call.caller);
            tokio::time::sleep(Duration::from_millis(700)).await;
            let mut there = 0i32;
            while let Ok(event) = call.watcher.events.try_recv() {
                match event {
                    Event::PeerJoined { .. } => there += 1,
                    Event::PeerLeft { .. } => there -= 1,
                    _ => {}
                }
            }
            assert_eq!(there, 0, "logout after {wait} ms left somebody behind");
        }
    }

    #[tokio::test]
    async fn leaving_on_tcp_is_not_undone_when_quic_connects() {
        let (port, fingerprint, pass, _task) = up().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut live = connect_tcp(addr, fingerprint, "Mara", 7, pass, [0; 32])
            .await
            .unwrap();
        live.link.leave();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(live.events.recv().await, Some(Event::Left)) {
                    break;
                }
            }
        })
        .await
        .expect("left");
        let link = live.link.clone();
        tokio::spawn(pursue_quic(
            addr,
            fingerprint,
            "Mara".into(),
            7,
            pass,
            None,
            link,
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match live.events.recv().await {
                    Some(Event::Moved { .. }) => break,
                    Some(Event::Joined { .. }) => panic!("promotion put the caller back in a room"),
                    Some(Event::Disconnected) => panic!("the call dropped"),
                    Some(_) => {}
                    None => panic!("events closed"),
                }
            }
        })
        .await
        .expect("move");
        let url = invite(port, fingerprint, pass);
        let other = connect(&url, "Jonas", 8, [0; 32]).await.unwrap();
        let packet = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
            speaker: 0,
            seq: 1,
            timestamp: 480,
            flags: 0,
            payload: vec![4, 4],
        })
        .unwrap();
        other.voice.send(packet);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(live.voice.try_recv().is_none());
    }

    #[tokio::test]
    async fn a_failed_quic_attempt_leaves_the_tcp_call_up() {
        let (port, fingerprint, pass, _task) = up().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut live = connect_tcp(addr, fingerprint, "Mara", 9, pass, [0; 32])
            .await
            .unwrap();
        let link = live.link.clone();
        tokio::spawn(pursue_quic(
            SocketAddr::from(([127, 0, 0, 1], 1)),
            fingerprint,
            "Mara".into(),
            9,
            pass,
            None,
            link,
        ));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!matches!(live.events.try_recv(), Ok(Event::Disconnected)));
        let url = invite(port, fingerprint, pass);
        let mut other = connect(&url, "Jonas", 10, [0; 32]).await.unwrap();
        live.link.chat("still here");
        let chat = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match other.events.recv().await {
                    Some(Event::Chat { text, .. }) => break text,
                    Some(_) => {}
                    None => panic!("events closed"),
                }
            }
        })
        .await
        .expect("chat");
        assert_eq!(chat, "still here");
    }

    #[tokio::test]
    async fn tcp_callers_keep_a_recent_voice_frame() {
        let (port, fingerprint, pass, _task) = up().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mouth = connect_tcp(addr, fingerprint, "Mouth", 1, pass, [0; 32])
            .await
            .unwrap();
        let ear = connect_tcp(addr, fingerprint, "Ear", 2, pass, [0; 32])
            .await
            .unwrap();
        let last = 200u32;
        let mut heard = 0u32;
        for seq in 1..=last {
            let packet = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
                speaker: 0,
                seq,
                timestamp: seq.wrapping_mul(480),
                flags: 0,
                payload: vec![1, 2, 3, 4],
            })
            .unwrap();
            mouth.voice.send(packet);
            while let Some((_, bytes)) = ear.voice.try_recv() {
                let voice = ryme_proto::decode_voice(&bytes).unwrap();
                heard = heard.max(voice.seq);
            }
            if seq % 10 == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if let Some((_, bytes)) = ear.voice.try_recv() {
                let voice = ryme_proto::decode_voice(&bytes).unwrap();
                heard = heard.max(voice.seq);
                if heard + 15 >= last {
                    break;
                }
            } else {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        assert!(
            heard + 15 >= last,
            "newest voice heard was {heard}, sent {last}"
        );
    }

    /// People whose network blocks UDP over a 100 ms RTT path (50 ms one-way
    /// via in-process TCP relay). Runs continuously in CI without root/netem.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn far_tcp_voice_keeps_up() {
        let (port, fingerprint, pass, _task) = up().await;
        let server_addr = SocketAddr::from(([127, 0, 0, 1], port));
        let relayed = crate::path::tcp_relay(
            server_addr,
            crate::path::TcpChaosPath {
                delay: Duration::from_millis(50),
                jitter: Duration::ZERO,
                loss: 0.0,
                stall_every: None,
                stall_len: Duration::ZERO,
            },
        )
        .await;
        let ear = connect_tcp(relayed, fingerprint, "Ear", 100, pass, [0; 32])
            .await
            .unwrap();
        let mut mouths = Vec::new();
        for id in 0..4 {
            let mouth = connect_tcp(relayed, fingerprint, "Mouth", id + 1, pass, [0; 32]);
            mouths.push(mouth.await.unwrap());
        }
        // Let the relay's 250 ms handshake warmup expire before timing voice.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let clock = std::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        let mut late = Vec::new();
        for seq in 0..250u32 {
            tick.tick().await;
            for mouth in &mouths {
                let packet = ryme_proto::VoicePacket {
                    speaker: 0,
                    seq,
                    timestamp: clock.elapsed().as_micros() as u32,
                    flags: 0,
                    payload: vec![0; 160],
                };
                mouth.voice.send(ryme_proto::encode_voice(&packet).unwrap());
            }
            while let Some((_, packet)) = ear.voice.try_recv() {
                let sent = ryme_proto::decode_voice(&packet).unwrap().timestamp;
                late.push((clock.elapsed().as_micros() as u32).saturating_sub(sent) / 1_000);
            }
        }
        let drain_until = std::time::Instant::now() + Duration::from_millis(350);
        while std::time::Instant::now() < drain_until {
            while let Some((_, packet)) = ear.voice.try_recv() {
                let sent = ryme_proto::decode_voice(&packet).unwrap().timestamp;
                late.push((clock.elapsed().as_micros() as u32).saturating_sub(sent) / 1_000);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!late.is_empty(), "no voice packets arrived over far TCP");
        late.sort_unstable();
        let expected = 250 * 4;
        let share = late.len() * 100 / expected;
        let p50 = late[late.len() / 2];
        let p99 = late[(late.len() * 99 / 100).min(late.len() - 1)];
        println!("far tcp (100ms RTT): {share}% arrived, p50 {p50} ms, p99 {p99} ms");
        assert!(share >= 98, "only {share}% arrived");
        assert!(p99 < 250, "far tcp p99 too high: {p99} ms (p50 {p50} ms)");
    }

    /// A stalled/unreadable TCP client whose kernel receive window fills up
    /// must never block voice or control delivery to healthy roommates.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stalled_tcp_client_never_blocks_healthy_roommates() {
        let (port, fingerprint, pass, _task) = up().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));

        let mut h1 = connect_tcp(addr, fingerprint, "H1", 1, pass, [0; 32])
            .await
            .unwrap();
        let h2 = connect_tcp(addr, fingerprint, "H2", 2, pass, [0; 32])
            .await
            .unwrap();
        let h3 = connect_tcp(addr, fingerprint, "H3", 3, pass, [0; 32])
            .await
            .unwrap();

        // Raw TLS/TCP client that joins Lobby and then stops reading forever.
        let mut stalled_stream = dial_tcp(addr, fingerprint).await.unwrap();
        let mut acc = Vec::new();
        write_control(
            &mut stalled_stream,
            &ClientMsg::Hello {
                name: "Stalled".into(),
                card: 4,
                pass,
                resume: [0; 32],
            },
        )
        .await
        .unwrap();
        let _ = read_control(&mut stalled_stream, &mut acc).await.unwrap();
        write_control(
            &mut stalled_stream,
            &ClientMsg::Join {
                channel: "Lobby".into(),
            },
        )
        .await
        .unwrap();
        let _ = read_control(&mut stalled_stream, &mut acc).await.unwrap();
        // Hold `stalled_stream` open without ever calling read() again.

        // Blast large voice frames to saturate `stalled_stream`'s kernel buffer.
        let clock = std::time::Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(5));
        let mut latencies_ms = Vec::new();
        let mut h2_from_h3 = 0usize;
        let mut h1_from_h2 = 0usize;
        let total = 200u32;
        for seq in 0..total {
            tick.tick().await;
            let now_us = clock.elapsed().as_micros() as u32;
            let pkt = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
                speaker: 0,
                seq,
                timestamp: now_us,
                flags: 0,
                payload: vec![0x5A; 400],
            })
            .unwrap();
            h2.voice.send(pkt.clone());
            h3.voice.send(pkt);
            while let Some((_, raw)) = h1.voice.try_recv() {
                let v = ryme_proto::decode_voice(&raw).unwrap();
                if v.speaker == h2.me {
                    h1_from_h2 += 1;
                    latencies_ms.push(
                        (clock.elapsed().as_micros() as u32).saturating_sub(v.timestamp) / 1_000,
                    );
                }
            }
            while let Some((_, raw)) = h2.voice.try_recv() {
                let v = ryme_proto::decode_voice(&raw).unwrap();
                if v.speaker == h3.me {
                    h2_from_h3 += 1;
                }
            }
        }
        let drain_until = std::time::Instant::now() + Duration::from_millis(200);
        while std::time::Instant::now() < drain_until {
            while let Some((_, raw)) = h1.voice.try_recv() {
                let v = ryme_proto::decode_voice(&raw).unwrap();
                if v.speaker == h2.me {
                    h1_from_h2 += 1;
                    latencies_ms.push(
                        (clock.elapsed().as_micros() as u32).saturating_sub(v.timestamp) / 1_000,
                    );
                }
            }
            while let Some((_, raw)) = h2.voice.try_recv() {
                let v = ryme_proto::decode_voice(&raw).unwrap();
                if v.speaker == h3.me {
                    h2_from_h3 += 1;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Control plane between healthy clients must also stay instantaneous.
        let chat_start = std::time::Instant::now();
        h2.link.chat("still-fast");
        let saw_chat = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                match h1.events.recv().await {
                    Some(Event::Chat { text, .. }) if text == "still-fast" => return true,
                    Some(_) => {}
                    None => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(saw_chat, "stalled TCP client blocked healthy control/chat");
        let chat_ms = chat_start.elapsed().as_millis();

        latencies_ms.sort_unstable();
        let p99 = latencies_ms
            .get((latencies_ms.len() * 99 / 100).min(latencies_ms.len().saturating_sub(1)))
            .copied()
            .unwrap_or(u32::MAX);
        eprintln!(
            "slow-TCP isolation: h1_from_h2={h1_from_h2}/{total} h2_from_h3={h2_from_h3}/{total} p99={p99}ms chat={chat_ms}ms"
        );
        assert!(
            h1_from_h2 >= (total as usize * 90) / 100,
            "stalled TCP client hurt healthy voice delivery: {h1_from_h2}/{total}"
        );
        assert!(
            h2_from_h3 >= (total as usize * 90) / 100,
            "stalled TCP client hurt healthy voice delivery: {h2_from_h3}/{total}"
        );
        assert!(
            p99 < 150,
            "stalled TCP client caused latency spike: p99={p99}ms"
        );

        drop(stalled_stream);
        h1.link.logout();
        h2.link.logout();
        h3.link.logout();
    }

    async fn wait_voice(live: &Live) -> Vec<u8> {
        let start = std::time::Instant::now();
        loop {
            if let Some((_, bytes)) = live.voice.try_recv() {
                return bytes;
            }
            if start.elapsed() > Duration::from_secs(2) {
                panic!("voice did not arrive");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The first address takes packets and never answers, as an IPv6 route
    /// that leads nowhere does. One after the other, this took four seconds.
    #[tokio::test]
    async fn an_address_that_leads_nowhere_does_not_hold_up_the_join() {
        let (port, fingerprint, _pass, _task) = up().await;
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nowhere = silent.local_addr().unwrap();
        let _udp = std::net::UdpSocket::bind(nowhere).unwrap();
        let good = SocketAddr::from(([127, 0, 0, 1], port));

        let start = Instant::now();
        let opened = open_first(vec![nowhere, good], fingerprint).await;
        let (addr, _) = opened.expect("the good address");
        assert_eq!(addr, good);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn the_next_address_is_tried_at_once_when_one_refuses() {
        let (port, fingerprint, _pass, _task) = up().await;
        let good = SocketAddr::from(([127, 0, 0, 1], port));
        // Another certificate. It must not win, and it must not end the search.
        let (other, _, _, _other) = up().await;
        let wrong = SocketAddr::from(([127, 0, 0, 1], other));

        let start = Instant::now();
        let opened = open_first(vec![wrong, good], fingerprint).await;
        assert_eq!(opened.expect("the good address").0, good);
        assert!(start.elapsed() < NEXT_ADDRESS, "{:?}", start.elapsed());

        let none = open_first(vec![wrong], fingerprint).await;
        assert_eq!(none.err(), Some(LinkError::Pin));
        assert_eq!(
            open_first(Vec::new(), fingerprint).await.err(),
            Some(LinkError::Unreachable)
        );
    }

    #[test]
    fn a_line_said_during_a_move_is_shown_and_an_old_one_is_not() {
        let (tx, mut rx) = unbounded_channel();
        let feed = Feed::new(tx, "Lobby".into());
        let joined = |channel: &str| Event::Joined {
            channel: channel.into(),
            members: Vec::new(),
            rooms: Vec::new(),
        };
        let past = |text: &str| Event::Past {
            name: "Jonas".into(),
            text: text.into(),
            mine: false,
        };
        let chat = |text: &str| Event::Chat {
            user_id: 1,
            text: text.into(),
        };
        let mut lines = |events: Vec<Event>| {
            for event in events {
                assert!(feed.send(event));
            }
            let mut lines = Vec::new();
            while let Ok(event) = rx.try_recv() {
                if let Event::Past { text, .. } | Event::Chat { text, .. } = event {
                    lines.push(text);
                }
            }
            lines
        };
        assert_eq!(lines(vec![past("1"), chat("2")]), ["1", "2"]);
        // "3" was said while the call was between the two connections.
        let moved = vec![joined("Lobby"), past("1"), past("2"), past("3"), chat("4")];
        assert_eq!(lines(moved), ["3", "4"]);
        // Asking for the same room again brings no history.
        assert_eq!(lines(vec![joined("Lobby"), chat("5")]), ["5"]);
        assert_eq!(lines(vec![joined("Ranked"), past("a")]), ["a"]);
        assert_eq!(lines(vec![Event::Left, joined("Ranked"), past("a")]), ["a"]);
    }

    /// Control and voice share one loop. A control stream nobody reads only
    /// fills a buffer, so writing to it does not hold up the voice.
    #[tokio::test]
    async fn a_control_stream_that_is_not_read_does_not_stop_voice() {
        let identity = crate::identity::Identity::generate().unwrap();
        let fingerprint = identity.fingerprint;
        let cert = rustls::pki_types::CertificateDer::from(identity.cert_der);
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(identity.key_der);
        let mut config = quinn::ServerConfig::with_single_cert(vec![cert], key.into()).unwrap();
        config.transport_config(Arc::new(crate::transport::quic()));
        let server = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = server.local_addr().unwrap().port();
        let deaf = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let mut buf = vec![0; 2048];
            let n = recv.read(&mut buf).await.unwrap().unwrap();
            let (probe, _) = ryme_proto::decode_client_frame(&buf[..n]).unwrap().unwrap();
            let ClientMsg::Probe { nonce, .. } = probe else {
                panic!("expected a probe, got {probe:?}");
            };
            let answer = |msg| ryme_proto::encode_server(&msg).unwrap();
            let ack = answer(ServerMsg::ProbeAck { nonce });
            send.write_all(&ack).await.unwrap();
            let echo = conn.read_datagram().await.unwrap();
            conn.send_datagram(echo).unwrap();
            let welcome = answer(ServerMsg::Welcome {
                user_id: 1,
                resume: [1; 32],
                rooms: Vec::new(),
            });
            send.write_all(&welcome).await.unwrap();
            // The stream stays open and is never read again.
            let mut heard = 0;
            while let Ok(Ok(packet)) =
                tokio::time::timeout(Duration::from_millis(500), conn.read_datagram()).await
            {
                heard += u32::from(ryme_proto::voice_ok(&packet));
            }
            drop((send, recv));
            heard
        });
        let url = invite(port, fingerprint, [0; 32]);
        let live = connect_room(&url, "Mara", 1, [0; 32], None).await.unwrap();
        assert!(!live.tcp);
        for seq in 0..50 {
            // Far more than the 30 a second the server lets through.
            for _ in 0..4 {
                live.link.chat("x".repeat(400));
            }
            let packet = ryme_proto::VoicePacket {
                speaker: 0,
                seq,
                timestamp: seq * 960,
                flags: 0,
                payload: vec![1; 40],
            };
            live.voice.send(ryme_proto::encode_voice(&packet).unwrap());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(deaf.await.unwrap(), 50);
    }

    #[test]
    fn the_local_socket_matches_the_address_family() {
        assert_eq!(bind_for(SocketAddr::from(([127, 0, 0, 1], 1))), "0.0.0.0:0");
        assert_eq!(
            bind_for(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 1))),
            "[::]:0"
        );
    }

    #[test]
    fn a_literal_keeps_its_family_and_an_unspecified_host_is_local() {
        let v4 = resolve_addresses("127.0.0.1", 1542).unwrap();
        assert!(v4.iter().all(|addr| addr.is_ipv4()));
        let local = resolve_addresses("0.0.0.0", 1542).unwrap();
        assert_eq!(local, vec![SocketAddr::from(([127, 0, 0, 1], 1542))]);
    }

    #[tokio::test]
    async fn a_retired_invite_is_refused_and_a_resume_replaces_the_session() {
        let (port, fingerprint, pass, _task) = up().await;
        let url = invite(port, fingerprint, pass);
        let mut bad = pass;
        bad[0] ^= 0xff;
        let retired = crate::identity::invite_url("127.0.0.1", port, &fingerprint, &bad);
        match connect(&retired, "Mara", 1, [0; 32]).await {
            Err(LinkError::Rejected(reason)) => assert_eq!(reason, "invite was retired"),
            Err(err) => panic!("expected a retired invite, got {err:?}"),
            Ok(_) => panic!("a retired invite was admitted"),
        }

        let first = connect(&url, "Mara", 4, [0; 32]).await.unwrap();
        let second = connect(&url, "Mara", 4, first.resume).await.unwrap();
        assert_eq!(second.me, first.me);
        assert_ne!(second.resume, first.resume);
    }

    async fn voice_holds(mut live: Live, frames_per_sec: u64, secs: u64) -> Result<Live, Duration> {
        let packet = ryme_proto::encode_voice(&ryme_proto::VoicePacket {
            speaker: 0,
            seq: 1,
            timestamp: 480,
            flags: 0,
            payload: vec![1, 2, 3, 4],
        })
        .unwrap();
        let start = std::time::Instant::now();
        let gap = Duration::from_nanos(1_000_000_000 / frames_per_sec.max(1));
        let stop = Duration::from_secs(secs);
        while start.elapsed() < stop {
            if let Ok(Event::Disconnected) = live.events.try_recv() {
                return Err(start.elapsed());
            }
            live.voice.send(packet.clone());
            tokio::time::sleep(gap).await;
        }
        if let Ok(Event::Disconnected) = live.events.try_recv() {
            return Err(start.elapsed());
        }
        Ok(live)
    }

    #[tokio::test]
    async fn tcp_voice_at_speaking_rate_stays_up() {
        let (port, fingerprint, pass, _task) = up().await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let live = connect_tcp(addr, fingerprint, "Mara", 1, pass, [0; 32])
            .await
            .unwrap();
        let live = match voice_holds(live, 100, 3).await {
            Ok(live) => live,
            Err(after) => panic!("tcp voice at 100/s dropped after {after:?}"),
        };
        let mut live = match voice_holds(live, 200, 3).await {
            Ok(live) => live,
            Err(after) => panic!("tcp voice at 200/s dropped after {after:?}"),
        };
        live.link.chat("still here");
        let chat = tokio::time::timeout(Duration::from_secs(2), live.events.recv())
            .await
            .expect("chat after a fast voice stream")
            .expect("session ended");
        assert!(matches!(chat, Event::Chat { .. }), "got {chat:?}");
    }
}
