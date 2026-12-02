//! JSON-lines protocol between qgreet-core (stdout/stdin) and the QML shell.

use crate::config::Config;
use serde::{Deserialize, Serialize};

/// QML -> core
#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "lowercase")]
pub enum Command {
    /// The current video finished its play count.
    Ended { serial: u64 },
    /// The current video could not be played.
    Failed {
        serial: u64,
        #[serde(default)]
        reason: String,
    },
    /// Re-scan the folder now.
    Rescan,
    Quit,
}

/// core -> QML
#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "ev", rename_all = "lowercase")]
pub enum Event {
    Config {
        config: Config,
        source: String,
        version: &'static str,
        preview: bool,
    },
    /// Whether the audio may be heard. Playback starts muted; this unmutes it
    /// once the startup volume is confirmed (or when none is configured).
    Audio { enabled: bool },
    Play { serial: u64, url: String, name: String, loops: u32 },
    /// Nothing playable: QML shows the fallback background.
    Idle { serial: u64 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_commands() {
        assert_eq!(serde_json::from_str::<Command>(r#"{"cmd":"ended","serial":3}"#).unwrap(), Command::Ended { serial: 3 });
        assert_eq!(
            serde_json::from_str::<Command>(r#"{"cmd":"failed","serial":4,"reason":"x"}"#).unwrap(),
            Command::Failed { serial: 4, reason: "x".into() }
        );
        assert_eq!(serde_json::from_str::<Command>(r#"{"cmd":"failed","serial":4}"#).unwrap(), Command::Failed { serial: 4, reason: String::new() });
        assert_eq!(serde_json::from_str::<Command>(r#"{"cmd":"quit"}"#).unwrap(), Command::Quit);
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"nope"}"#).is_err());
        assert!(serde_json::from_str::<Command>("garbage").is_err());
    }

    #[test]
    fn events_are_tagged() {
        let e = serde_json::to_value(Event::Play { serial: 2, url: "file:///a.mp4".into(), name: "a.mp4".into(), loops: 1 }).unwrap();
        assert_eq!(e["ev"], "play");
        assert_eq!(e["serial"], 2);
        assert_eq!(serde_json::to_value(Event::Audio { enabled: true }).unwrap()["ev"], "audio");
        assert_eq!(serde_json::to_value(Event::Idle { serial: 9 }).unwrap()["ev"], "idle");
    }
}
