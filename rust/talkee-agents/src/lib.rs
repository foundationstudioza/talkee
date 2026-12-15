//! The agent host (phase 3 in `docs/plans/AGENT-ENVIRONMENT.md`).
//!
//! A device with coding agents installed runs them here, one process per turn, in their headless
//! modes (`claude -p --output-format stream-json`, `codex exec --json`). What each prints is turned
//! into one small set of [`Event`]s, kept on disk per session, and served to any paired device over
//! the mesh (`agents.*`, see [`Host::handle`]). Execution stays on this device: a phone only sends
//! prompts and reads events.

pub mod approvals;
pub mod codex_server;
pub mod detect;
pub mod events;
pub mod host;

pub use detect::{detect, Agent, AgentInfo};
pub use events::{Event, Logged};
pub use host::{Host, Meta, Mode, Status};
