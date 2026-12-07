//! M2 acceptance tests: config hot reload, pending/poster across restarts,
//! volume gating, READY fallback, max lifetime and source changes.

mod common;

use common::Harness;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

const SHORT: Duration = Duration::from_secs(8);

fn config(videos: &Path, playback: u32) -> Value {
    json!({
        "videoDirectory": [videos],
        "mode": "random",
        "playback": playback,
        "volume": null,
        "audio": true,
        "poster": true
    })
}

fn spawn_args(harness: &Harness, run: u64) -> Vec<String> {
    harness
        .fake_events()
        .into_iter()
        .find(|event| event["event"] == "spawn" && event["run"] == run)
        .and_then(|event| event.get("args").and_then(Value::as_array).cloned())
        .map(|args| {
            args.iter()
                .filter_map(|arg| arg.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let index = args.iter().position(|arg| arg == flag)?;
    args.get(index + 1).map(String::as_str)
}

#[test]
fn config_hot_reload_of_ui_settings_does_not_replay() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv"]);
    harness.write_config(config(&harness.videos, 0));
    harness.spawn();

    harness.wait_for_play(1, SHORT);
    let mut reloaded = config(&harness.videos, 0);
    reloaded["userName"] = json!("neo");
    harness.write_config(reloaded);

    let event = harness.wait_for_fake(SHORT, |event| {
        event["event"] == "config" && event["ui"]["userName"] == "neo"
    });
    assert_eq!(event["ui"]["userName"], "neo");
    assert_eq!(
        harness.plays().len(),
        1,
        "a UI-only reload must not send a new play"
    );

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn source_change_while_playback_zero_plays_the_new_set_immediately() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv"]);
    let other = harness.dir.path().join("other-videos");
    harness.video_path(&other, "c.mkv");
    harness.video_path(&other, "d.mkv");

    harness.write_config(config(&harness.videos, 0));
    harness.spawn();
    let first = harness.wait_for_play(1, SHORT);
    let first_path = first["path"].as_str().expect("path in play");
    assert!(
        first_path.starts_with(harness.videos.to_string_lossy().as_ref()),
        "first play comes from the original set: {first}"
    );

    harness.write_config(config(&other, 0));
    let other_prefix = other.to_string_lossy().into_owned();
    let switched = harness.wait_for_fake(Duration::from_secs(6), |event| {
        event["event"] == "play"
            && event["path"]
                .as_str()
                .is_some_and(|path| path.starts_with(&other_prefix))
    });
    assert_ne!(switched["serial"], 1, "the switch is a fresh play");
    assert_eq!(switched["loops"], 0);

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn pending_is_replayed_and_poster_args_follow_the_cache_file() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv", "c.mkv"]);
    harness.modes = "unlock;normal;normal".into();
    harness.write_config(config(&harness.videos, 0));
    harness.spawn();

    harness.wait_for_play(1, SHORT);
    assert!(harness.wait_exit(Duration::from_secs(5)).success());
    let history = harness.history().expect("history written on unlock");
    let pending = history["pending"]
        .as_str()
        .expect("pending is written on unlock")
        .to_owned();
    assert_ne!(history["last"].as_str(), Some(pending.as_str()));

    // A cached poster for the pending video must be handed to the renderer.
    let key = qgreet_core::poster_cache::video_key(Path::new(&pending)).expect("poster key");
    let poster = harness.poster_dir().join(format!("{key}.poster"));
    std::fs::create_dir_all(harness.poster_dir()).expect("poster dir");
    std::fs::write(&poster, b"QGP1 poster").expect("write poster");

    harness.respawn();
    let replay =
        harness.wait_for_fake(SHORT, |event| event["event"] == "play" && event["run"] == 1);
    assert_eq!(
        replay["path"].as_str(),
        Some(pending.as_str()),
        "the first play after a restart is the pending video"
    );
    let args = spawn_args(&harness, 1);
    assert_eq!(
        flag_value(&args, "--poster"),
        Some(poster.to_string_lossy().as_ref()),
        "the existing poster is passed to the renderer: {args:?}"
    );
    assert!(
        flag_value(&args, "--cache-dir").is_some(),
        "--cache-dir accompanies an enabled poster cache: {args:?}"
    );
    assert_eq!(
        flag_value(&args, "--first-video"),
        Some(pending.as_str()),
        "the renderer primes the pending video before the scan: {args:?}"
    );
    assert_eq!(
        flag_value(&args, "--loops"),
        Some("0"),
        "--first-video gets the configured loop count: {args:?}"
    );

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());

    // With no poster file, the next start must not pass --poster.
    std::fs::remove_file(&poster).expect("remove poster");
    harness.respawn();
    let next = harness.history().expect("history after the second run");
    let pending = next["pending"]
        .as_str()
        .expect("pending after the second run");
    let replay =
        harness.wait_for_fake(SHORT, |event| event["event"] == "play" && event["run"] == 2);
    assert_eq!(replay["path"].as_str(), Some(pending));
    let args = spawn_args(&harness, 2);
    assert!(
        flag_value(&args, "--poster").is_none(),
        "no poster file means no --poster: {args:?}"
    );
    assert!(flag_value(&args, "--cache-dir").is_some());

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn poster_off_still_primes_the_pending_video() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv", "c.mkv"]);
    harness.modes = "unlock;normal".into();
    harness.write_config(config(&harness.videos, 0));
    harness.spawn();

    harness.wait_for_play(1, SHORT);
    assert!(harness.wait_exit(Duration::from_secs(5)).success());
    let pending = harness.history().expect("history written on unlock")["pending"]
        .as_str()
        .expect("pending is written on unlock")
        .to_owned();

    let mut off = config(&harness.videos, 0);
    off["poster"] = json!(false);
    harness.write_config(off);
    harness.respawn();
    let replay =
        harness.wait_for_fake(SHORT, |event| event["event"] == "play" && event["run"] == 1);
    assert_eq!(replay["path"].as_str(), Some(pending.as_str()));

    let args = spawn_args(&harness, 1);
    assert!(
        flag_value(&args, "--poster").is_none() && flag_value(&args, "--cache-dir").is_none(),
        "a disabled poster passes neither --poster nor --cache-dir: {args:?}"
    );
    assert_eq!(
        flag_value(&args, "--first-video"),
        Some(pending.as_str()),
        "priming does not depend on the poster: {args:?}"
    );

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn dry_run_never_invokes_wpctl_and_never_enables_audio() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    let mut cfg = config(&harness.videos, 0);
    cfg["volume"] = json!(80);
    harness.write_config(cfg);
    assert!(harness.dry_volume, "the harness must exercise dry-run");
    harness.spawn();

    harness.wait_for_play(1, SHORT);
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        !harness.wpctl_marker.exists(),
        "dry-run must not execute wpctl"
    );
    assert!(
        !harness
            .fake_events()
            .iter()
            .any(|event| event["event"] == "audio" && event["enabled"] == true),
        "dry-run keeps audio muted"
    );
    assert!(harness.contains_in_supervisor_log("dry-run"));

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn audio_is_enabled_only_after_volume_read_back() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.dry_volume = false;
    harness.install_working_wpctl();
    let mut cfg = config(&harness.videos, 0);
    cfg["volume"] = json!(80);
    harness.write_config(cfg);
    harness.spawn();

    harness.wait_for_fake(SHORT, |event| {
        event["event"] == "audio" && event["enabled"] == true
    });
    assert!(harness.wpctl_marker.exists(), "wpctl was invoked");
    assert!(harness.contains_in_supervisor_log("volume verified by read-back"));

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn audio_stays_muted_when_the_read_back_never_matches() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.dry_volume = false;
    harness.install_mismatching_wpctl();
    let mut cfg = config(&harness.videos, 0);
    cfg["volume"] = json!(80);
    harness.write_config(cfg);
    harness.spawn();

    harness.wait_for_play(1, SHORT);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(harness.wpctl_marker.exists(), "wpctl was invoked");
    assert!(
        !harness
            .fake_events()
            .iter()
            .any(|event| event["event"] == "audio" && event["enabled"] == true),
        "unverified volume must keep audio muted"
    );

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn ready_is_sent_after_five_seconds_without_a_first_frame() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.modes = "no-first-frame".into();
    harness.write_config(config(&harness.videos, 0));
    harness.spawn();

    let ready = harness.wait_for_notify(Duration::from_secs(8));
    assert_eq!(ready.trim(), "READY=1");
    assert!(harness.contains_in_supervisor_log("no first frame after 5 s"));
    assert!(
        !harness
            .fake_events()
            .iter()
            .any(|event| event["event"] == "first-frame"),
        "the fake never sent firstFrame in this mode"
    );

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn ready_waits_for_the_cap_when_the_renderer_reports_no_outputs() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.modes = "no-outputs,no-first-frame".into();
    // Keep the test quick while still proving the 5 s fallback was skipped:
    // the cap must be > READY_FALLBACK (5 s), which it is here (8 s).
    harness.env("QGREET_READY_NO_OUTPUTS_SEC", "8");
    harness.write_config(config(&harness.videos, 0));
    harness.spawn();

    let started = Instant::now();
    let ready = harness.wait_for_notify(Duration::from_secs(16));
    let elapsed = started.elapsed();
    assert_eq!(ready.trim(), "READY=1");
    assert!(
        elapsed >= Duration::from_secs(7),
        "READY was sent at {elapsed:?}, before the no-outputs cap (5 s fallback not skipped)"
    );
    assert!(
        harness
            .supervisor_log_text()
            .contains("renderer reports no outputs yet"),
        "the supervisor must log why it is holding READY"
    );
    assert!(
        !harness
            .supervisor_log_text()
            .contains("no first frame after 5 s"),
        "the 5 s fallback must not fire while no outputs were reported"
    );
    assert!(
        !harness
            .fake_events()
            .iter()
            .any(|event| event["event"] == "first-frame"),
        "the fake never sent firstFrame in this mode"
    );

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn max_lifetime_quits_cleanly_and_writes_pending() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv"]);
    let mut cfg = config(&harness.videos, 0);
    cfg["maxLifetimeSec"] = json!(1);
    harness.write_config(cfg);
    harness.spawn();

    harness.wait_for_play(1, SHORT);
    let status = harness.wait_exit(Duration::from_secs(6));
    assert!(status.success(), "maxLifetimeSec must fail open");
    harness.wait_for_fake(Duration::from_secs(2), |event| event["event"] == "quit");
    assert!(
        harness
            .history()
            .and_then(|history| history["pending"].as_str().map(str::to_owned))
            .is_some(),
        "pending is written before a max-lifetime exit"
    );
}
