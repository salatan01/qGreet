//! Shared harness for the qgreetd integration tests.
//!
//! Every test gets a throwaway HOME/XDG tree, a fake renderer, a fake `wpctl`
//! and a fake `NOTIFY_SOCKET`, so no test can touch the developer's real session.

#![allow(dead_code)]
// This helper module is test-only, but clippy only recognises `#[test]`
// functions as tests, so the workspace's production lints would otherwise
// reject the assertions, `expect`s and panics a harness needs.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::print_stderr
)]

use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

pub const FAKE_MAGIC: &[u8] = &[0x1a, 0x45, 0xdf, 0xa3];

/// Locate the fake renderer next to the test binaries (`target/debug/`).
pub fn fake_render_path() -> PathBuf {
    if let Some(path) = std::env::var_os("QGREET_FAKE_RENDER") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current test executable");
    let mut dir = exe.parent().map(Path::to_path_buf);
    while let Some(candidate) = dir {
        let binary = candidate.join("qgreet-fake-render");
        if binary.is_file() {
            return binary;
        }
        // target/debug/deps/<test> -> target/debug
        dir = candidate.parent().map(Path::to_path_buf);
        if candidate.file_name().and_then(|name| name.to_str()) == Some("debug") {
            break;
        }
    }
    panic!(
        "qgreet-fake-render not found; run `cargo build -p qgreet-fake-render` (or set QGREET_FAKE_RENDER)"
    );
}

pub struct Harness {
    pub dir: TempDir,
    pub home: PathBuf,
    pub state_home: PathBuf,
    pub cache_home: PathBuf,
    pub config: PathBuf,
    pub videos: PathBuf,
    pub fake_log: PathBuf,
    pub supervisor_log: PathBuf,
    pub notify_path: PathBuf,
    pub wpctl: PathBuf,
    pub wpctl_marker: PathBuf,
    pub modes: String,
    pub dry_volume: bool,
    pub extra_env: Vec<(String, String)>,
    pub once: bool,
    child: Option<Child>,
    status: Option<ExitStatus>,
    notify: UnixDatagram,
}

impl Harness {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        let state_home = dir.path().join("state");
        let cache_home = dir.path().join("cache");
        let config = dir.path().join("config.json");
        let videos = dir.path().join("videos");
        let fake_log = dir.path().join("fake.log");
        let supervisor_log = dir.path().join("supervisor.log");
        let notify_path = dir.path().join("notify.sock");
        let wpctl = dir.path().join("wpctl");
        let wpctl_marker = dir.path().join("wpctl-called");
        for path in [&home, &state_home, &cache_home, &videos] {
            std::fs::create_dir_all(path).expect("create test directory");
        }
        let notify = UnixDatagram::bind(&notify_path).expect("bind fake notify socket");
        notify
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("notify timeout");

        let harness = Self {
            dir,
            home,
            state_home,
            cache_home,
            config: config.clone(),
            videos: videos.clone(),
            fake_log,
            supervisor_log,
            notify_path,
            wpctl,
            wpctl_marker,
            modes: "normal".into(),
            dry_volume: true,
            extra_env: Vec::new(),
            once: false,
            child: None,
            status: None,
            notify,
        };
        harness.install_failing_wpctl();
        harness.write_config(json!({
            "videoDirectory": [videos],
            "mode": "random",
            "playback": 1,
            "volume": null,
            "audio": true,
            "poster": true,
            "maxLifetimeSec": 0
        }));
        harness
    }

    pub fn history_path(&self) -> PathBuf {
        self.state_home.join("qgreet/history.json")
    }

    pub fn poster_dir(&self) -> PathBuf {
        self.cache_home.join("qgreet/posters")
    }

    /// A `wpctl` that records the call and then fails, so any invocation is visible.
    pub fn install_failing_wpctl(&self) {
        self.install_wpctl_script(
            "#!/bin/sh\n\
             echo invoked >> \"$QGREET_WPCTL_MARKER\"\n\
             exit 1\n",
        );
    }

    /// A `wpctl` that actually stores the volume and reads it back.
    ///
    /// Pure POSIX `sh` on purpose: the child runs with a fixed `PATH` that has no
    /// `cat`/`awk`/`tr`, and none of those exist in the Nix build sandbox, so the
    /// fake must not shell out to them.
    pub fn install_working_wpctl(&self) {
        let state = self.dir.path().join("wpctl-state");
        let script = format!(
            "#!/bin/sh\n\
             echo invoked >> \"$QGREET_WPCTL_MARKER\"\n\
             case \"$1\" in\n\
               set-volume) v=${{5%\\%}}; printf '%s\\n' \"$v\" > '{state}' ;;\n\
               set-mute) : ;;\n\
               get-volume) v=0; [ -r '{state}' ] && read -r v < '{state}';\n\
                 printf 'Volume: %d.%02d\\n' \"$((v/100))\" \"$((v%100))\" ;;\n\
             esac\n",
            state = state.display()
        );
        self.install_wpctl_script(&script);
    }

    /// A `wpctl` that accepts commands but never reports the requested volume.
    pub fn install_mismatching_wpctl(&self) {
        self.install_wpctl_script(
            "#!/bin/sh\n\
             echo invoked >> \"$QGREET_WPCTL_MARKER\"\n\
             case \"$1\" in\n\
               get-volume) echo 'Volume: 0.01' ;;\n\
             esac\n\
             exit 0\n",
        );
    }

    fn install_wpctl_script(&self, script: &str) {
        std::fs::write(&self.wpctl, script).expect("write fake wpctl");
        std::fs::set_permissions(&self.wpctl, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake wpctl");
    }

    pub fn write_config(&self, value: Value) {
        let temp = self.config.with_extension("json.tmp");
        std::fs::write(
            &temp,
            serde_json::to_vec_pretty(&value).expect("config json"),
        )
        .expect("write config temp");
        std::fs::rename(&temp, &self.config).expect("replace config");
    }

    pub fn video_path(&self, directory: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(directory).expect("create video dir");
        let path = directory.join(name);
        let mut bytes = FAKE_MAGIC.to_vec();
        bytes.resize(64, 0);
        std::fs::write(&path, bytes).expect("write fake video");
        path
    }

    pub fn add_videos(&self, names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| self.video_path(&self.videos, name))
            .collect()
    }

    pub fn env(&mut self, key: &str, value: impl Into<String>) {
        self.extra_env.push((key.into(), value.into()));
    }

    pub fn spawn(&mut self) {
        assert!(self.child.is_none(), "supervisor already spawned");
        let log = std::fs::File::create(&self.supervisor_log).expect("supervisor log");
        let err = log.try_clone().expect("clone log");

        let mut command = Command::new(env!("CARGO_BIN_EXE_qgreetd"));
        command
            .arg("--render")
            .arg(fake_render_path())
            .arg("--config")
            .arg(&self.config)
            .arg("--windowed")
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_STATE_HOME", &self.state_home)
            .env("XDG_CACHE_HOME", &self.cache_home)
            .env("PATH", "/usr/bin:/bin:/run/current-system/sw/bin")
            .env("RUST_LOG", "qgreetd=debug,qgreet_core=debug")
            .env("QGREET_DRY_VOLUME", if self.dry_volume { "1" } else { "0" })
            .env("QGREET_WPCTL", &self.wpctl)
            .env("QGREET_WPCTL_MARKER", &self.wpctl_marker)
            .env("NOTIFY_SOCKET", &self.notify_path)
            .env("QGREET_FAKE_LOG", &self.fake_log)
            .env("QGREET_FAKE_MODES", &self.modes)
            .env("QGREET_FAKE_COUNTER", self.dir.path().join("fake-run"))
            .env("QGREET_FAKE_HISTORY", self.history_path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(err));
        if self.once {
            command.arg("--once");
        }
        for (key, value) in &self.extra_env {
            command.env(key, value);
        }
        command.process_group(0);
        let child = command.spawn().expect("spawn qgreetd");
        let _log = log;
        self.child = Some(child);
    }

    pub fn supervisor_pid(&self) -> u32 {
        self.child.as_ref().expect("supervisor running").id()
    }

    /// Start the supervisor again in the same HOME/XDG tree (same history and
    /// poster cache), after it has exited. Used to assert across a restart.
    pub fn respawn(&mut self) {
        assert!(
            self.status.is_some(),
            "supervisor must have exited before respawn"
        );
        self.child = None;
        self.status = None;
        self.spawn();
    }

    pub fn signal_term(&self) {
        let pid = self.supervisor_pid();
        nix_kill(pid, 15);
    }

    pub fn signal_int(&self) {
        let pid = self.supervisor_pid();
        nix_kill(pid, 2);
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        if let Some(status) = self.status {
            return status;
        }
        let deadline = Instant::now() + timeout;
        let child = self.child.as_mut().expect("supervisor running");
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.status = Some(status);
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "supervisor did not exit within {timeout:?}; log:\n{}",
                self.supervisor_log_text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn is_running(&mut self) -> bool {
        if self.status.is_some() {
            return false;
        }
        let child = self.child.as_mut().expect("supervisor spawned");
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                self.status = Some(status);
                false
            }
            None => true,
        }
    }

    pub fn fake_events(&self) -> Vec<Value> {
        let Ok(text) = std::fs::read_to_string(&self.fake_log) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    pub fn wait_for_fake(&self, timeout: Duration, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(event) = self
                .fake_events()
                .into_iter()
                .find(|event| predicate(event))
            {
                return event;
            }
            assert!(
                Instant::now() < deadline,
                "no matching fake event within {timeout:?}; fake log:\n{}\nsupervisor log:\n{}",
                std::fs::read_to_string(&self.fake_log).unwrap_or_default(),
                self.supervisor_log_text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn plays(&self) -> Vec<Value> {
        self.fake_events()
            .into_iter()
            .filter(|event| event["event"] == "play")
            .collect()
    }

    pub fn wait_for_play(&self, serial: u64, timeout: Duration) -> Value {
        self.wait_for_fake(timeout, |event| {
            event["event"] == "play" && event["serial"] == serial
        })
    }

    pub fn supervisor_log_text(&self) -> String {
        std::fs::read_to_string(&self.supervisor_log).unwrap_or_default()
    }

    pub fn wait_for_log(&self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if self.supervisor_log_text().contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "supervisor log never contained {needle:?} within {timeout:?}:\n{}",
                self.supervisor_log_text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn wait_for_notify(&self, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        let mut buffer = [0u8; 1024];
        loop {
            match self.notify.recv(&mut buffer) {
                Ok(size) => return String::from_utf8_lossy(&buffer[..size]).into_owned(),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => panic!("fake notify socket failed: {error}"),
            }
            assert!(
                Instant::now() < deadline,
                "no READY notification within {timeout:?}; supervisor log:\n{}",
                self.supervisor_log_text()
            );
        }
    }

    pub fn history(&self) -> Option<Value> {
        let text = std::fs::read_to_string(self.history_path()).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn fake_pids(&self) -> Vec<u32> {
        self.fake_events()
            .iter()
            .filter_map(|event| {
                if event["event"] == "spawn" || event["event"] == "child" {
                    event["pid"].as_u64().map(|pid| pid as u32)
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn contains_in_supervisor_log(&self, needle: &str) -> bool {
        self.supervisor_log_text().contains(needle)
    }
}

pub fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

pub fn wait_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !process_exists(pid)
}

fn nix_kill(pid: u32, signal: i32) {
    // SIGINT(2)/SIGTERM(15)/SIGKILL(9) only; the test harness never targets
    // anything else.
    let status = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(pid.to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{signal} {pid} failed");
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut()
            && self.status.is_none()
        {
            let result = child.kill();
            let _ignored = result;
            let _reaped = child.wait();
        }
        for pid in self.fake_pids() {
            if process_exists(pid) {
                let _status = Command::new("kill")
                    .arg("-KILL")
                    .arg(format!("-{pid}"))
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}
