//! Drives the real binary over stdio, exactly like the QML shell does.

use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

struct Core {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
}

impl Core {
    fn spawn(envs: &[(&str, String)]) -> Core {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_qgreet-core"));
        cmd.env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let v: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-JSON line {line:?}: {e}"));
                if tx.send(v).is_err() {
                    break;
                }
            }
        });
        Core { child, stdin, rx }
    }

    fn send(&mut self, line: &str) {
        let s = self.stdin.as_mut().unwrap();
        writeln!(s, "{line}").unwrap();
        s.flush().unwrap();
    }

    fn next(&self) -> Value {
        self.rx.recv_timeout(Duration::from_secs(10)).expect("timed out waiting for an event")
    }

    /// Next event with the given tag, skipping others.
    fn next_ev(&self, ev: &str) -> Value {
        loop {
            let v = self.next();
            if v["ev"] == ev {
                return v;
            }
        }
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn fake_mp4(dir: &std::path::Path, name: &str) {
    let mut v = vec![0, 0, 0, 0x18];
    v.extend_from_slice(b"ftypisom");
    v.extend_from_slice(&[0; 16]);
    fs::write(dir.join(name), v).unwrap();
}

struct Setup {
    _root: tempfile::TempDir,
    vids: std::path::PathBuf,
    envs: Vec<(&'static str, String)>,
}

fn setup(n: usize, config: &str) -> Setup {
    let root = tempfile::tempdir().unwrap();
    let vids = root.path().join("vids");
    fs::create_dir(&vids).unwrap();
    for i in 0..n {
        fake_mp4(&vids, &format!("v{i}.mp4"));
    }
    let cfg_path = root.path().join("config.json");
    let cfg = config.replace("VIDS", &vids.display().to_string());
    fs::write(&cfg_path, cfg).unwrap();
    let envs = vec![
        ("HOME", root.path().display().to_string()),
        ("XDG_STATE_HOME", root.path().join("state").display().to_string()),
        ("QGREET_CONFIG", cfg_path.display().to_string()),
        ("PATH", "/usr/bin:/bin".to_string()),
    ];
    Setup { _root: root, vids, envs }
}

fn name_of(v: &Value) -> String {
    v["name"].as_str().unwrap().to_string()
}

#[test]
fn startup_sequence_config_then_play_then_audio() {
    let s = setup(3, r#"{"videoDirectory":"VIDS","playCount":2}"#);
    let core = Core::spawn(&s.envs);
    let cfg = core.next();
    assert_eq!(cfg["ev"], "config");
    assert_eq!(cfg["config"]["playCount"], 2);
    assert_eq!(cfg["version"], env!("CARGO_PKG_VERSION"));
    let play = core.next_ev("play");
    assert_eq!(play["loops"], 2);
    assert!(play["url"].as_str().unwrap().starts_with("file://"));
    let audio = core.next_ev("audio");
    assert_eq!(audio["enabled"], true);
}

#[test]
fn ended_walks_the_whole_library_without_repeats() {
    let s = setup(4, r#"{"videoDirectory":"VIDS"}"#);
    let mut core = Core::spawn(&s.envs);
    let mut seen = HashSet::new();
    let mut play = core.next_ev("play");
    for _ in 0..4 {
        assert!(seen.insert(name_of(&play)), "repeat inside one cycle");
        let serial = play["serial"].as_u64().unwrap();
        core.send(&format!(r#"{{"cmd":"ended","serial":{serial}}}"#));
        play = core.next_ev("play");
    }
}

#[test]
fn garbage_on_stdin_is_ignored() {
    let s = setup(2, r#"{"videoDirectory":"VIDS"}"#);
    let mut core = Core::spawn(&s.envs);
    let play = core.next_ev("play");
    core.send("this is not json");
    core.send(r#"{"cmd":"explode"}"#);
    core.send("");
    let serial = play["serial"].as_u64().unwrap();
    core.send(&format!(r#"{{"cmd":"ended","serial":{serial}}}"#));
    assert_eq!(core.next_ev("play")["serial"].as_u64().unwrap(), serial + 1);
}

#[test]
fn empty_folder_reports_idle_and_recovers_when_a_video_appears() {
    let s = setup(0, r#"{"videoDirectory":"VIDS"}"#);
    let mut core = Core::spawn(&s.envs);
    assert_eq!(core.next_ev("idle")["ev"], "idle");
    fake_mp4(&s.vids, "late.mp4");
    core.send(r#"{"cmd":"rescan"}"#);
    assert_eq!(name_of(&core.next_ev("play")), "late.mp4");
}

#[test]
fn invalid_config_still_starts_with_defaults() {
    let s = setup(1, "{ this is : not json");
    let core = Core::spawn(&s.envs);
    let cfg = core.next();
    assert_eq!(cfg["ev"], "config");
    assert!(cfg["source"].as_str().unwrap().starts_with("defaults"));
    assert_eq!(cfg["config"]["mode"], "random");
}

#[test]
fn exits_when_stdin_closes() {
    let s = setup(1, r#"{"videoDirectory":"VIDS"}"#);
    let mut core = Core::spawn(&s.envs);
    core.next_ev("play");
    core.close_stdin();
    for _ in 0..100 {
        if core.child.try_wait().unwrap().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("core outlived its parent's stdin");
}

#[test]
fn quit_command_exits_cleanly() {
    let s = setup(1, r#"{"videoDirectory":"VIDS"}"#);
    let mut core = Core::spawn(&s.envs);
    core.next_ev("play");
    core.send(r#"{"cmd":"quit"}"#);
    for _ in 0..100 {
        if let Some(st) = core.child.try_wait().unwrap() {
            assert!(st.success());
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("core did not quit");
}

#[test]
fn history_survives_a_real_process_restart() {
    let s = setup(5, r#"{"videoDirectory":"VIDS"}"#);
    let mut played = HashSet::new();
    for round in 0..2 {
        let mut core = Core::spawn(&s.envs);
        let mut play = core.next_ev("play");
        let n = if round == 0 { 3 } else { 2 };
        for i in 0..n {
            assert!(played.insert(name_of(&play)), "repeat across restart in round {round}");
            if i + 1 < n {
                let serial = play["serial"].as_u64().unwrap();
                core.send(&format!(r#"{{"cmd":"ended","serial":{serial}}}"#));
                play = core.next_ev("play");
            }
        }
    }
    assert_eq!(played.len(), 5);
}

fn fake_wpctl(dir: &std::path::Path, ok: bool) -> String {
    let body = if ok {
        r#"#!/bin/sh
case "$1" in
  get-volume) echo "Volume: 0.30" ;;
esac
exit 0
"#
    } else {
        "#!/bin/sh\nexit 1\n"
    };
    let p = dir.join("wpctl");
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p.display().to_string()
}

#[test]
fn startup_volume_unmutes_audio_only_after_it_is_confirmed() {
    let s = setup(1, r#"{"videoDirectory":"VIDS","startupVolume":30}"#);
    let w = fake_wpctl(s._root.path(), true);
    let mut envs = s.envs.clone();
    envs.push(("QGREET_WPCTL", w));
    let core = Core::spawn(&envs);
    core.next_ev("play"); // playback never waits for the volume job
    assert_eq!(core.next_ev("audio")["enabled"], true);
}

#[test]
fn failed_startup_volume_keeps_audio_disabled() {
    let s = setup(1, r#"{"videoDirectory":"VIDS","startupVolume":30}"#);
    let w = fake_wpctl(s._root.path(), false);
    let mut envs = s.envs.clone();
    envs.push(("QGREET_WPCTL", w));
    let core = Core::spawn(&envs);
    core.next_ev("play");
    // 12 attempts x 500ms retry delay
    let audio = core.rx.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(audio["ev"], "audio");
    assert_eq!(audio["enabled"], false);
}

#[test]
fn muted_config_never_enables_audio() {
    let s = setup(1, r#"{"videoDirectory":"VIDS","muted":true}"#);
    let core = Core::spawn(&s.envs);
    assert_eq!(core.next_ev("audio")["enabled"], false);
}

#[test]
fn preview_mode_does_not_touch_volume_or_history() {
    let s = setup(2, r#"{"videoDirectory":"VIDS","startupVolume":30}"#);
    let w = fake_wpctl(s._root.path(), false); // would fail if it were called
    let mut envs = s.envs.clone();
    envs.push(("QGREET_WPCTL", w));
    envs.push(("QGREET_PREVIEW", "1".to_string()));
    let core = Core::spawn(&envs);
    core.next_ev("play");
    assert_eq!(core.next_ev("audio")["enabled"], true);
    assert!(!s._root.path().join("state/qgreet/history.json").exists());
}
