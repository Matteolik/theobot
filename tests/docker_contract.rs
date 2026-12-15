mod common;
use std::{path::PathBuf, process::Command, sync::Arc, time::Duration};
use theobot::{
    config::Mode,
    docker::{DockerEngine, Engine},
    model::new_id,
};

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn read_in_web(project: &str, file: &str, path: &str) -> String {
    docker(&[
        "compose", "-p", project, "-f", file, "exec", "-T", "web", "cat", path,
    ])
}

// This test is intentionally opt-in and must only be run with the disposable
// Docker fixture prepared by scripts/docker-contract.sh.
#[tokio::test]
#[ignore = "requires disposable Docker daemon and local registry fixture"]
async fn real_compose_update_restore_and_second_update() {
    assert_eq!(
        std::env::var("THEOBOT_DISPOSABLE_DOCKER_TEST").as_deref(),
        Ok("1")
    );
    let root = PathBuf::from(std::env::var("THEOBOT_FIXTURE_ROOT").unwrap());
    let mut cfg = common::config(&root, Mode::Live);
    let c = Arc::get_mut(&mut cfg).unwrap();
    c.self_id_hint = docker(&["inspect", "--format", "{{.Id}}", "Theo-Bot"]);
    c.stable_period = Duration::from_secs(5);
    c.verify_timeout = Duration::from_secs(60);
    std::fs::create_dir_all(&c.data_dir).unwrap();
    let engine = DockerEngine::new(cfg.clone()).await.unwrap();

    // The project containing Theo-Bot is never touched.
    assert!(engine
        .authorize("theobot-test-self", "manual")
        .await
        .is_err());
    let project = "theobot-test-target";
    engine.authorize(project, "manual").await.unwrap();

    // Docker storage of a CI runner is not on a NAS volume: the gate refuses
    // clearly, and MIN_FREE_GIB=0 disables it.
    let err = engine.space_check().await.unwrap_err().to_string();
    assert!(err.contains("MIN_FREE_GIB=0"), "{err}");
    let mut no_gate = cfg.clone();
    Arc::make_mut(&mut no_gate).min_free_bytes = 0;
    DockerEngine::new(no_gate)
        .await
        .unwrap()
        .space_check()
        .await
        .unwrap();

    // --- update -----------------------------------------------------------
    let id = new_id();
    let snap = engine.snapshot(project, &id).await.unwrap();
    assert_eq!(snap.active.len(), 1);
    assert_eq!(snap.stopped.len(), 1);
    let storage = snap.storage.as_ref().unwrap();
    assert_eq!(storage.named_volumes.len(), 1);
    // data (named), /cache (implicit anonymous), /persist and /etc/localtime (binds)
    assert_eq!(storage.mounts["web"].len(), 4);
    let file = snap.spec.files[0].to_str().unwrap().to_owned();
    let original = snap.active["web"].original_image.clone();

    engine.retain(&snap).await.unwrap();
    let expected = engine.pull(&snap).await.unwrap();
    assert_ne!(expected, snap.old_images());
    engine.preflight_apply(&snap, &expected).await.unwrap();
    engine.apply(&snap, &expected).await.unwrap();
    engine.verify(&snap, &expected).await.unwrap();
    assert_eq!(read_in_web(project, &file, "/etc/theobot-version"), "new");
    assert_eq!(
        read_in_web(project, &file, "/data/sentinel"),
        "fixture-data"
    );
    assert_eq!(read_in_web(project, &file, "/cache/sentinel"), "cache-data");

    // --- manual rollback ---------------------------------------------------
    engine
        .validate_manual_rollback(&snap, &expected)
        .await
        .unwrap();
    engine.restore(&snap, &new_id()).await.unwrap();
    assert_eq!(read_in_web(project, &file, "/etc/theobot-version"), "old");
    assert_eq!(
        read_in_web(project, &file, "/data/sentinel"),
        "fixture-data"
    );
    assert_eq!(read_in_web(project, &file, "/cache/sentinel"), "cache-data");
    // Like the Python bot: the local original tag now points at the old image,
    // so UGOS recreating the project keeps the restored version...
    assert_eq!(
        docker(&["image", "inspect", "--format", "{{.Id}}", &original]),
        snap.active["web"].image_id
    );
    // ...the container keeps its registry reference, so Diun keeps watching it,
    let web = docker(&[
        "ps",
        "-q",
        "--filter",
        &format!("label=com.docker.compose.project={project}"),
        "--filter",
        "label=com.docker.compose.service=web",
    ]);
    assert_eq!(
        docker(&["inspect", "--format", "{{.Config.Image}}", &web]),
        original
    );
    assert_eq!(
        engine
            .resolve_event(&original, &web)
            .await
            .unwrap()
            .as_deref(),
        Some(project)
    );
    // ...and the Compose labels still list only the project's own files.
    let after = engine.snapshot(project, &new_id()).await.unwrap();
    assert_eq!(after.old_images(), snap.old_images());
    assert_eq!(after.stopped, snap.stopped);
    assert_eq!(after.storage, snap.storage);
    assert_eq!(after.spec.files, snap.spec.files);

    // --- the next update brings the new release back -----------------------
    engine.retain(&after).await.unwrap();
    let again = engine.pull(&after).await.unwrap();
    assert_eq!(again, expected);
    engine.apply(&after, &again).await.unwrap();
    engine.verify(&after, &again).await.unwrap();
    assert_eq!(read_in_web(project, &file, "/etc/theobot-version"), "new");
    assert_eq!(read_in_web(project, &file, "/cache/sentinel"), "cache-data");

    // Pins of finished jobs can be removed; images in use stay.
    assert!(engine.remove_pin(&snap.active["web"]).await.unwrap());
    assert!(engine.remove_pin(&after.active["web"]).await.unwrap());
}
