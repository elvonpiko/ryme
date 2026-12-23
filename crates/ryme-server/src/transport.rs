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
    // Mute, a left channel, and a missing microphone send no voice. A keepalive
    // inside the idle window is what keeps that session connected. A process
    // that died without a close still leaves the lobby, but only for this long.
    transport.keep_alive_interval(Some(Duration::from_secs(4)));
    transport.max_idle_timeout(Some(Duration::from_secs(15).try_into().unwrap()));
    transport
}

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
