//! Playlist/state policy: turns renderer events and scan results into `Play`
//! messages, and persists `pending` before every exit.

use qgreet_core::config::{Config, Env as ConfigEnv};
use qgreet_core::history::{self, History};
use qgreet_core::media::Entry;
use qgreet_core::paths::{self, Env as PathsEnv};
use qgreet_core::playlist::{Mode, Playlist};
use qgreet_core::poster_cache;
use qgreet_proto::SupervisorMsg;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentPlay {
    pub serial: u64,
    pub path: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConfigDelta {
    pub source_changed: bool,
    pub volume_changed: bool,
    pub fixed_switch: bool,
    pub ui_changed: bool,
}

pub struct Engine {
    pub cfg: Config,
    pub cfg_env: ConfigEnv,
    pub paths: PathsEnv,
    pub history_path: PathBuf,
    pub source_key: String,
    pub files: Vec<String>,
    pub playlist: Option<Playlist>,
    pub rng: fastrand::Rng,
    pub serial: u64,
    pub current: Option<CurrentPlay>,
    pub outbox: VecDeque<SupervisorMsg>,
    pub history: History,
    pub hello: bool,
    pub audio_sent: bool,
    pub volume_verified: bool,
    pub dry_run: bool,
    pub history_warned: bool,
    pub rescan_requested: bool,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Engine")
            .field("source_key", &self.source_key)
            .field("files", &self.files.len())
            .field("serial", &self.serial)
            .field("current", &self.current)
            .field("hello", &self.hello)
            .finish_non_exhaustive()
    }
}

impl Engine {
    pub fn new(cfg: Config, cfg_env: ConfigEnv, paths: PathsEnv, history: History) -> Self {
        let source_key = paths::source_set_key(&cfg.video_directories, cfg.recursive);
        let history_path = paths.history_path();
        let dry_run = std::env::var("QGREET_DRY_VOLUME").as_deref() == Ok("1");
        Self {
            cfg,
            cfg_env,
            paths,
            history_path,
            source_key,
            files: Vec::new(),
            playlist: None,
            rng: fastrand::Rng::new(),
            serial: 0,
            current: None,
            outbox: VecDeque::new(),
            history,
            hello: false,
            audio_sent: false,
            volume_verified: false,
            dry_run,
            history_warned: false,
            rescan_requested: false,
        }
    }

    pub fn fixed_file(&self) -> Option<String> {
        self.cfg
            .fixed_file
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// The poster belonging to the pre-picked video, only if the file exists.
    pub fn poster_for_spawn(&self) -> Option<PathBuf> {
        if !self.cfg.poster {
            return None;
        }
        // The poster must belong to the video we actually prime; a stale
        // `pending` used to show a different video for a moment.
        let (pending, reason) = self.spawn_pending()?;
        if reason != "ok" {
            return None;
        }
        let key = poster_cache::video_key(Path::new(pending)).ok()?;
        let poster = self.paths.poster_cache_dir().join(format!("{key}.poster"));
        poster.is_file().then_some(poster)
    }

    /// The cheap pre-scan check shared by `--first-video` and `--poster`.
    fn spawn_pending(&self) -> Option<(&str, &'static str)> {
        let pending = self.history.pending.as_deref()?;
        if self.cfg.mode != Mode::Random {
            return Some((pending, "mode"));
        }
        if self.history.source_key != self.source_key {
            return Some((pending, "source-mismatch"));
        }
        if self.history.played.iter().any(|played| played == pending) {
            return Some((pending, "played"));
        }
        if !Path::new(pending).is_file() {
            return Some((pending, "missing"));
        }
        Some((pending, "ok"))
    }

    /// The video this boot will play, if `pending` is still safe to start
    /// before the scan. The renderer primes it while Wayland comes up, so the
    /// first frame does not wait for the scan/hello/play round trip.
    ///
    /// This is deliberately cheap and conservative: a wrong answer only costs
    /// a preloaded file that is never shown, while a missing one costs startup
    /// latency. `Playlist::start` remains the authority.
    pub fn first_video_for_spawn(&self) -> Option<String> {
        let (pending, reason) = match self.spawn_pending() {
            Some((pending, reason)) => (Some(pending), reason),
            None => (None, "no-pending"),
        };
        let valid = reason == "ok";
        tracing::info!(
            pending = pending.unwrap_or("-"),
            pending_valid = valid,
            reason,
            "pending check"
        );
        valid.then(|| pending.unwrap_or_default().to_owned())
    }

    pub fn cache_dir(&self) -> Option<PathBuf> {
        self.cfg.poster.then(|| self.paths.poster_cache_dir())
    }

    pub fn on_hello(&mut self) {
        self.hello = true;
        if self.current.is_some() {
            self.replay_current();
        } else {
            self.start_if_ready();
        }
    }

    pub fn on_renderer_spawned(&mut self) {
        self.hello = false;
    }

    /// Initial scan (before or after Hello) or a rescan.
    pub fn accept_scan(&mut self, entries: Vec<Entry>, source_changed: bool) {
        let files = canonical_files(entries);
        self.files = files;
        if source_changed || self.playlist.is_none() {
            let mut playlist = Playlist::new(self.files.clone(), self.cfg.mode, self.fixed_file());
            if !source_changed {
                playlist.restore(&self.history, &self.source_key);
            }
            self.playlist = Some(playlist);
            if source_changed {
                self.current = None;
                self.start_if_ready();
            } else {
                self.start_if_ready();
            }
        } else {
            let changed = match &mut self.playlist {
                Some(playlist) => playlist.sync(self.files.clone(), &mut self.rng),
                None => false,
            };
            if changed
                && self.current.as_ref().is_some_and(|current| {
                    self.playlist
                        .as_ref()
                        .is_some_and(|playlist| playlist.current() != Some(current.path.as_str()))
                })
            {
                self.current = None;
            }
            if self.rescan_requested {
                self.rescan_requested = false;
                let immediate = self.playlist.is_some();
                if immediate {
                    self.play_next(false);
                }
            }
        }
    }

    pub fn start_if_ready(&mut self) {
        if !self.hello || self.current.is_some() {
            return;
        }
        if self.playlist.is_none() {
            return;
        }
        self.play_next(false);
    }

    pub fn replay_current(&mut self) {
        let Some(current) = self.current.clone() else {
            return;
        };
        self.serial = self.serial.saturating_add(1);
        let serial = self.serial;
        let next = self.peek_next();
        self.save_history("replay");
        self.current = Some(CurrentPlay {
            serial,
            path: current.path.clone(),
        });
        tracing::info!(serial, path = %current.path, "replaying video after renderer restart");
        self.outbox.push_back(SupervisorMsg::Play {
            serial,
            path: current.path,
            loops: self.cfg.playback,
            next,
        });
    }

    pub fn on_ended(&mut self, serial: u64) {
        match &self.current {
            Some(current) if current.serial == serial => {}
            Some(current) => {
                tracing::debug!(
                    serial,
                    current = current.serial,
                    "ignoring stale ended event"
                );
                return;
            }
            None => return,
        }
        if self.cfg.playback == 0 {
            tracing::debug!("ignoring ended for a forever-loop video");
            return;
        }
        self.play_next(true);
    }

    pub fn on_failed(&mut self, serial: u64) {
        if serial == 0 {
            tracing::warn!("renderer reported mpv init failure; keeping the gradient");
            return;
        }
        match &self.current {
            Some(current) if current.serial == serial => {}
            _ => {
                tracing::debug!(serial, "ignoring stale failed event");
                return;
            }
        }
        if let Some(current) = self.current.clone() {
            if let Some(playlist) = &mut self.playlist {
                playlist.mark_bad(&current.path);
            }
            tracing::warn!(
                serial,
                path = %current.path,
                "video failed; marked bad and picking the next"
            );
        }
        self.rescan_requested = true;
        self.play_next(true);
    }

    pub fn apply_config(&mut self, cfg: Config) -> ConfigDelta {
        let old_ui = self.cfg.ui_config();
        let old_source = self.source_key.clone();
        let old_volume = (self.cfg.volume, self.cfg.unmute_on_start);
        let old_mode = self.cfg.mode;
        let old_fixed = self.fixed_file();

        self.cfg = cfg;
        let new_source = paths::source_set_key(&self.cfg.video_directories, self.cfg.recursive);
        let source_changed = new_source != old_source;
        self.source_key = new_source;

        let ui_changed = self.cfg.ui_config() != old_ui;
        self.outbox.push_back(SupervisorMsg::Config {
            ui: self.cfg.ui_config(),
        });

        if source_changed {
            self.playlist = None;
            self.current = None;
            self.files.clear();
            return ConfigDelta {
                source_changed,
                volume_changed: (self.cfg.volume, self.cfg.unmute_on_start) != old_volume,
                fixed_switch: false,
                ui_changed,
            };
        }

        let fixed_switch = self.cfg.mode == Mode::Fixed
            && (old_mode != Mode::Fixed || old_fixed != self.fixed_file());
        let new_mode = self.cfg.mode;
        let new_fixed = self.fixed_file();
        if let Some(playlist) = &mut self.playlist {
            playlist.set_mode(new_mode, new_fixed);
        }
        if fixed_switch {
            self.play_next(false);
        }

        ConfigDelta {
            source_changed,
            volume_changed: (self.cfg.volume, self.cfg.unmute_on_start) != old_volume,
            fixed_switch,
            ui_changed,
        }
    }

    pub fn play_next(&mut self, advance: bool) {
        if !self.hello {
            return;
        }
        let Some(playlist) = &mut self.playlist else {
            return;
        };
        let picked = if advance {
            playlist.advance(&mut self.rng)
        } else {
            playlist.start(&mut self.rng)
        };
        let Some(path) = picked else {
            tracing::warn!("no playable videos; keeping the gradient");
            self.current = None;
            return;
        };
        let next = self.peek_next();
        self.serial = self.serial.saturating_add(1);
        let serial = self.serial;
        self.current = Some(CurrentPlay {
            serial,
            path: path.clone(),
        });
        self.save_history("play");
        tracing::info!(serial, path = %path, "sending play");
        self.outbox.push_back(SupervisorMsg::Play {
            serial,
            path,
            loops: self.cfg.playback,
            next,
        });
    }

    fn peek_next(&self) -> Option<String> {
        let playlist = self.playlist.clone()?;
        let mut preview = playlist;
        let mut rng = self.rng.clone();
        preview.advance(&mut rng)
    }

    pub fn save_history(&mut self, reason: &str) {
        let history = match &self.playlist {
            Some(playlist) => playlist.history(&self.source_key),
            None => self.history.clone(),
        };
        match history::save(&self.history_path, &history) {
            Ok(()) => {
                tracing::debug!(
                    reason,
                    path = %self.history_path.display(),
                    "history saved"
                );
                self.history = history;
            }
            Err(error) => {
                if !self.history_warned {
                    self.history_warned = true;
                    tracing::warn!(
                        path = %self.history_path.display(),
                        %error,
                        "history is unwritable; continuing in memory"
                    );
                }
            }
        }
    }

    /// Pick the next video without consuming it, then persist `pending`.
    pub fn prepare_exit(&mut self) {
        if let Some(playlist) = &mut self.playlist {
            let pending = playlist.pre_pick(&mut self.rng);
            if pending.is_some() {
                tracing::info!(pending = ?pending, "pre-picked the next video for the next boot");
            }
        }
        self.save_history("exit");
    }

    pub fn queue_config(&mut self) {
        self.outbox.push_back(SupervisorMsg::Config {
            ui: self.cfg.ui_config(),
        });
    }
}

fn canonical_files(entries: Vec<Entry>) -> Vec<String> {
    let mut files: Vec<String> = entries
        .into_iter()
        .map(|entry| {
            std::fs::canonicalize(&entry.path)
                .unwrap_or(entry.path)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    files.sort();
    files.dedup();
    files
}
