//! How the sockets are set up for voice.
//!
//! A file transfer answers a lost packet by sending slower. Voice cannot: it is
//! made at a fixed rate, so a smaller window only makes it wait and arrive late.
//! The codec already caps the rate, so the window here stays where it is and a
//! lost packet is only a lost packet.

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{Controller, ControllerFactory};

/// Bytes in flight. A full room of 32 talking at once over a 300 ms round trip
/// needs about 100 KB.
const WINDOW: u64 = 256 * 1024;

/// Voice waiting for the socket. When this is full the oldest frame goes.
const DATAGRAM_QUEUE: usize = 16 * 1024;

#[derive(Clone)]
struct Steady;

impl Controller for Steady {
    fn on_congestion_event(&mut self, _: Instant, _: Instant, _: bool, _: u64) {}

    fn on_mtu_update(&mut self, _: u16) {}

    fn window(&self) -> u64 {
        WINDOW
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        WINDOW
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

impl ControllerFactory for Steady {
    fn build(self: Arc<Self>, _: Instant, _: u16) -> Box<dyn Controller> {
        Box::new(Steady)
    }
}

pub fn quic() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport.congestion_controller_factory(Arc::new(Steady));
    // A call uses one stream. The defaults let one connection open hundreds and
    // hold megabytes for each before it has even said hello.
    transport.max_concurrent_bidi_streams(1u32.into());
    transport.max_concurrent_uni_streams(0u32.into());
    transport.stream_receive_window(quinn::VarInt::from_u32(128 * 1024));
    transport.datagram_receive_buffer_size(Some(256 * 1024));
    transport.datagram_send_buffer_size(DATAGRAM_QUEUE);
    // A lost first packet is tried again after three of these. The default
    // waits a full second, and the call then starts on TCP instead.
    transport.initial_rtt(Duration::from_millis(100));
    // Nothing is sent again when voice is lost, so an answer to every second
    // packet is work for nothing. One for every ten, or after the usual 25 ms,
    // is enough to notice a dead path and to measure the round trip.
    let mut acks = quinn::AckFrequencyConfig::default();
    acks.ack_eliciting_threshold(10u32.into());
    transport.ack_frequency_config(Some(acks));
    // Mute, a left channel, and a missing microphone send no voice. A keepalive
    // inside the idle window is what keeps that session connected. A process
    // that died without a close still leaves the lobby, but only for this long.
    transport.keep_alive_interval(Some(Duration::from_secs(4)));
    transport.max_idle_timeout(Some(Duration::from_secs(15).try_into().unwrap()));
    transport
}

/// DSCP Expedited Forwarding (EF, PHB 46 << 2) for low-latency voice packets.
const DSCP_EF: i32 = 0xB8;

/// Keep unsent voice out of the kernel, where it cannot be dropped once it is
/// late.
///
/// Only bytes that have not been sent are limited. Limiting the whole send
/// buffer also limits what is on the way to the other side, and a path of
/// 100 ms then carries about eight frames at a time.
pub fn limit_unsent(stream: &tokio::net::TcpStream) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::io::AsRawFd;
        unsafe extern "C" {
            fn setsockopt(fd: i32, level: i32, name: i32, value: *const u8, len: u32) -> i32;
        }
        const IPPROTO_TCP: i32 = 6;
        #[cfg(target_os = "linux")]
        const TCP_NOTSENT_LOWAT: i32 = 25;
        #[cfg(target_os = "macos")]
        const TCP_NOTSENT_LOWAT: i32 = 0x201;
        let bytes: i32 = 4096;
        let _ = unsafe {
            setsockopt(
                stream.as_raw_fd(),
                IPPROTO_TCP,
                TCP_NOTSENT_LOWAT,
                (&bytes as *const i32).cast(),
                4,
            )
        };
    }
    // Windows has no such limit and keeps its own small default buffer.
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = stream;
}

/// Mark a TCP voice socket with DSCP EF (`0xB8`) on a best-effort basis.
pub fn set_dscp_ef_tcp(stream: &tokio::net::TcpStream) {
    let is_ipv6 = stream.local_addr().is_ok_and(|addr| addr.is_ipv6());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::io::AsRawFd;
        set_dscp_ef_fd(stream.as_raw_fd(), is_ipv6);
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        set_dscp_ef_socket(stream.as_raw_socket() as usize, is_ipv6);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let _ = (stream, is_ipv6);
}

/// Mark a UDP voice socket with DSCP EF (`0xB8`) on a best-effort basis.
pub fn set_dscp_ef_udp(socket: &std::net::UdpSocket) {
    let is_ipv6 = socket.local_addr().is_ok_and(|addr| addr.is_ipv6());
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::io::AsRawFd;
        set_dscp_ef_fd(socket.as_raw_fd(), is_ipv6);
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        set_dscp_ef_socket(socket.as_raw_socket() as usize, is_ipv6);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let _ = (socket, is_ipv6);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn set_dscp_ef_fd(fd: i32, is_ipv6: bool) {
    unsafe extern "C" {
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const u8, len: u32) -> i32;
    }
    const IPPROTO_IP: i32 = 0;
    const IPPROTO_IPV6: i32 = 41;
    #[cfg(target_os = "linux")]
    const IP_TOS: i32 = 1;
    #[cfg(target_os = "macos")]
    const IP_TOS: i32 = 3;
    #[cfg(target_os = "linux")]
    const IPV6_TCLASS: i32 = 67;
    #[cfg(target_os = "macos")]
    const IPV6_TCLASS: i32 = 36;
    let tos = DSCP_EF;
    unsafe {
        if is_ipv6 {
            let _ = setsockopt(
                fd,
                IPPROTO_IPV6,
                IPV6_TCLASS,
                (&tos as *const i32).cast(),
                4,
            );
        }
        let _ = setsockopt(fd, IPPROTO_IP, IP_TOS, (&tos as *const i32).cast(), 4);
    }
}

#[cfg(windows)]
fn set_dscp_ef_socket(socket: usize, is_ipv6: bool) {
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn setsockopt(socket: usize, level: i32, name: i32, value: *const u8, len: i32) -> i32;
    }
    const IPPROTO_IP: i32 = 0;
    const IP_TOS: i32 = 3;
    const IPPROTO_IPV6: i32 = 41;
    const IPV6_TCLASS: i32 = 39;
    let tos = DSCP_EF;
    unsafe {
        if is_ipv6 {
            let _ = setsockopt(
                socket,
                IPPROTO_IPV6,
                IPV6_TCLASS,
                (&tos as *const i32).cast(),
                4,
            );
        }
        let _ = setsockopt(socket, IPPROTO_IP, IP_TOS, (&tos as *const i32).cast(), 4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dscp_ef_helpers_succeed_on_loopback_udp() {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        set_dscp_ef_udp(&udp);
        if let Ok(udp6) = std::net::UdpSocket::bind("[::1]:0") {
            set_dscp_ef_udp(&udp6);
        }
    }

    #[tokio::test]
    async fn dscp_ef_helper_succeeds_on_loopback_tcp() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, server) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let client = client.unwrap();
        let (server, _) = server.unwrap();
        set_dscp_ef_tcp(&client);
        set_dscp_ef_tcp(&server);
    }
}
