//! M2 acceptance tests: restart policy, watchdogs, exit codes, signals and unlock.

mod common;

use common::{Harness, wait_gone};
use serde_json::json;
use std::time::{Duration, Instant};

fn base(harness: &Harness) -> serde_json::Value {
    json!({
        "videoDirectory": [harness.videos.clone()],
        "mode": "random",
        "playback": 1,
        "volume": null,
        "audio": true,
        "poster": true
    })
}

#[test]
fn one_crash_restarts_and_plays() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "crash-after=0.2;normal".into();
    harness.spawn();

    harness.wait_for_fake(Duration::from_secs(10), |event| {
        event["event"] == "spawn" && event["run"] == 1
    });
    harness.wait_for_play(1, Duration::from_secs(10));
    let spawns = harness
        .fake_events()
        .into_iter()
        .filter(|event| event["event"] == "spawn")
        .count();
    assert!(spawns >= 2, "the renderer must have been restarted");

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn three_crashes_within_60s_fail_open() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "crash-after=0.05".into();
    harness.spawn();

    let status = harness.wait_exit(Duration::from_secs(15));
    assert!(status.success(), "fail-open must exit 0");
    harness.wait_for_log("failed three times within 60 s", Duration::from_secs(2));
    let spawns = harness
        .fake_events()
        .into_iter()
        .filter(|event| event["event"] == "spawn")
        .count();
    assert_eq!(spawns, 3, "exactly three attempts before failing open");
}

#[test]
fn missing_heartbeats_are_killed_within_five_to_six_seconds() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "hang".into();
    harness.spawn();

    harness.wait_for_fake(Duration::from_secs(5), |event| event["event"] == "hang");
    harness.wait_for_log("no heartbeat for 5 s", Duration::from_secs(8));
    assert!(harness.contains_in_supervisor_log("renderer failure counted"));
    let log = harness.supervisor_log_text();
    let line = log
        .lines()
        .find(|line| line.contains("no heartbeat for 5 s"))
        .expect("watchdog log line");
    let missed = parse_field(line, "missed_ms").expect("missed_ms in the log");
    assert!(
        (5_000..=6_500).contains(&missed),
        "heartbeat watchdog fired after {missed} ms, expected 5-6.5 s"
    );

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn never_hello_counts_as_a_failure_after_five_seconds() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "never-hello".into();
    harness.spawn();

    harness.wait_for_log("did not send hello within 5 s", Duration::from_secs(8));
    assert!(harness.contains_in_supervisor_log("renderer failure counted"));
    let log = harness.supervisor_log_text();
    let line = log
        .lines()
        .find(|line| line.contains("did not send hello within 5 s"))
        .expect("hello watchdog log line");
    let elapsed = parse_field(line, "elapsed_ms").expect("elapsed_ms in the log");
    assert!(
        (5_000..=6_500).contains(&elapsed),
        "hello watchdog fired after {elapsed} ms, expected 5-6.5 s"
    );

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn exit_code_10_and_clean_exit_do_not_restart() {
    for (mode, spawns) in [("exit=10", 1u32), ("exit=0", 1u32)] {
        let mut harness = Harness::new();
        harness.add_videos(&["a.mkv"]);
        harness.write_config(base(&harness));
        harness.modes = mode.into();
        harness.spawn();

        let status = harness.wait_exit(Duration::from_secs(5));
        assert!(status.success(), "{mode}: supervisor must exit 0");
        let count = harness
            .fake_events()
            .into_iter()
            .filter(|event| event["event"] == "spawn")
            .count();
        assert_eq!(count, spawns as usize, "{mode}: no restart");
    }
}

#[test]
fn unlocked_exits_zero_and_leaves_pending() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv", "c.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "unlock".into();
    harness.spawn();

    harness.wait_for_play(1, Duration::from_secs(5));
    let status = harness.wait_exit(Duration::from_secs(5));
    assert!(status.success(), "unlock must exit 0");
    harness.wait_for_fake(Duration::from_secs(2), |event| event["event"] == "unlocked");

    let history = harness.history().expect("history written on unlock");
    let pending = history["pending"].as_str().expect("pending is written");
    assert!(
        pending.starts_with(harness.videos.to_string_lossy().as_ref()),
        "pending is a configured video: {pending}"
    );
    assert_ne!(history["last"].as_str(), Some(pending));
}

#[test]
fn sigterm_sends_quit_and_exits_within_one_second() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    harness.spawn();
    harness.wait_for_play(1, Duration::from_secs(5));

    let started = Instant::now();
    harness.signal_term();
    let status = harness.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "SIGTERM must exit 0");
    assert!(
        started.elapsed() <= Duration::from_millis(1500),
        "shutdown took {:?}",
        started.elapsed()
    );
    harness.wait_for_fake(Duration::from_secs(2), |event| event["event"] == "quit");
    assert!(
        harness
            .history()
            .and_then(|h| h["pending"].as_str().map(str::to_owned))
            .is_some(),
        "pending is written on SIGTERM"
    );
}

#[test]
fn ignore_quit_is_killed_after_the_one_second_grace() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "ignore-quit".into();
    harness.spawn();
    harness.wait_for_play(1, Duration::from_secs(5));

    let started = Instant::now();
    harness.signal_term();
    let status = harness.wait_exit(Duration::from_secs(4));
    assert!(status.success());
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "the supervisor must wait before killing, took {:?}",
        started.elapsed()
    );
    harness.wait_for_fake(Duration::from_secs(2), |event| event["event"] == "quit");
}

#[test]
fn stale_serial_events_are_ignored() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "stale-serial".into();
    harness.spawn();

    harness.wait_for_play(1, Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(
        harness.plays().len(),
        1,
        "a stale Ended event must not trigger Play(2)"
    );
    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn failed_video_is_marked_bad_and_the_next_plays() {
    let mut harness = Harness::new();
    let videos = harness.add_videos(&["a.mkv", "b.mkv", "c.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "failed-video".into();
    harness.spawn();

    let first = harness.wait_for_play(1, Duration::from_secs(5));
    let second = harness.wait_for_play(2, Duration::from_secs(5));
    assert_ne!(
        first["path"], second["path"],
        "the bad video must not be replayed"
    );
    assert!(
        videos
            .iter()
            .any(|path| Some(path.to_string_lossy().as_ref()) == second["path"].as_str()),
        "the next play still comes from the source set"
    );
    harness.wait_for_fake(Duration::from_secs(2), |event| {
        event["event"] == "failed" && event["serial"] == 1
    });

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn unlock_takes_the_whole_process_group_with_it() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "unlock".into();
    harness.env("QGREET_FAKE_CHILD", "1");
    harness.spawn();

    harness.wait_for_fake(Duration::from_secs(5), |event| event["event"] == "child");
    harness.wait_for_play(1, Duration::from_secs(5));
    let pids = harness.fake_pids();
    assert!(!pids.is_empty(), "fake renderer logged its pid");
    let status = harness.wait_exit(Duration::from_secs(5));
    assert!(status.success());

    for pid in pids {
        assert!(
            wait_gone(pid, Duration::from_secs(1)),
            "process {pid} survived the supervisor exit"
        );
    }
}

#[test]
fn crash_loop_fail_open_writes_pending() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv", "c.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "crash-after=0.4".into();
    harness.spawn();

    let status = harness.wait_exit(Duration::from_secs(12));
    assert!(status.success(), "crash-loop fail-open must exit 0");
    let history = harness.history().expect("history written before fail-open");
    let pending = history["pending"]
        .as_str()
        .expect("pending is written before fail-open");
    assert!(pending.starts_with(harness.videos.to_string_lossy().as_ref()));
}

#[test]
fn once_plays_one_video_then_quits() {
    let mut harness = Harness::new();
    let videos = harness.add_videos(&["a.mkv", "b.mkv"]);
    harness.write_config(base(&harness));
    harness.once = true;
    harness.spawn();

    let first = harness.wait_for_play(1, Duration::from_secs(6));
    assert!(
        videos
            .iter()
            .any(|path| Some(path.to_string_lossy().as_ref()) == first["path"].as_str())
    );
    let status = harness.wait_exit(Duration::from_secs(6));
    assert!(status.success(), "--once must fail open with exit 0");
    harness.wait_for_fake(Duration::from_secs(2), |event| event["event"] == "quit");
    assert_eq!(harness.plays().len(), 1, "--once plays exactly one video");
    assert!(
        harness
            .history()
            .and_then(|history| history["pending"].as_str().map(str::to_owned))
            .is_some(),
        "pending is written before a --once exit"
    );
}

#[test]
fn a_renderer_that_closes_the_socket_is_restarted_as_a_crash() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "close-socket;normal".into();
    harness.spawn();

    harness.wait_for_fake(Duration::from_secs(5), |event| {
        event["event"] == "close-socket"
    });
    harness.wait_for_log(
        "closed the socket without unlocking",
        Duration::from_secs(5),
    );
    harness.wait_for_fake(Duration::from_secs(8), |event| {
        event["event"] == "play" && event["run"] == 1
    });

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn an_aborting_renderer_is_restarted() {
    // Failure matrix: "renderer segfaults / aborts". SIGABRT must take the same
    // restart path as any crash, never hang the supervisor.
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "abort;normal".into();
    harness.spawn();

    harness.wait_for_fake(Duration::from_secs(5), |event| event["event"] == "abort");
    harness.wait_for_fake(Duration::from_secs(10), |event| {
        event["event"] == "spawn" && event["run"] == 1
    });
    // The restarted renderer gets the next serial (the aborted run consumed the
    // first), so just require that it reaches a play.
    harness.wait_for_fake(Duration::from_secs(10), |event| {
        event["event"] == "play" && event["run"] == 1
    });

    harness.signal_term();
    assert!(harness.wait_exit(Duration::from_secs(3)).success());
}

#[test]
fn sigint_sends_quit_and_exits_zero() {
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    harness.spawn();
    harness.wait_for_play(1, Duration::from_secs(5));

    let started = Instant::now();
    harness.signal_int();
    let status = harness.wait_exit(Duration::from_secs(3));
    assert!(status.success(), "SIGINT must exit 0");
    assert!(
        started.elapsed() <= Duration::from_millis(1500),
        "shutdown took {:?}",
        started.elapsed()
    );
    harness.wait_for_fake(Duration::from_secs(2), |event| event["event"] == "quit");
}

#[test]
fn unwritable_history_warns_once_and_still_fails_open() {
    // Failure matrix: "history unwritable -> in-memory only, one warning".
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv"]);
    harness.write_config(base(&harness));
    // A path that cannot be created: the greeter must warn and continue.
    harness.env("XDG_STATE_HOME", "/proc/qgreet-nope");
    harness.modes = "unlock".into();
    harness.spawn();

    harness.wait_for_play(1, Duration::from_secs(5));
    let status = harness.wait_exit(Duration::from_secs(5));
    assert!(
        status.success(),
        "an unwritable history must still fail open"
    );
    harness.wait_for_log(
        "history is unwritable; continuing in memory",
        Duration::from_secs(3),
    );
}

#[test]
fn mpv_init_failure_keeps_the_gradient_and_still_unlocks() {
    // Failure matrix: mpv fails to init. The renderer reports `Failed` with
    // serial 0, keeps the gradient + card, and the greeter stays unlockable.
    let mut harness = Harness::new();
    harness.add_videos(&["a.mkv", "b.mkv"]);
    harness.write_config(base(&harness));
    harness.modes = "init-failed,unlock".into();
    harness.spawn();

    harness.wait_for_fake(Duration::from_secs(5), |event| {
        event["event"] == "init-failed"
    });
    harness.wait_for_fake(Duration::from_secs(5), |event| {
        event["event"] == "first-frame"
    });
    harness.wait_for_log(
        "mpv init failure; keeping the gradient",
        Duration::from_secs(5),
    );

    let status = harness.wait_exit(Duration::from_secs(6));
    assert!(
        status.success(),
        "an mpv init failure must stay unlockable and fail open (exit 0)"
    );
    harness.wait_for_fake(Duration::from_secs(2), |event| event["event"] == "unlocked");
}

fn parse_field(line: &str, field: &str) -> Option<u64> {
    let start = line.find(field)?;
    let rest = &line[start + field.len()..];
    let rest = rest.trim_start_matches(['=', ' ', ':']);
    rest.chars()
        .take_while(|character| character.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()
}
