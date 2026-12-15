//! The Talkee device mesh: many devices, each paired with the others it talks to.
//!
//! * [`identity`]: who this device is (a stable id, a name, a kind, what it can do).
//! * [`peers`]: the devices this one is paired with, one key per pair, and pending invites.
//! * [`wire`]: the link between two devices: a mutual challenge/response over the pair's key, then
//!   AES-256-GCM frames carrying JSON requests and responses with ids.
//! * [`files`]: sending files between devices (offer, chunks, done), resumable and checked.
//! * [`node`]: serving requests ([`node::serve`]) and making them ([`node::Client`]).
//!
//! No platform code: the store decides how secrets are protected on each OS.
#![forbid(unsafe_code)]

pub mod clip;
pub mod files;
pub mod identity;
pub mod node;
pub mod peers;
pub mod share;
pub mod wire;

pub use identity::{Capability, Device, Kind};
pub use node::{Client, Handler, Request, Response};
pub use peers::{Intro, Invite, Peer, Peers};

/// The mesh's TCP port. Beside the microphone's 47800/47801, so one firewall rule range covers both.
pub const MESH_PORT: u16 = 47810;

/// Version of the mesh link. A peer speaking another version is refused with a clear message.
pub const MESH_VERSION: u32 = 1;

/// Locks `m`, carrying on if a thread that held it panicked. The mesh's shared state (the peer
/// list, the transfers in progress) stays valid after any one request fails, and a listener that
/// refused every later connection because one went wrong would look, from the other devices, as if
/// this one had stopped.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
