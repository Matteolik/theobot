use std::time::Duration;
use tempfile::tempdir;
use theobot::process::run_bounded;
use tokio::{process::Command, time::sleep};

fn delayed_child(marker: &std::path::Path) -> Command {
    let mut c = Command::new("sh");
    // Only the test executes a shell. The child would write a marker if a
    // timeout killed just the shell/CLI parent and left descendants alive.
    c.args(["-c", "(sleep 1; printf leaked > \"$1\") & wait", "fixture"])
        .arg(marker);
    c
}

#[tokio::test]
async fn timeout_terminates_subprocess_group() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("escaped");
    assert!(run_bounded(
        delayed_child(&marker),
        Duration::from_millis(100),
        "fixture"
    )
    .await
    .is_err());
    sleep(Duration::from_millis(1200)).await;
    assert!(!marker.exists());
}

#[tokio::test]
async fn cancellation_terminates_subprocess_group() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("escaped");
    let cmd = delayed_child(&marker);
    let task = tokio::spawn(run_bounded(cmd, Duration::from_secs(30), "fixture"));
    sleep(Duration::from_millis(100)).await;
    task.abort();
    let _ = task.await;
    sleep(Duration::from_millis(1200)).await;
    assert!(!marker.exists());
}

#[tokio::test]
async fn stdout_is_bounded() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "head -c 9000000 /dev/zero"]);
    assert!(run_bounded(cmd, Duration::from_secs(5), "fixture")
        .await
        .is_err());
}

#[tokio::test]
async fn failure_reports_bounded_stderr_tail() {
    let mut cmd = Command::new("sh");
    cmd.args([
        "-c",
        "head -c 200000 /dev/zero | tr '\\0' x >&2; printf '\\nError response from daemon: No such image\\n' >&2; exit 3",
    ]);
    let err = run_bounded(cmd, Duration::from_secs(5), "fixture")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("exit Some(3)"), "{err}");
    assert!(
        err.ends_with("Error response from daemon: No such image"),
        "{err}"
    );
    assert!(err.chars().count() < 800, "{err}");
}

#[tokio::test]
async fn large_stderr_does_not_block_success() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "head -c 1000000 /dev/zero >&2; printf ok"]);
    let out = run_bounded(cmd, Duration::from_secs(5), "fixture")
        .await
        .unwrap();
    assert_eq!(out, b"ok");
}
