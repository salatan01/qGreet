//! Layered, forgiving JSON config. A bad file or a bad field can never stop
//! the greeter: every field falls back to its default on its own.

use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Random,
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Monitors {
    All,
    Primary,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub video_directory: String,
    pub mode: Mode,
    pub fixed_file: String,
    /// Plays per video before the next one. 0 = loop one video forever.
    pub play_count: u32,
    /// 0-100: set the system volume at launch. None = leave it alone.
    pub startup_volume: Option<u8>,
    pub unmute_on_start: bool,
    pub muted: bool,
    pub crossfade_ms: u32,
    pub monitors: Monitors,
    pub user_name: String,
    pub time_format: String,
    pub date_format: String,
    pub blur: bool,
    pub unlock_threshold: f64,
    pub max_lifetime_sec: u32,
    pub hide_cursor: bool,
}

/// Everything read from the process environment, injectable for tests.
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub home: String,
    pub xdg_config_home: Option<String>,
    pub xdg_state_home: Option<String>,
    pub config_override: Option<String>,
    pub wpctl: String,
    pub preview: bool,
}

fn nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

impl Env {
    pub fn from_process() -> Self {
        Env {
            home: nonempty("HOME").unwrap_or_default(),
            xdg_config_home: nonempty("XDG_CONFIG_HOME"),
            xdg_state_home: nonempty("XDG_STATE_HOME"),
            config_override: nonempty("QGREET_CONFIG"),
            wpctl: nonempty("QGREET_WPCTL").unwrap_or_else(|| "wpctl".to_string()),
            preview: nonempty("QGREET_PREVIEW").as_deref() == Some("1"),
        }
    }

    pub fn state_dir(&self) -> PathBuf {
        match &self.xdg_state_home {
            Some(x) => PathBuf::from(x).join("qgreet"),
            None => PathBuf::from(&self.home).join(".local/state/qgreet"),
        }
    }

    pub fn history_path(&self) -> PathBuf {
        self.state_dir().join("history.json")
    }

    /// First readable file wins.
    pub fn config_candidates(&self) -> Vec<PathBuf> {
        let mut v = Vec::new();
        if let Some(p) = &self.config_override {
            v.push(PathBuf::from(p.trim_start_matches("file://")));
        }
        let base = match &self.xdg_config_home {
            Some(x) => PathBuf::from(x),
            None => PathBuf::from(&self.home).join(".config"),
        };
        v.push(base.join("qgreet/config.json"));
        v.push(PathBuf::from("/etc/qgreet/config.json"));
        v
    }
}

pub fn expand_path(p: &str, home: &str) -> String {
    let mut s = if p == "~" {
        home.to_string()
    } else if let Some(rest) = p.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else if let Some(rest) = p.strip_prefix("${HOME}") {
        format!("{home}{rest}")
    } else if let Some(rest) = p.strip_prefix("$HOME") {
        format!("{home}{rest}")
    } else {
        p.to_string()
    };
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

fn get_str(v: &Value, key: &str, def: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or(def).to_string()
}

fn get_bool(v: &Value, key: &str, def: bool) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(def)
}

fn get_num(v: &Value, key: &str, def: f64, lo: f64, hi: f64) -> f64 {
    match v.get(key).and_then(Value::as_f64) {
        Some(n) if n.is_finite() => n.clamp(lo, hi),
        _ => def,
    }
}

impl Config {
    pub fn defaults(env: &Env) -> Config {
        Config::from_value(&Value::Null, env)
    }

    pub fn from_value(v: &Value, env: &Env) -> Config {
        // Anything that is not an object behaves like an empty object.
        let empty = Value::Object(Default::default());
        let v = if v.is_object() { v } else { &empty };

        let default_dir = format!("{}/qSets/qGreet", env.home);
        let dir = get_str(v, "videoDirectory", &default_dir);
        let dir = if dir.is_empty() { default_dir } else { dir };

        let fixed = get_str(v, "fixedFile", "");
        let fixed = fixed.rsplit('/').next().unwrap_or("").to_string(); // bare filename only

        let time_format = get_str(v, "timeFormat", "HH:mm");
        let date_format = get_str(v, "dateFormat", "dddd, d MMMM");

        Config {
            video_directory: expand_path(&dir, &env.home),
            mode: if v.get("mode").and_then(Value::as_str) == Some("fixed") {
                Mode::Fixed
            } else {
                Mode::Random
            },
            fixed_file: fixed,
            play_count: get_num(v, "playCount", 1.0, 0.0, 99.0).round() as u32,
            startup_volume: v
                .get("startupVolume")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())
                .map(|n| n.clamp(0.0, 100.0).round() as u8),
            unmute_on_start: get_bool(v, "unmuteOnStart", true),
            muted: get_bool(v, "muted", false),
            crossfade_ms: get_num(v, "crossfadeMs", 900.0, 0.0, 5000.0).round() as u32,
            monitors: if v.get("monitors").and_then(Value::as_str) == Some("primary") {
                Monitors::Primary
            } else {
                Monitors::All
            },
            user_name: get_str(v, "userName", ""),
            time_format: if time_format.is_empty() { "HH:mm".into() } else { time_format },
            date_format,
            blur: get_bool(v, "blur", true),
            unlock_threshold: get_num(v, "unlockThreshold", 0.2, 0.05, 0.9),
            max_lifetime_sec: get_num(v, "maxLifetimeSec", 0.0, 0.0, 86400.0).round() as u32,
            hide_cursor: get_bool(v, "hideCursor", true),
        }
    }
}

/// Returns the config and a human-readable note on where it came from.
pub fn load(env: &Env) -> (Config, String) {
    for path in env.config_candidates() {
        let Ok(text) = fs::read_to_string(&path) else { continue };
        return match serde_json::from_str::<Value>(&text) {
            Ok(v) => (Config::from_value(&v, env), path.display().to_string()),
            Err(e) => {
                eprintln!("qgreet-core: invalid JSON in {} ({e}), using defaults", path.display());
                (Config::defaults(env), format!("defaults (invalid {})", path.display()))
            }
        };
    }
    (Config::defaults(env), "defaults".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env() -> Env {
        Env { home: "/home/u".into(), wpctl: "wpctl".into(), ..Default::default() }
    }

    #[test]
    fn defaults_are_sane() {
        let c = Config::defaults(&env());
        assert_eq!(c.video_directory, "/home/u/qSets/qGreet");
        assert_eq!(c.mode, Mode::Random);
        assert_eq!(c.play_count, 1);
        assert_eq!(c.startup_volume, None);
        assert!(c.hide_cursor && c.blur && c.unmute_on_start);
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let c = Config::from_value(&json!({"startupVolume": 30, "playCount": 2}), &env());
        assert_eq!(c.startup_volume, Some(30));
        assert_eq!(c.play_count, 2);
        assert_eq!(c.crossfade_ms, 900);
    }

    #[test]
    fn wrong_types_fall_back_per_field() {
        let c = Config::from_value(
            &json!({"playCount": "lots", "blur": "yes", "startupVolume": "loud", "mode": 3, "crossfadeMs": null}),
            &env(),
        );
        assert_eq!(c.play_count, 1);
        assert!(c.blur);
        assert_eq!(c.startup_volume, None);
        assert_eq!(c.mode, Mode::Random);
        assert_eq!(c.crossfade_ms, 900);
    }

    #[test]
    fn numbers_are_clamped() {
        let c = Config::from_value(
            &json!({"startupVolume": 900, "playCount": -4, "unlockThreshold": 5, "crossfadeMs": 99999}),
            &env(),
        );
        assert_eq!(c.startup_volume, Some(100));
        assert_eq!(c.play_count, 0);
        assert_eq!(c.unlock_threshold, 0.9);
        assert_eq!(c.crossfade_ms, 5000);
        let low = Config::from_value(&json!({"startupVolume": -20}), &env());
        assert_eq!(low.startup_volume, Some(0));
    }

    #[test]
    fn non_object_json_is_defaults() {
        for v in [json!([1, 2]), json!("x"), json!(7), Value::Null] {
            assert_eq!(Config::from_value(&v, &env()), Config::defaults(&env()));
        }
    }

    #[test]
    fn path_expansion() {
        assert_eq!(expand_path("~", "/h"), "/h");
        assert_eq!(expand_path("~/v/", "/h"), "/h/v");
        assert_eq!(expand_path("$HOME/v", "/h"), "/h/v");
        assert_eq!(expand_path("${HOME}/v", "/h"), "/h/v");
        assert_eq!(expand_path("/abs/", "/h"), "/abs");
        assert_eq!(expand_path("/", "/h"), "/");
    }

    #[test]
    fn fixed_file_is_a_bare_name() {
        let c = Config::from_value(&json!({"fixedFile": "../../etc/passwd.mp4"}), &env());
        assert_eq!(c.fixed_file, "passwd.mp4");
    }

    #[test]
    fn serializes_camel_case_with_null_volume() {
        let s = serde_json::to_value(Config::defaults(&env())).unwrap();
        assert!(s["startupVolume"].is_null());
        assert_eq!(s["mode"], "random");
        assert!(s.get("videoDirectory").is_some());
    }
}
