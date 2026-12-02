Read-only porting material (62 passing tests in the old crate). Do not add to the workspace.
Port in M1: playlist.rs (shuffle bag), history.rs (atomic save), media.rs (scan + magic-byte
sniffing), volume.rs (wpctl with retries/read-back). config.rs gets a NEW schema (docs/CONFIG.md).
protocol.rs and engine.rs are superseded by docs/PROTOCOL.md and the supervisor design.
