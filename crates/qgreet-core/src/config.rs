//! Layered, forgiving JSON configuration for qgreet.
//!
//! Invalid individual settings fall back to their documented defaults, and an
//! invalid JSON layer never replaces a previously loaded configuration.

pub use crate::playlist::Mode;
use qgreet_proto::{Monitors, UiConfig};
use serde_json::{Map, Value};
use std::env as process_env;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Configuration paths and home directory, injectable without mutating process state.
#[derive(Debug, Clone)]
pub struct Env {
    pub home: PathBuf,
    pub system_config: Option<PathBuf>,
    pub user_config: Option<PathBuf>,
    pub config_override: Option<PathBuf>,
}

impl Env {
    /// Build the standard system and user config locations for an explicit home directory.
    pub fn new(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        Self {
            user_config: Some(home.join(".config/qgreet/config.json")),
            home,
            system_config: Some(PathBuf::from("/etc/qgreet/config.json")),
            config_override: None,
        }
    }

    /// Build paths from the process environment.
    pub fn from_process() -> Self {
        let home = process_env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let xdg_config = process_env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let user_config = Some(
            xdg_config
                .unwrap_or_else(|| home.join(".config"))
                .join("qgreet/config.json"),
        );
        let config_override = process_env::var_os("QGREET_CONFIG")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        Self {
            home,
            system_config: Some(PathBuf::from("/etc/qgreet/config.json")),
            user_config,
            config_override,
        }
    }

    fn config_paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.system_config
            .iter()
            .chain(self.user_config.iter())
            .chain(self.config_override.iter())
    }
}

/// Validated settings used by qgreetd and the renderer.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub video_directories: Vec<PathBuf>,
    pub recursive: bool,
    pub mode: Mode,
    pub fixed_file: Option<PathBuf>,
    pub playback: u32,
    pub volume: Option<u8>,
    pub unmute_on_start: bool,
    pub audio: bool,
    pub hwdec: String,
    pub dip_ms: u32,
    pub monitors: Monitors,
    pub user_name: Option<String>,
    pub time_format: String,
    pub date_format: String,
    pub poster: bool,
    pub poster_cache_mb: u32,
    pub blur: bool,
    pub show_title: bool,
    pub unlock_threshold: f64,
    pub max_lifetime_sec: u32,
    pub log_level: String,
    /// Reserved for future configuration compatibility; always `None` in v0.3.
    pub theme: Option<String>,
}

impl Config {
    /// Create the documented defaults for `env.home`.
    pub fn defaults(env: &Env) -> Self {
        Self {
            video_directories: vec![expand_path("~/qSets/qGreet", &env.home)],
            recursive: false,
            mode: Mode::Random,
            fixed_file: None,
            playback: 1,
            volume: None,
            unmute_on_start: true,
            audio: true,
            hwdec: "auto-safe".to_owned(),
            dip_ms: 350,
            monitors: Monitors::All,
            user_name: None,
            time_format: "%H:%M".to_owned(),
            date_format: "%A, %-d %B".to_owned(),
            // Off by default: the renderer primes `pending` before the supervisor's
            // `play`, so the live video is already loading and a poster only adds a
            // possible wrong-video flash and a 640 px stretched frame.
            poster: false,
            poster_cache_mb: 64,
            blur: true,
            show_title: true,
            unlock_threshold: 0.2,
            max_lifetime_sec: 0,
            log_level: "info".to_owned(),
            theme: None,
        }
    }

    /// Parse one JSON value over the documented defaults.
    pub fn from_value(value: &Value, env: &Env) -> Self {
        let mut config = Self::defaults(env);
        config.apply_value(value, env);
        config
    }

    /// Convert the renderer-facing subset to the IPC protocol representation.
    pub fn ui_config(&self) -> UiConfig {
        UiConfig {
            user_name: self.user_name.clone(),
            time_format: self.time_format.clone(),
            date_format: self.date_format.clone(),
            blur: self.blur,
            show_title: self.show_title,
            unlock_threshold: self.unlock_threshold,
            monitors: self.monitors.clone(),
            hwdec: self.hwdec.clone(),
            dip_ms: self.dip_ms,
            audio: self.audio,
        }
    }

    fn apply_value(&mut self, value: &Value, env: &Env) {
        let Some(object) = value.as_object() else {
            if !value.is_null() {
                tracing::warn!("configuration JSON root must be an object; ignoring it");
            }
            return;
        };
        let defaults = Self::defaults(env);
        log_unknown_keys(object);

        if object.contains_key("videoDirectory") {
            self.video_directories = parse_video_directories(object.get("videoDirectory"), env)
                .unwrap_or_else(|| defaults.video_directories.clone());
        }
        if object.contains_key("recursive") {
            self.recursive = parse_bool(object.get("recursive"), defaults.recursive);
        }
        if object.contains_key("mode") {
            self.mode = parse_mode(object.get("mode")).unwrap_or(defaults.mode);
        }
        if object.contains_key("fixedFile") {
            self.fixed_file =
                parse_fixed_file(object.get("fixedFile"), &self.video_directories, env)
                    .unwrap_or(defaults.fixed_file);
        }
        if object.contains_key("playback") {
            self.playback =
                parse_u32(object.get("playback"), |_| true).unwrap_or(defaults.playback);
        }
        if object.contains_key("volume") {
            self.volume = parse_optional_u8(object.get("volume")).unwrap_or(defaults.volume);
        }
        if object.contains_key("unmuteOnStart") {
            self.unmute_on_start =
                parse_bool(object.get("unmuteOnStart"), defaults.unmute_on_start);
        }
        if object.contains_key("audio") {
            self.audio = parse_bool(object.get("audio"), defaults.audio);
        }
        if object.contains_key("hwdec") {
            self.hwdec = parse_nonempty_string(object.get("hwdec"))
                .unwrap_or_else(|| defaults.hwdec.clone());
        }
        if object.contains_key("dipMs") {
            self.dip_ms = parse_u32(object.get("dipMs"), |n| n <= 2000).unwrap_or(defaults.dip_ms);
        }
        if object.contains_key("monitors") {
            self.monitors =
                parse_monitors(object.get("monitors")).unwrap_or_else(|| defaults.monitors.clone());
        }
        if object.contains_key("userName") {
            self.user_name = parse_optional_string(object.get("userName"));
        }
        if object.contains_key("timeFormat") {
            self.time_format = parse_nonempty_string(object.get("timeFormat"))
                .unwrap_or_else(|| defaults.time_format.clone());
        }
        if object.contains_key("dateFormat") {
            self.date_format = parse_nonempty_string(object.get("dateFormat"))
                .unwrap_or_else(|| defaults.date_format.clone());
        }
        if object.contains_key("poster") {
            self.poster = parse_bool(object.get("poster"), defaults.poster);
        }
        if object.contains_key("posterCacheMb") {
            self.poster_cache_mb =
                parse_u32(object.get("posterCacheMb"), |n| (8..=1024).contains(&n))
                    .unwrap_or(defaults.poster_cache_mb);
        }
        if object.contains_key("blur") {
            self.blur = parse_bool(object.get("blur"), defaults.blur);
        }
        if object.contains_key("showTitle") {
            self.show_title = parse_bool(object.get("showTitle"), defaults.show_title);
        }
        if object.contains_key("unlockThreshold") {
            self.unlock_threshold =
                parse_f64(object.get("unlockThreshold"), |n| (0.05..=0.8).contains(&n))
                    .unwrap_or(defaults.unlock_threshold);
        }
        if object.contains_key("maxLifetimeSec") {
            self.max_lifetime_sec = parse_u32(object.get("maxLifetimeSec"), |_| true)
                .unwrap_or(defaults.max_lifetime_sec);
        }
        if object.contains_key("logLevel") {
            self.log_level = parse_log_level(object.get("logLevel"))
                .unwrap_or_else(|| defaults.log_level.clone());
        }
        // `theme` is explicitly reserved and never accepted by this version.
        self.theme = None;
    }
}

/// Expand `~`, `~/...`, `$HOME...`, or `${HOME}...` in a path.
pub fn expand_path(path: &str, home: &Path) -> PathBuf {
    let expanded = if path == "~" {
        home.to_path_buf()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else if let Some(rest) = path.strip_prefix("${HOME}") {
        append_home_suffix(home, rest)
    } else if let Some(rest) = path.strip_prefix("$HOME") {
        append_home_suffix(home, rest)
    } else {
        PathBuf::from(path)
    };
    trim_trailing_separators(expanded)
}

/// Load all existing layers. Broken JSON layers are skipped as a whole.
pub fn load(env: &Env) -> (Config, String) {
    let (config, source, _) = load_layers(env);
    (config, source)
}

/// Load layers while preserving the last known-good value if any layer is malformed JSON.
pub fn load_with_last_good(env: &Env, last_good: &Config) -> (Config, String) {
    let (config, source, invalid_json) = load_layers(env);
    if invalid_json {
        (
            last_good.clone(),
            format!("last good config (invalid layer: {source})"),
        )
    } else {
        (config, source)
    }
}

fn load_layers(env: &Env) -> (Config, String, bool) {
    let mut config = Config::defaults(env);
    let mut source = "defaults".to_owned();
    let mut invalid_json = false;
    for path in env.config_paths() {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "could not read config layer; ignoring it");
                continue;
            }
        };
        match serde_json::from_str::<Value>(&contents) {
            Ok(value) if value.is_object() => {
                config.apply_value(&value, env);
                source = path.display().to_string();
            }
            Ok(_) => {
                tracing::warn!(path = %path.display(), "config root must be an object; ignoring layer");
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "invalid JSON config; ignoring layer");
                invalid_json = true;
                source = path.display().to_string();
            }
        }
    }
    (config, source, invalid_json)
}

fn append_home_suffix(home: &Path, suffix: &str) -> PathBuf {
    if let Some(rest) = suffix.strip_prefix('/') {
        home.join(rest)
    } else if suffix.is_empty() {
        home.to_path_buf()
    } else {
        PathBuf::from(format!("{}{}", home.display(), suffix))
    }
}

fn trim_trailing_separators(path: PathBuf) -> PathBuf {
    if path.as_os_str() == "/" {
        return path;
    }
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches('/');
    if trimmed.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    }
}

fn parse_video_directories(value: Option<&Value>, env: &Env) -> Option<Vec<PathBuf>> {
    let parsed = value.and_then(|value| {
        let paths = if let Some(path) = value.as_str() {
            vec![path]
        } else {
            value
                .as_array()?
                .iter()
                .map(Value::as_str)
                .collect::<Option<Vec<_>>>()?
        };
        if paths.is_empty() || paths.iter().any(|path| path.is_empty()) {
            return None;
        }
        Some(
            paths
                .into_iter()
                .map(|path| expand_path(path, &env.home))
                .collect(),
        )
    });
    if parsed.is_none() {
        warn_invalid("string or non-empty string array");
    }
    parsed
}

fn parse_fixed_file(
    value: Option<&Value>,
    directories: &[PathBuf],
    env: &Env,
) -> Option<Option<PathBuf>> {
    let value = value?;
    if value.is_null() {
        return Some(None);
    }
    let file = value.as_str()?;
    if file.is_empty() {
        return None;
    }
    let expanded = expand_path(file, &env.home);
    if expanded.is_absolute() {
        return Some(Some(expanded));
    }
    if expanded
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return None;
    }
    let first_directory = directories.first()?;
    Some(Some(first_directory.join(expanded)))
}

fn parse_bool(value: Option<&Value>, default: bool) -> bool {
    match value.and_then(Value::as_bool) {
        Some(parsed) => parsed,
        None => {
            warn_invalid("boolean");
            default
        }
    }
}

fn parse_mode(value: Option<&Value>) -> Option<Mode> {
    match value.and_then(Value::as_str) {
        Some("random") => Some(Mode::Random),
        Some("sequential") => Some(Mode::Sequential),
        Some("fixed") => Some(Mode::Fixed),
        _ => {
            warn_invalid("mode (random, sequential, or fixed)");
            None
        }
    }
}

fn parse_monitors(value: Option<&Value>) -> Option<Monitors> {
    match value? {
        Value::String(word) if word == "all" => Some(Monitors::All),
        Value::String(word) if word == "primary" => Some(Monitors::Primary),
        Value::Array(names) => names
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()
            .map(|names| Monitors::Named(names.into_iter().map(str::to_owned).collect())),
        _ => {
            warn_invalid("monitors (all, primary, or a string array)");
            None
        }
    }
}

fn parse_optional_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => Some(None),
        Value::String(text) => Some(Some(text.clone())),
        _ => {
            warn_invalid("string or null");
            None
        }
    }
    .flatten()
}

fn parse_nonempty_string(value: Option<&Value>) -> Option<String> {
    match value.and_then(Value::as_str) {
        Some(text) if !text.is_empty() => Some(text.to_owned()),
        _ => {
            warn_invalid("non-empty string");
            None
        }
    }
}

fn parse_optional_u8(value: Option<&Value>) -> Option<Option<u8>> {
    match value? {
        Value::Null => Some(None),
        Value::Number(number) => match number.as_u64().and_then(|n| u8::try_from(n).ok()) {
            Some(number) if number <= 100 => Some(Some(number)),
            _ => {
                warn_invalid("integer from 0 to 100 or null");
                None
            }
        },
        _ => {
            warn_invalid("integer from 0 to 100 or null");
            None
        }
    }
}

fn parse_u32(value: Option<&Value>, valid: impl FnOnce(u32) -> bool) -> Option<u32> {
    let parsed = value
        .and_then(Value::as_u64)
        .and_then(|number| u32::try_from(number).ok());
    match parsed {
        Some(number) if valid(number) => Some(number),
        _ => {
            warn_invalid("non-negative integer in the supported range");
            None
        }
    }
}

fn parse_f64(value: Option<&Value>, valid: impl FnOnce(f64) -> bool) -> Option<f64> {
    let parsed = value.and_then(Value::as_f64);
    match parsed {
        Some(number) if number.is_finite() && valid(number) => Some(number),
        _ => {
            warn_invalid("number in the supported range");
            None
        }
    }
}

fn parse_log_level(value: Option<&Value>) -> Option<String> {
    match value.and_then(Value::as_str) {
        Some(level @ ("error" | "warn" | "info" | "debug" | "trace")) => Some(level.to_owned()),
        _ => {
            warn_invalid("log level (error, warn, info, debug, or trace)");
            None
        }
    }
}

fn warn_invalid(expected: &str) {
    tracing::warn!(expected, "invalid config value; using the key default");
}

fn log_unknown_keys(object: &Map<String, Value>) {
    const KNOWN: &[&str] = &[
        "videoDirectory",
        "recursive",
        "mode",
        "fixedFile",
        "playback",
        "volume",
        "unmuteOnStart",
        "audio",
        "hwdec",
        "dipMs",
        "monitors",
        "userName",
        "timeFormat",
        "dateFormat",
        "poster",
        "posterCacheMb",
        "blur",
        "showTitle",
        "unlockThreshold",
        "maxLifetimeSec",
        "logLevel",
        "theme",
    ];
    for key in object.keys() {
        if !KNOWN.contains(&key.as_str()) {
            tracing::debug!(key, "ignoring unknown config key");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, Env, Mode, expand_path, load, load_with_last_good};
    use qgreet_proto::Monitors;
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn env() -> Env {
        Env::new("/home/test-user")
    }

    fn write_json(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create config directory");
        }
        fs::write(path, text).expect("write config file");
    }

    #[test]
    fn defaults_match_the_documented_schema_and_protocol_ui() {
        let config = Config::defaults(&env());

        assert_eq!(
            config.video_directories,
            vec![PathBuf::from("/home/test-user/qSets/qGreet")]
        );
        assert!(!config.recursive);
        assert_eq!(config.mode, Mode::Random);
        assert_eq!(config.fixed_file, None);
        assert_eq!(config.playback, 1);
        assert_eq!(config.volume, None);
        assert!(config.unmute_on_start);
        assert!(config.audio);
        assert_eq!(config.hwdec, "auto-safe");
        assert_eq!(config.dip_ms, 350);
        assert_eq!(config.monitors, Monitors::All);
        assert_eq!(config.user_name, None);
        assert_eq!(config.time_format, "%H:%M");
        assert_eq!(config.date_format, "%A, %-d %B");
        assert!(!config.poster);
        assert_eq!(config.poster_cache_mb, 64);
        assert!(config.blur);
        assert!(config.show_title);
        assert_eq!(config.unlock_threshold, 0.2);
        assert_eq!(config.max_lifetime_sec, 0);
        assert_eq!(config.log_level, "info");
        assert_eq!(config.theme, None);

        let ui = config.ui_config();
        assert_eq!(ui.user_name, None);
        assert_eq!(ui.time_format, "%H:%M");
        assert_eq!(ui.date_format, "%A, %-d %B");
        assert!(ui.blur && ui.audio);
        assert!(ui.show_title);
        assert_eq!(ui.unlock_threshold, 0.2);
        assert_eq!(ui.monitors, Monitors::All);
        assert_eq!(ui.hwdec, "auto-safe");
        assert_eq!(ui.dip_ms, 350);
    }

    #[test]
    fn accepts_video_directory_as_a_string_or_string_array_and_expands_home() {
        let single = Config::from_value(&json!({"videoDirectory": "~/clips/"}), &env());
        assert_eq!(
            single.video_directories,
            vec![PathBuf::from("/home/test-user/clips")]
        );

        let multiple = Config::from_value(
            &json!({"videoDirectory": ["$HOME/a", "${HOME}/b", "/mnt/c"]}),
            &env(),
        );
        assert_eq!(
            multiple.video_directories,
            vec![
                PathBuf::from("/home/test-user/a"),
                PathBuf::from("/home/test-user/b"),
                PathBuf::from("/mnt/c"),
            ]
        );
    }

    #[test]
    fn path_expansion_handles_home_forms_without_touching_other_variables() {
        assert_eq!(
            expand_path("~", Path::new("/home/u")),
            PathBuf::from("/home/u")
        );
        assert_eq!(
            expand_path("~/v/", Path::new("/home/u")),
            PathBuf::from("/home/u/v")
        );
        assert_eq!(
            expand_path("$HOME/v", Path::new("/home/u")),
            PathBuf::from("/home/u/v")
        );
        assert_eq!(
            expand_path("${HOME}/v", Path::new("/home/u")),
            PathBuf::from("/home/u/v")
        );
        assert_eq!(
            expand_path("$OTHER/v", Path::new("/home/u")),
            PathBuf::from("$OTHER/v")
        );
    }

    #[test]
    fn wrong_types_and_out_of_range_values_fall_back_per_key() {
        let config = Config::from_value(
            &json!({
                "videoDirectory": ["/valid", 9],
                "recursive": "yes",
                "mode": "shuffle",
                "playback": -1,
                "volume": 101,
                "unmuteOnStart": 0,
                "audio": "on",
                "hwdec": 4,
                "dipMs": 2001,
                "monitors": "internal",
                "poster": "yes",
                "posterCacheMb": 7,
                "blur": "off",
                "showTitle": "yes",
                "unlockThreshold": 0.9,
                "maxLifetimeSec": -1,
                "logLevel": "verbose"
            }),
            &env(),
        );

        assert_eq!(
            config.video_directories,
            Config::defaults(&env()).video_directories
        );
        assert!(!config.recursive);
        assert_eq!(config.mode, Mode::Random);
        assert_eq!(config.playback, 1);
        assert_eq!(config.volume, None);
        assert!(config.unmute_on_start && config.audio);
        assert_eq!(config.hwdec, "auto-safe");
        assert_eq!(config.dip_ms, 350);
        assert_eq!(config.monitors, Monitors::All);
        assert!(!config.poster && config.blur);
        assert!(config.show_title);
        assert_eq!(config.poster_cache_mb, 64);
        assert_eq!(config.unlock_threshold, 0.2);
        assert_eq!(config.max_lifetime_sec, 0);
        assert_eq!(config.log_level, "info");
    }

    #[test]
    fn accepts_all_modes_volume_null_and_documented_ranges() {
        let config = Config::from_value(
            &json!({
                "mode": "sequential",
                "playback": 0,
                "volume": 0,
                "dipMs": 0,
                "posterCacheMb": 1024,
                "unlockThreshold": 0.8,
                "maxLifetimeSec": 4294967295_u64,
                "monitors": ["DP-1", "HDMI-A-1"],
                "userName": "Test User",
                "showTitle": false
            }),
            &env(),
        );
        assert_eq!(config.mode, Mode::Sequential);
        assert_eq!(config.playback, 0);
        assert_eq!(config.volume, Some(0));
        assert_eq!(config.dip_ms, 0);
        assert_eq!(config.poster_cache_mb, 1024);
        assert_eq!(config.unlock_threshold, 0.8);
        assert_eq!(config.max_lifetime_sec, u32::MAX);
        assert_eq!(
            config.monitors,
            Monitors::Named(vec!["DP-1".into(), "HDMI-A-1".into()])
        );
        assert_eq!(config.user_name.as_deref(), Some("Test User"));
        assert!(!config.show_title);

        let fixed = Config::from_value(
            &json!({"mode": "fixed", "fixedFile": "clip.mp4", "volume": null}),
            &env(),
        );
        assert_eq!(fixed.mode, Mode::Fixed);
        assert_eq!(fixed.volume, None);
        assert_eq!(
            fixed.fixed_file,
            Some(PathBuf::from("/home/test-user/qSets/qGreet/clip.mp4"))
        );
    }

    #[test]
    fn fixed_file_resolves_relative_to_first_source_and_keeps_absolute_paths() {
        let relative = Config::from_value(
            &json!({"videoDirectory": ["/srv/one", "/srv/two"], "fixedFile": "nested/clip.mp4"}),
            &env(),
        );
        assert_eq!(
            relative.fixed_file,
            Some(PathBuf::from("/srv/one/nested/clip.mp4"))
        );

        let absolute = Config::from_value(
            &json!({"videoDirectory": "/srv/one", "fixedFile": "/other/clip.mp4"}),
            &env(),
        );
        assert_eq!(absolute.fixed_file, Some(PathBuf::from("/other/clip.mp4")));

        let escape = Config::from_value(
            &json!({"videoDirectory": "/srv/one", "fixedFile": "../../etc/passwd"}),
            &env(),
        );
        assert_eq!(escape.fixed_file, None);
    }

    #[test]
    fn theme_is_reserved_even_when_a_string_is_provided() {
        let config = Config::from_value(&json!({"theme": "future-theme"}), &env());
        assert_eq!(config.theme, None);
    }

    #[test]
    fn layers_system_user_then_override_per_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = dir.path().join("etc/config.json");
        let user = dir.path().join("home/config.json");
        let override_path = dir.path().join("dev/config.json");
        write_json(&system, r#"{"audio":false,"playback":2,"blur":false}"#);
        write_json(&user, r#"{"playback":3,"recursive":true}"#);
        write_json(&override_path, r#"{"playback":4,"blur":true}"#);
        let environment = Env {
            home: PathBuf::from("/home/test-user"),
            system_config: Some(system),
            user_config: Some(user),
            config_override: Some(override_path),
        };

        let (config, source) = load(&environment);
        assert!(!config.audio);
        assert_eq!(config.playback, 4);
        assert!(config.recursive && config.blur);
        assert!(source.ends_with("dev/config.json"));
    }

    #[test]
    fn show_title_hot_reloads_and_reaches_the_protocol_ui() {
        let dir = tempfile::tempdir().expect("tempdir");
        let override_path = dir.path().join("dev/config.json");
        write_json(&override_path, r#"{"showTitle":false}"#);
        let environment = Env {
            home: PathBuf::from("/home/test-user"),
            system_config: None,
            user_config: None,
            config_override: Some(override_path.clone()),
        };

        let (hidden, _) = load(&environment);
        assert!(!hidden.show_title);
        assert!(!hidden.ui_config().show_title);

        write_json(&override_path, r#"{"showTitle":true}"#);
        let (shown, _) = load(&environment);
        assert!(shown.show_title);
        assert!(shown.ui_config().show_title);
    }

    #[test]
    fn invalid_json_layer_is_ignored_whole_and_last_good_config_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let system = dir.path().join("etc/config.json");
        let override_path = dir.path().join("dev/config.json");
        write_json(&system, r#"{"audio":false,"playback":3}"#);
        write_json(&override_path, r#"{"audio":true,"playback":9"#);
        let environment = Env {
            home: PathBuf::from("/home/test-user"),
            system_config: Some(system),
            user_config: None,
            config_override: Some(override_path.clone()),
        };

        let (config, _) = load(&environment);
        assert!(!config.audio);
        assert_eq!(config.playback, 3);

        let previous = Config::from_value(&json!({"playback": 7}), &env());
        let (preserved, _) = load_with_last_good(&environment, &previous);
        assert_eq!(preserved, previous);
    }

    #[test]
    fn non_object_json_is_ignored_and_unknown_keys_do_not_change_defaults() {
        let config = Config::from_value(&json!({"repeat": true, "theme": "dark"}), &env());
        assert_eq!(config, Config::defaults(&env()));
        let non_object = Config::from_value(&json!(["not", "an", "object"]), &env());
        assert_eq!(non_object, Config::defaults(&env()));
    }

    #[test]
    fn a_missing_or_unreadable_layer_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let environment = Env {
            home: PathBuf::from("/home/test-user"),
            system_config: Some(dir.path().join("does-not-exist.json")),
            user_config: None,
            config_override: None,
        };
        let (config, source) = load(&environment);
        assert_eq!(config, Config::defaults(&environment));
        assert_eq!(source, "defaults");
    }

    proptest::proptest! {
        /// Arbitrary bytes in a config file must never panic; the loader is fail-open.
        #[test]
        fn arbitrary_config_bytes_never_panic(
            bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..8192)
        ) {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("config.json");
            fs::write(&path, &bytes).expect("write arbitrary config");
            let environment = Env {
                home: PathBuf::from("/home/test-user"),
                system_config: None,
                user_config: None,
                config_override: Some(path),
            };
            let previous = Config::defaults(&environment);
            let (loaded, _) = load_with_last_good(&environment, &previous);
            // Whether the bytes parsed or not, the result is always a valid config.
            proptest::prop_assert!((8..=1024).contains(&loaded.poster_cache_mb));
            proptest::prop_assert!(loaded.unlock_threshold.is_finite());
            proptest::prop_assert!(!loaded.video_directories.is_empty());
        }
    }
}
