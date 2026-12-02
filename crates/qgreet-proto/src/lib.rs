//! Wire types shared by `qgreetd` (supervisor) and `qgreet-render`.
//!
//! Specification: `docs/PROTOCOL.md`. Version 1.
#![forbid(unsafe_code)]

pub mod codec;
pub mod exit;
pub mod messages;
pub mod poster;

pub use codec::{MAX_LINE, ProtocolError, decode_line, encode_line};
pub use messages::{Monitors, RendererMsg, SupervisorMsg, UiConfig};

/// Bump on any incompatible change to the IPC messages.
pub const PROTOCOL_VERSION: u32 = 1;
