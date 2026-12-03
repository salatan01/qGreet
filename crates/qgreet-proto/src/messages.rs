//! IPC message types (`docs/PROTOCOL.md`).
//!
//! Both directions use one JSON object per line, `type`-tagged, camelCase fields.
//! Unknown fields are ignored by serde; unknown `type` values fail to decode and
//! the caller logs them instead of crashing.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Renderer -> supervisor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum RendererMsg {
    /// Sent right after the first Wayland roundtrip.
    Hello {
        protocol: u32,
        pid: u32,
        outputs: Vec<String>,
    },
    /// Every 1 s from the main loop; a stuck loop stops sending it.
    Heartbeat,
    /// The first presented frame (gradient + card).
    FirstFrame,
    /// mpv decoded the first frame of `serial`.
    Started { serial: u64 },
    /// The video finished all of its loops.
    Ended { serial: u64 },
    /// Open/decode error or stall; `serial` 0 means mpv itself failed to init.
    Failed { serial: u64, reason: String },
    /// The user swiped/pressed; the renderer is about to exit 0.
    Unlocked,
    /// Optional in-band log line; normally the renderer logs to stderr itself.
    Log { level: String, msg: String },
}

/// Supervisor -> renderer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SupervisorMsg {
    /// Apply/replace UI settings (idempotent).
    Config { ui: UiConfig },
    /// Start this video (replacing the current one).
    Play {
        serial: u64,
        path: String,
        /// 0 = loop forever.
        loops: u32,
        /// Preloaded for gapless play.
        next: Option<String>,
    },
    /// Audio gate: unmute with a ramp / mute.
    Audio { enabled: bool },
    /// Exit 0 now (the supervisor is shutting down).
    Quit,
}

/// The subset of the config the renderer needs, pushed as `Config`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiConfig {
    pub user_name: Option<String>,
    pub time_format: String,
    pub date_format: String,
    pub blur: bool,
    #[serde(default = "default_show_title")]
    pub show_title: bool,
    pub unlock_threshold: f64,
    pub monitors: Monitors,
    pub hwdec: String,
    pub dip_ms: u32,
    pub audio: bool,
}

fn default_show_title() -> bool {
    true
}

/// `"all"`, `"primary"`, or a list of output names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Monitors {
    All,
    Primary,
    Named(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MonitorsRepr {
    Word(String),
    List(Vec<String>),
}

impl Serialize for Monitors {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        match self {
            Monitors::All => ser.serialize_str("all"),
            Monitors::Primary => ser.serialize_str("primary"),
            Monitors::Named(names) => names.serialize(ser),
        }
    }
}

impl<'de> Deserialize<'de> for Monitors {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        match MonitorsRepr::deserialize(de)? {
            MonitorsRepr::Word(word) if word == "all" => Ok(Monitors::All),
            MonitorsRepr::Word(word) if word == "primary" => Ok(Monitors::Primary),
            MonitorsRepr::Word(other) => Err(D::Error::custom(format!(
                "unknown monitors value {other:?} (expected \"all\", \"primary\" or a list)"
            ))),
            MonitorsRepr::List(names) => Ok(Monitors::Named(names)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn hello_is_camel_case_with_type_tag() {
        let m = RendererMsg::Hello {
            protocol: 1,
            pid: 42,
            outputs: vec!["DP-1".into()],
        };
        let v = serde_json::to_value(&m).expect("serialize");
        assert_eq!(
            v,
            json!({"type":"hello","protocol":1,"pid":42,"outputs":["DP-1"]})
        );
    }

    #[test]
    fn unit_variants_have_only_type() {
        assert_eq!(
            serde_json::to_value(&SupervisorMsg::Quit).expect("serialize"),
            json!({"type":"quit"})
        );
        for (m, ty) in [
            (RendererMsg::Heartbeat, "heartbeat"),
            (RendererMsg::FirstFrame, "firstFrame"),
            (RendererMsg::Unlocked, "unlocked"),
        ] {
            let expected = json!({ "type": ty });
            assert_eq!(serde_json::to_value(&m).expect("serialize"), expected);
        }
    }

    #[test]
    fn renderer_events_round_trip() {
        let msgs = vec![
            RendererMsg::Started { serial: 7 },
            RendererMsg::Ended { serial: 7 },
            RendererMsg::Failed {
                serial: 3,
                reason: "decode error".into(),
            },
            RendererMsg::Log {
                level: "warn".into(),
                msg: "x".into(),
            },
        ];
        for m in msgs {
            let bytes = serde_json::to_vec(&m).expect("serialize");
            let back: RendererMsg = serde_json::from_slice(&bytes).expect("deserialize");
            assert_eq!(back, m);
        }
    }

    #[test]
    fn play_has_optional_next() {
        let m = SupervisorMsg::Play {
            serial: 1,
            path: "/v/a.mp4".into(),
            loops: 2,
            next: None,
        };
        let v = serde_json::to_value(&m).expect("serialize");
        assert_eq!(v["type"], "play");
        assert_eq!(v["next"], Value::Null);
        let with_next = SupervisorMsg::Play {
            serial: 2,
            path: "/v/b.mp4".into(),
            loops: 0,
            next: Some("/v/c.mp4".into()),
        };
        let v = serde_json::to_value(&with_next).expect("serialize");
        assert_eq!(v["next"], "/v/c.mp4");
    }

    #[test]
    fn config_ui_round_trips() {
        let ui = UiConfig {
            user_name: Some("nightkat".into()),
            time_format: "%H:%M".into(),
            date_format: "%A, %-d %B".into(),
            blur: true,
            show_title: true,
            unlock_threshold: 0.2,
            monitors: Monitors::All,
            hwdec: "auto-safe".into(),
            dip_ms: 350,
            audio: true,
        };
        let m = SupervisorMsg::Config { ui: ui.clone() };
        let v = serde_json::to_value(&m).expect("serialize");
        assert_eq!(v["type"], "config");
        assert_eq!(v["ui"]["monitors"], "all");
        assert_eq!(v["ui"]["dipMs"], 350);
        assert_eq!(v["ui"]["showTitle"], true);
        let back: SupervisorMsg = serde_json::from_value(v).expect("deserialize");
        assert_eq!(back, m);
    }

    #[test]
    fn an_old_ui_payload_without_show_title_defaults_it_on() {
        let ui: UiConfig = serde_json::from_value(json!({
            "userName": null,
            "timeFormat": "%H:%M",
            "dateFormat": "%A, %-d %B",
            "blur": true,
            "unlockThreshold": 0.2,
            "monitors": "all",
            "hwdec": "auto-safe",
            "dipMs": 350,
            "audio": true
        }))
        .expect("old config payload deserializes");
        assert!(ui.show_title);
    }

    #[test]
    fn monitors_accepts_all_primary_and_a_list() {
        let all: Monitors = serde_json::from_str("\"all\"").expect("all");
        assert_eq!(all, Monitors::All);
        let primary: Monitors = serde_json::from_str("\"primary\"").expect("primary");
        assert_eq!(primary, Monitors::Primary);
        let named: Monitors = serde_json::from_str("[\"DP-1\",\"HDMI-A-1\"]").expect("named");
        assert_eq!(
            named,
            Monitors::Named(vec!["DP-1".into(), "HDMI-A-1".into()])
        );
        assert_eq!(
            serde_json::to_value(&named).expect("serialize"),
            json!(["DP-1", "HDMI-A-1"])
        );
        assert!(serde_json::from_str::<Monitors>("3").is_err());
        assert!(serde_json::from_str::<Monitors>("\"eDP-9\"").is_err());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let m: RendererMsg = serde_json::from_str(
            r#"{"type":"started","serial":2,"future":"ignored","nested":{"x":1}}"#,
        )
        .expect("unknown fields must not fail");
        assert_eq!(m, RendererMsg::Started { serial: 2 });
    }

    #[test]
    fn unknown_type_is_an_error_not_a_panic() {
        assert!(serde_json::from_str::<RendererMsg>(r#"{"type":"nope"}"#).is_err());
        assert!(serde_json::from_str::<SupervisorMsg>(r#"{"type":"hello"}"#).is_err());
        assert!(serde_json::from_str::<SupervisorMsg>("garbage").is_err());
    }

    #[test]
    fn missing_required_field_is_an_error() {
        assert!(serde_json::from_str::<RendererMsg>(r#"{"type":"started"}"#).is_err());
    }
}
