//! Non-blocking, bounded newline-delimited JSON channel on a Unix socketpair.
//!
//! The supervisor never blocks on a write: messages are queued, `config` is
//! replaced by the newest one, and `play`/`quit` are never dropped. Reads are
//! non-blocking too; the event loop polls the descriptor.

use qgreet_proto::{MAX_LINE, RendererMsg, SupervisorMsg, decode_line, encode_line};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::io::{Errno, FdFlags, fcntl_setfd};
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketFlags, SocketType, recv, send};
use std::collections::VecDeque;
use std::os::fd::{AsRawFd, OwnedFd};

/// Maximum queued messages. `play`/`quit` are rare; `config` is coalesced.
const MAX_QUEUED: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum IpcError {
    #[error("ipc system call failed: {0}")]
    Io(#[from] Errno),
    #[error("ipc protocol error: {0}")]
    Protocol(#[from] qgreet_proto::ProtocolError),
    #[error("renderer closed the IPC socket")]
    PeerClosed,
    #[error("ipc line exceeded {MAX_LINE} bytes")]
    LineTooLong,
}

#[derive(Debug)]
struct Outgoing {
    bytes: Vec<u8>,
    sent: usize,
}

#[derive(Debug)]
pub struct Ipc {
    fd: OwnedFd,
    child_fd: Option<OwnedFd>,
    incoming: Vec<u8>,
    queue: VecDeque<Outgoing>,
    closed: bool,
}

impl Ipc {
    /// Create a socketpair. The parent end is close-on-exec and non-blocking; the
    /// child end intentionally is neither, so it survives `exec` as `--ipc-fd N`.
    pub fn pair() -> Result<Self, IpcError> {
        let (parent, child) = rustix::net::socketpair(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::empty(),
            None,
        )?;
        fcntl_setfd(&parent, FdFlags::CLOEXEC)?;
        fcntl_setfl(&parent, OFlags::NONBLOCK)?;
        Ok(Self {
            fd: parent,
            child_fd: Some(child),
            incoming: Vec::new(),
            queue: VecDeque::new(),
            closed: false,
        })
    }

    /// The inherited descriptor number to hand to the renderer.
    pub fn child_fd_number(&self) -> i32 {
        self.child_fd.as_ref().map(AsRawFd::as_raw_fd).unwrap_or(-1)
    }

    /// Close the parent process copy of the child end after spawning it.
    pub fn close_child_end(&mut self) {
        self.child_fd = None;
    }

    pub fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    /// Queue a message without blocking. Latest `config` replaces older ones;
    /// `play` and `quit` are never dropped.
    pub fn queue(&mut self, message: SupervisorMsg) {
        if matches!(message, SupervisorMsg::Config { .. }) {
            self.queue.retain(|queued| !is_config_bytes(&queued.bytes));
        }
        if self.queue.len() >= MAX_QUEUED {
            let index = self
                .queue
                .iter()
                .position(|queued| is_config_bytes(&queued.bytes))
                .or_else(|| {
                    self.queue
                        .iter()
                        .position(|queued| is_audio_bytes(&queued.bytes))
                });
            if let Some(index) = index {
                self.queue.remove(index);
            } else {
                tracing::warn!("ipc outbound queue full of play/quit messages");
            }
        }
        match encode_line(&message) {
            Ok(bytes) => self.queue.push_back(Outgoing { bytes, sent: 0 }),
            Err(error) => tracing::warn!(%error, "could not encode supervisor message"),
        }
    }

    /// Try to flush queued messages; partial writes are resumed next poll.
    pub fn flush(&mut self) -> Result<(), IpcError> {
        while let Some(outgoing) = self.queue.front_mut() {
            match send(
                &self.fd,
                outgoing.bytes.get(outgoing.sent..).unwrap_or_default(),
                SendFlags::DONTWAIT,
            ) {
                Ok(0) => return Err(IpcError::PeerClosed),
                Ok(written) => {
                    outgoing.sent += written;
                    if outgoing.sent == outgoing.bytes.len() {
                        self.queue.pop_front();
                    }
                }
                Err(Errno::WOULDBLOCK) | Err(Errno::INTR) => return Ok(()),
                Err(Errno::PIPE) | Err(Errno::NOTCONN) | Err(Errno::CONNRESET) => {
                    self.closed = true;
                    self.queue.clear();
                    return Err(IpcError::PeerClosed);
                }
                Err(error) => return Err(IpcError::Io(error)),
            }
        }
        Ok(())
    }

    /// Drain every complete line currently available.
    pub fn read_messages(&mut self) -> Result<Vec<RendererMsg>, IpcError> {
        if self.closed {
            return Ok(Vec::new());
        }
        let mut messages = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match recv(&self.fd, &mut buffer, RecvFlags::DONTWAIT) {
                Ok((filled, _len)) => {
                    if filled == 0 {
                        self.closed = true;
                        break;
                    }
                    self.incoming
                        .extend_from_slice(buffer.get(..filled).unwrap_or_default());
                    // Drain complete lines on every chunk so a burst of small
                    // messages can never be mistaken for one oversized line.
                    while let Some(index) = self.incoming.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = self.incoming.drain(..=index).collect();
                        let message: RendererMsg = decode_line(&line)?;
                        messages.push(message);
                    }
                    if self.incoming.len() > MAX_LINE {
                        // The peer is not framing lines; fail the child rather
                        // than growing without bound.
                        self.closed = true;
                        return Err(IpcError::LineTooLong);
                    }
                }
                Err(Errno::WOULDBLOCK) | Err(Errno::INTR) => break,
                Err(Errno::CONNRESET) => {
                    self.closed = true;
                    break;
                }
                Err(error) => return Err(IpcError::Io(error)),
            }
        }
        Ok(messages)
    }

    /// True once the peer closed the socket (or the stream was reset).
    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

fn is_config_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(b"{\"type\":\"config\"")
}

fn is_audio_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(b"{\"type\":\"audio\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_fd_is_inheritable_and_parent_is_not() {
        let ipc = Ipc::pair().expect("socketpair");
        let flags = rustix::io::fcntl_getfd(&ipc.fd).expect("getfd");
        assert!(flags.contains(FdFlags::CLOEXEC), "parent end is CLOEXEC");
        let child_flags =
            rustix::io::fcntl_getfd(ipc.child_fd.as_ref().expect("child fd")).expect("getfd");
        assert!(
            !child_flags.contains(FdFlags::CLOEXEC),
            "child end must survive exec"
        );
    }

    #[test]
    fn config_is_coalesced_and_play_is_kept() {
        let mut ipc = Ipc::pair().expect("socketpair");
        ipc.queue(SupervisorMsg::Config {
            ui: qgreet_proto::UiConfig {
                user_name: None,
                time_format: "%H:%M".into(),
                date_format: "%F".into(),
                blur: true,
                show_title: true,
                unlock_threshold: 0.2,
                monitors: qgreet_proto::Monitors::All,
                hwdec: "auto-safe".into(),
                dip_ms: 350,
                audio: true,
            },
        });
        ipc.queue(SupervisorMsg::Config {
            ui: qgreet_proto::UiConfig {
                user_name: Some("new".into()),
                time_format: "%H:%M".into(),
                date_format: "%F".into(),
                blur: false,
                show_title: false,
                unlock_threshold: 0.2,
                monitors: qgreet_proto::Monitors::All,
                hwdec: "no".into(),
                dip_ms: 350,
                audio: true,
            },
        });
        ipc.queue(SupervisorMsg::Play {
            serial: 1,
            path: "/v/a.mp4".into(),
            loops: 1,
            next: None,
        });
        assert_eq!(ipc.queue.len(), 2, "only the newest config survives");
    }

    #[test]
    fn queued_messages_are_written_and_read_back() {
        let mut ipc = Ipc::pair().expect("socketpair");
        let mut reader = ipc.child_fd.take().expect("child end");
        ipc.queue(SupervisorMsg::Quit);
        ipc.flush().expect("flush");
        let mut incoming = [0u8; 64];
        let size = rustix::io::read(&mut reader, &mut incoming).expect("read");
        assert_eq!(&incoming[..size], b"{\"type\":\"quit\"}\n");
    }
}
