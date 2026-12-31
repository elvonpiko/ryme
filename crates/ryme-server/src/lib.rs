/// The published release. The crate version stays 0.1.0; the client compares
/// this tag with GitHub.
pub const RELEASE: &str = "0.1.51";

mod hub;
mod identity;
mod link;
mod queue;
mod server;
mod session;
mod sums;
mod transport;

#[cfg(test)]
mod net_test;
#[cfg(test)]
mod path;

pub use identity::{client_config, Door, Identity};
pub use link::{
    connect, connect_room, connect_tcp_invite, probe_invite, Event, HandshakeReport, Link,
    LinkError, Live, Peer, RoundTrip, VoicePipe, VoiceQueue,
};
pub use server::{format_health_json, HealthHandle, Server};
pub use session::admin_addr;
pub use sums::{sign_sums, verify_sums};

/// Best-effort resident set size in KiB from Linux `/proc/self/status`.
/// Returns `0` on non-Linux platforms or when unavailable.
pub fn rss_kb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|text| parse_vm_rss_kb(&text))
            .unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_vm_rss_kb(status: &str) -> Option<u64> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("{0}")]
    Message(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vm_rss_from_proc_status() {
        let sample = "Name:\tryme-server\nVmPeak:\t12345 kB\nVmRSS:\t  4321 kB\n";
        assert_eq!(parse_vm_rss_kb(sample), Some(4321));
        assert_eq!(parse_vm_rss_kb("Name:\tryme-server\n"), None);
    }
}
