/// The published release. The crate version stays 0.1.0; the client compares
/// this tag with GitHub.
pub const RELEASE: &str = "0.1.49";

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
pub use server::Server;
pub use session::admin_addr;
pub use sums::{sign_sums, verify_sums};

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("{0}")]
    Message(String),
}
