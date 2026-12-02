//! Wire types shared by `qgreetd` (supervisor) and `qgreet-render`.
//! Specification: docs/PROTOCOL.md. Implemented in milestone M1.
#![forbid(unsafe_code)]

/// Bump on any incompatible change to the IPC messages.
pub const PROTOCOL_VERSION: u32 = 1;
