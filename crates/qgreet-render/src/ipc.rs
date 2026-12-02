//! Renderer side of the supervisor protocol (`docs/PROTOCOL.md`).
//!
//! The socket is inherited (`--ipc-fd`) and set non-blocking. Reads are drained
//! by the calloop source; writes go through a small outbox that is flushed every
//! loop iteration so a slow supervisor can never block rendering.

use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use qgreet_proto::{MAX_LINE, RendererMsg, SupervisorMsg, decode_line, encode_line};

/// An open IPC connection, or the renderer's "no supervisor" standalone state.
#[derive(Debug)]
pub struct Ipc {
    reader: UnixStream,
    writer: UnixStream,
    incoming: Vec<u8>,
    outbox: Vec<u8>,
    closed: bool,
}

impl Ipc {
    /// Adopt the inherited descriptor. The supervisor guarantees a connected
    /// `AF_UNIX` stream socket and we are its only owner after `exec`.
    pub fn from_fd(fd: RawFd) -> io::Result<Self> {
        // SAFETY: `fd` is the supervisor-created socketpair end passed as
        // `--ipc-fd`; this process is the sole owner and never closes it twice.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        stream.set_nonblocking(true)?;
        let reader = stream.try_clone()?;
        Ok(Self {
            reader,
            writer: stream,
            incoming: Vec::new(),
            outbox: Vec::new(),
            closed: false,
        })
    }

    /// A duplicate of the read side, for the calloop source.
    pub fn reader_clone(&self) -> io::Result<UnixStream> {
        self.reader.try_clone()
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Queue one message and try to push it out immediately.
    pub fn send(&mut self, message: &RendererMsg) {
        if self.closed {
            return;
        }
        match encode_line(message) {
            Ok(line) => {
                self.outbox.extend_from_slice(&line);
                self.flush();
            }
            Err(error) => tracing::warn!(%error, "could not encode an IPC message"),
        }
    }

    /// Write as much of the outbox as the socket accepts without blocking.
    pub fn flush(&mut self) {
        while !self.outbox.is_empty() && !self.closed {
            match self.writer.write(&self.outbox) {
                Ok(0) => {
                    tracing::info!("supervisor closed the IPC socket");
                    self.closed = true;
                }
                Ok(written) => {
                    self.outbox.drain(..written);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    tracing::warn!(%error, "IPC write failed; treating the supervisor as gone");
                    self.closed = true;
                }
            }
        }
    }

    /// Per-iteration housekeeping: retry whatever a full socket buffer left in
    /// the outbox, without waiting for the next `send`.
    pub fn tick(&mut self) {
        self.flush();
    }

    /// Flush with a bounded wait. Used on the unlock exit path: the supervisor
    /// treats a close without `unlocked` as a crash, so the line must leave the
    /// buffer before the process exits.
    pub fn flush_for(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            self.flush();
            if self.outbox.is_empty() || self.closed || Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Read every complete message currently available. An unknown message type
    /// is logged and skipped, never a crash (`PROTOCOL.md`).
    pub fn read_messages(&mut self) -> Vec<SupervisorMsg> {
        let mut messages = Vec::new();
        if self.closed {
            return messages;
        }
        let mut buffer = [0u8; 4096];
        loop {
            match self.reader.read(&mut buffer) {
                Ok(0) => {
                    tracing::info!("supervisor closed the IPC socket");
                    self.closed = true;
                    break;
                }
                Ok(filled) => {
                    self.incoming
                        .extend_from_slice(buffer.get(..filled).unwrap_or_default());
                    while let Some(index) = self.incoming.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = self.incoming.drain(..=index).collect();
                        match decode_line::<SupervisorMsg>(&line) {
                            Ok(message) => messages.push(message),
                            Err(error) => {
                                tracing::warn!(%error, "ignoring an unreadable supervisor message")
                            }
                        }
                    }
                    if self.incoming.len() > MAX_LINE {
                        tracing::warn!("supervisor message is over the line size cap; closing");
                        self.closed = true;
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    tracing::warn!(%error, "IPC read failed; treating the supervisor as gone");
                    self.closed = true;
                    break;
                }
            }
        }
        messages
    }
}

#[cfg(test)]
mod tests {
    use super::Ipc;
    use qgreet_proto::{RendererMsg, SupervisorMsg};
    use std::os::fd::IntoRawFd;

    fn pair() -> (Ipc, std::os::unix::net::UnixStream) {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let ipc = Ipc::from_fd(ours.into_raw_fd()).expect("adopt");
        (ipc, theirs)
    }

    #[test]
    fn reads_one_message_per_line() {
        let (mut ipc, mut supervisor) = pair();
        use std::io::Write;
        supervisor
            .write_all(b"{\"type\":\"quit\"}\n{\"type\":\"audio\",\"enabled\":true}\n")
            .expect("write");
        let messages = ipc.read_messages();
        assert_eq!(
            messages,
            vec![SupervisorMsg::Quit, SupervisorMsg::Audio { enabled: true }]
        );
    }

    #[test]
    fn partial_lines_wait_for_the_newline() {
        let (mut ipc, mut supervisor) = pair();
        use std::io::Write;
        supervisor.write_all(b"{\"type\":\"qui").expect("write");
        assert!(ipc.read_messages().is_empty());
        supervisor.write_all(b"t\"}\n").expect("write");
        assert_eq!(ipc.read_messages(), vec![SupervisorMsg::Quit]);
    }

    #[test]
    fn eof_marks_the_socket_closed() {
        let (mut ipc, supervisor) = pair();
        drop(supervisor);
        assert!(ipc.read_messages().is_empty());
        assert!(ipc.is_closed());
    }

    #[test]
    fn tick_drains_an_outbox_left_behind_by_a_full_buffer() {
        let (mut ipc, mut supervisor) = pair();
        // Fill the kernel send buffer until a send stops at WouldBlock.
        let mut sent = 0u32;
        while ipc.outbox.is_empty() && sent < 1_000_000 {
            ipc.send(&RendererMsg::Heartbeat);
            sent += 1;
        }
        assert!(!ipc.outbox.is_empty(), "the send buffer never filled");

        // Free the socket, then let the per-iteration tick retry the queued
        // bytes: nothing new is sent in between.
        let mut drained = Vec::new();
        drain(&mut supervisor, &mut drained);
        ipc.tick();
        assert!(
            ipc.outbox.is_empty(),
            "tick must flush bytes left by a previous WouldBlock"
        );
    }

    #[test]
    fn sends_a_frameable_line() {
        let (mut ipc, mut supervisor) = pair();
        ipc.send(&RendererMsg::Heartbeat);
        // `send` flushes synchronously when the socket buffer accepts it, so the
        // supervisor end already holds exactly one newline-terminated line.
        let expected = b"{\"type\":\"heartbeat\"}\n";
        let mut line = vec![0u8; expected.len()];
        use std::io::Read;
        supervisor.read_exact(&mut line).expect("read");
        assert_eq!(&line, expected);
    }

    #[test]
    fn flush_for_delivers_a_line_queued_behind_a_full_buffer() {
        let (mut ipc, mut supervisor) = pair();
        // Fill the kernel send buffer. `send` then stops at WouldBlock and the
        // remaining bytes stay in the outbox.
        let mut sent = 0u32;
        while ipc.outbox.is_empty() && sent < 1_000_000 {
            ipc.send(&RendererMsg::Heartbeat);
            sent += 1;
        }
        assert!(
            !ipc.outbox.is_empty(),
            "the send buffer never filled; the test is not exercising WouldBlock"
        );

        ipc.send(&RendererMsg::Unlocked);

        // Drain the supervisor end so the socket accepts writes again.
        let mut drained = Vec::new();
        drain(&mut supervisor, &mut drained);

        ipc.flush_for(std::time::Duration::from_secs(2));
        assert!(ipc.outbox.is_empty(), "the outbox was not drained");

        drain(&mut supervisor, &mut drained);
        let text = String::from_utf8_lossy(&drained);
        assert!(
            text.ends_with("{\"type\":\"unlocked\"}\n"),
            "the unlock line was not delivered last: ...{}",
            &text[text.len().saturating_sub(80)..]
        );
    }

    #[test]
    fn flush_for_respects_the_timeout() {
        let (mut ipc, _supervisor) = pair();
        let mut sent = 0u32;
        while ipc.outbox.is_empty() && sent < 1_000_000 {
            ipc.send(&RendererMsg::Heartbeat);
            sent += 1;
        }
        assert!(!ipc.outbox.is_empty(), "the send buffer never filled");

        let started = std::time::Instant::now();
        ipc.flush_for(std::time::Duration::from_millis(50));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "flush_for did not respect its deadline"
        );
        assert!(
            !ipc.outbox.is_empty(),
            "a full socket cannot be flushed without a reader"
        );
    }

    fn drain(stream: &mut std::os::unix::net::UnixStream, out: &mut Vec<u8>) {
        use std::io::Read;
        stream.set_nonblocking(true).expect("nonblocking");
        let mut buffer = [0u8; 65536];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(filled) => {
                    out.extend_from_slice(
                        buffer
                            .get(..filled)
                            .expect("read count is within the buffer"),
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
}
