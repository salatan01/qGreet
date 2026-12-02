//! Newline-delimited JSON framing with a hard per-line cap.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Maximum JSON payload per line (64 KiB, excluding the trailing newline).
pub const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("protocol line is {len} bytes, over the {MAX_LINE} byte limit")]
    TooLong { len: usize },
    #[error("protocol line contains an interior newline")]
    Framing,
    #[error("invalid protocol JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Serialise one message as a single line (payload + `\n`), refusing oversized ones.
pub fn encode_line<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtocolError> {
    let mut bytes = serde_json::to_vec(msg)?;
    if bytes.len() > MAX_LINE {
        return Err(ProtocolError::TooLong { len: bytes.len() });
    }
    bytes.push(b'\n');
    Ok(bytes)
}

/// Parse one line. A single trailing `\n` (and `\r\n`) is allowed; anything that
/// still contains a newline is a framing error, not a message.
pub fn decode_line<T: DeserializeOwned>(line: &[u8]) -> Result<T, ProtocolError> {
    let mut payload = line;
    if let Some((b'\n', rest)) = payload.split_last() {
        payload = rest;
    }
    if let Some((b'\r', rest)) = payload.split_last() {
        payload = rest;
    }
    if payload.len() > MAX_LINE {
        return Err(ProtocolError::TooLong { len: payload.len() });
    }
    if payload.contains(&b'\n') {
        return Err(ProtocolError::Framing);
    }
    Ok(serde_json::from_slice(payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{RendererMsg, SupervisorMsg};

    #[test]
    fn encode_appends_one_newline() {
        let bytes = encode_line(&RendererMsg::Heartbeat).expect("encode");
        assert_eq!(bytes, b"{\"type\":\"heartbeat\"}\n");
    }

    #[test]
    fn round_trip_every_message() {
        let r = vec![
            RendererMsg::Hello {
                protocol: 1,
                pid: 9,
                outputs: vec!["eDP-1".into()],
            },
            RendererMsg::Heartbeat,
            RendererMsg::FirstFrame,
            RendererMsg::Started { serial: 1 },
            RendererMsg::Ended { serial: 1 },
            RendererMsg::Failed {
                serial: 1,
                reason: "x".into(),
            },
            RendererMsg::Unlocked,
            RendererMsg::Log {
                level: "info".into(),
                msg: "hi".into(),
            },
        ];
        for m in r {
            let line = encode_line(&m).expect("encode");
            let back: RendererMsg = decode_line(&line).expect("decode");
            assert_eq!(back, m);
        }
        let s = vec![SupervisorMsg::Audio { enabled: true }, SupervisorMsg::Quit];
        for m in s {
            let line = encode_line(&m).expect("encode");
            let back: SupervisorMsg = decode_line(&line).expect("decode");
            assert_eq!(back, m);
        }
    }

    #[test]
    fn decode_accepts_a_line_without_the_trailing_newline() {
        let m: RendererMsg = decode_line(br#"{"type":"unlocked"}"#).expect("decode");
        assert_eq!(m, RendererMsg::Unlocked);
    }

    #[test]
    fn decode_tolerates_crlf() {
        let m: RendererMsg = decode_line(b"{\"type\":\"heartbeat\"}\r\n").expect("decode");
        assert_eq!(m, RendererMsg::Heartbeat);
    }

    #[test]
    fn a_payload_of_exactly_the_cap_is_accepted() {
        // {"type":"log","level":"info","msg":"<msg>"} = 38 bytes + msg
        let msg = "a".repeat(MAX_LINE - 38);
        let line = encode_line(&RendererMsg::Log {
            level: "info".into(),
            msg: msg.clone(),
        })
        .expect("encode");
        assert_eq!(line.len(), MAX_LINE + 1, "payload + newline");
        match decode_line::<RendererMsg>(&line).expect("cap-sized line must decode") {
            RendererMsg::Log { msg, .. } => assert_eq!(msg.len(), MAX_LINE - 38),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn oversized_line_is_rejected() {
        let big = vec![b'a'; MAX_LINE + 1];
        match decode_line::<RendererMsg>(&big) {
            Err(ProtocolError::TooLong { len }) => assert_eq!(len, MAX_LINE + 1),
            other => panic!("expected TooLong, got {other:?}"),
        }
    }

    #[test]
    fn interior_newline_is_a_framing_error() {
        let line = b"{\"type\":\"heartbeat\"}\n{\"type\":\"unlocked\"}\n";
        assert!(matches!(
            decode_line::<RendererMsg>(line),
            Err(ProtocolError::Framing)
        ));
    }

    #[test]
    fn blank_and_garbage_lines_are_errors() {
        assert!(decode_line::<RendererMsg>(b"\n").is_err());
        assert!(decode_line::<RendererMsg>(b"").is_err());
        assert!(decode_line::<RendererMsg>(b"not json\n").is_err());
        assert!(decode_line::<RendererMsg>(&[0xff, 0xfe, 0x00]).is_err());
    }

    #[test]
    fn encode_rejects_a_message_that_would_exceed_the_cap() {
        let m = RendererMsg::Log {
            level: "info".into(),
            msg: "a".repeat(MAX_LINE),
        };
        assert!(matches!(
            encode_line(&m),
            Err(ProtocolError::TooLong { .. })
        ));
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        // deterministic pseudo-random soup, including embedded newlines and NULs
        let mut state = 0x1234_5678_9abc_def0u64;
        for _ in 0..2000 {
            let mut buf = Vec::with_capacity(64);
            for _ in 0..(state % 64) {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                buf.push((state >> 33) as u8);
            }
            let _result = std::hint::black_box(decode_line::<RendererMsg>(&buf));
            let _result = std::hint::black_box(decode_line::<SupervisorMsg>(&buf));
        }
    }
}
