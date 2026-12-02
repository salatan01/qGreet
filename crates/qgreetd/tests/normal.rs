//! M2 acceptance tests: supervisor behaviour against qgreet-fake-render.

mod common;

use common::Harness;
use serde_json::json;
use std::time::Duration;

const SHORT: Duration = Duration::from_secs(8);

#[test]
fn normal_run_hello_config_play_ended_play_and_history_before_play() {
    let mut harness = Harness::new();
    let videos = harness.add_videos(&["a.mkv", "b.mkv", "c.mkv"]);
    harness.write_config(json!({
        "videoDirectory": [harness.videos.clone()],
        "mode": "random",
        "playback": 1,
        "volume": null,
        "audio": true,
        "poster": true
    }));
    harness.spawn();

    harness.wait_for_fake(SHORT, |event| event["event"] == "hello");
    harness.wait_for_fake(SHORT, |event| event["event"] == "config");
    let first = harness.wait_for_play(1, SHORT);
    let second = harness.wait_for_play(2, SHORT);

    assert!(
        videos
            .iter()
            .any(|path| Some(path.to_string_lossy().as_ref()) == first["path"].as_str()),
        "first play must be a configured video: {first}"
    );
    assert_ne!(
        first["path"], second["path"],
        "a fresh round must not start with the video that just ended"
    );
    assert_eq!(
        first["history_ok"], true,
        "history must already contain the played file when Play arrives: {first}"
    );
    assert_eq!(second["history_ok"], true);

    let history = harness.history().expect("history file written");
    assert_eq!(history["version"], 1);
    assert_eq!(history["last"], second["path"]);
    let played = history["played"].as_array().expect("played array");
    assert!(played.iter().any(|path| path == &second["path"]));

    // volume: null means audio is enabled right after Hello.
    let audio = harness.wait_for_fake(SHORT, |event| {
        event["event"] == "audio" && event["enabled"] == true
    });
    assert_eq!(audio["enabled"], true);

    let ready = harness.wait_for_notify(SHORT);
    assert_eq!(ready.trim(), "READY=1");

    harness.signal_term();
    let status = harness.wait_exit(Duration::from_secs(2));
    assert!(status.success(), "SIGTERM must fail open with exit 0");
}
