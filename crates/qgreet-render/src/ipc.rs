//! Renderer side of the supervisor protocol (`docs/PROTOCOL.md`).
//!
//! The socket is inherited (`--ipc-fd`) and set non-blocking. Reads are drained
//! by the calloop source; writes go through a small outbox that is flushed every
//! loop iteration so a slow supervisor can never block rendering.

use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;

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
}
