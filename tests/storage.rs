mod common;
use serde_json::json;
use std::sync::Arc;
use tempfile::tempdir;
use theobot::{
    config::Mode,
    storage::{self, MountIdentity, StorageSnapshot, VolumeIdentity},
};

fn volume(name: &str, target: &str) -> MountIdentity {
    MountIdentity {
        kind: "volume".into(),
        source: format!("/var/lib/docker/volumes/{name}/_data"),
        destination: target.into(),
        name: name.into(),
        writable: true,
    }
}
fn bind(source: &str, target: &str, writable: bool) -> MountIdentity {
    MountIdentity {
        kind: "bind".into(),
        source: source.into(),
        destination: target.into(),
        name: String::new(),
        writable,
    }
}

#[test]
fn named_volume_identity_is_exact() {
    let dir = tempdir().unwrap();
    let cfg = common::config(dir.path(), Mode::Live);
    let mut snapshot = StorageSnapshot::default();
    let model = json!({"services":{"web":{"volumes":[{"type":"volume","source":"db","target":"/data"}]}},"volumes":{"db":{"name":"fixture_db"}}});
    let named = volume("fixture_db", "/data");
    let captured = storage::capture_service(
        &cfg,
        &model,
        "web",
        std::slice::from_ref(&named),
        &mut snapshot,
    )
    .unwrap();
    assert_eq!(captured, vec!["fixture_db"]);
    assert!(storage::verify_service_mounts(&snapshot, "web", &[named]).is_ok());
    assert!(
        storage::verify_service_mounts(&snapshot, "web", &[volume("replaced", "/data")]).is_err()
    );
    // A deployed volume that differs from the resolved Compose name is refused.
    assert!(storage::capture_service(
        &cfg,
        &model,
        "web",
        &[volume("other", "/data")],
        &mut StorageSnapshot::default()
    )
    .is_err());
}

#[test]
fn anonymous_and_implicit_volumes_are_supported_and_must_be_preserved() {
    let dir = tempdir().unwrap();
    let cfg = common::config(dir.path(), Mode::Live);
    // Declared in Compose without a source.
    let anonymous = json!({"services":{"web":{"volumes":[{"type":"volume","target":"/data"}]}}});
    let mut snapshot = StorageSnapshot::default();
    let generated = volume("4f1c0a", "/data");
    assert!(storage::capture_service(
        &cfg,
        &anonymous,
        "web",
        std::slice::from_ref(&generated),
        &mut snapshot
    )
    .unwrap()
    .is_empty());
    assert!(
        storage::verify_service_mounts(&snapshot, "web", std::slice::from_ref(&generated)).is_ok()
    );
    // Compose must reattach the same anonymous volume, never a fresh one.
    assert!(storage::verify_service_mounts(&snapshot, "web", &[volume("fresh", "/data")]).is_err());
    assert!(storage::verify_service_mounts(&snapshot, "web", &[]).is_err());

    // Implicit image VOLUME, not mentioned in Compose at all.
    let implicit = json!({"services":{"web":{}}});
    let mut snapshot = StorageSnapshot::default();
    let image_volume = volume("9b2e77", "/config");
    storage::capture_service(
        &cfg,
        &implicit,
        "web",
        std::slice::from_ref(&image_volume),
        &mut snapshot,
    )
    .unwrap();
    // A newer image may declare an additional VOLUME for a new path.
    assert!(storage::verify_service_mounts(
        &snapshot,
        "web",
        &[image_volume.clone(), volume("cache", "/cache")]
    )
    .is_ok());
    // But a new bind or a replacement at an existing path is not accepted.
    assert!(storage::verify_service_mounts(
        &snapshot,
        "web",
        &[image_volume, bind("/elsewhere", "/x", true)]
    )
    .is_err());
    // A bind that Compose does not declare cannot come from an image.
    assert!(storage::capture_service(
        &cfg,
        &implicit,
        "web",
        &[bind("/srv", "/srv", false)],
        &mut StorageSnapshot::default()
    )
    .is_err());
}

#[test]
fn bind_source_replacement_is_detected_before_recreation() {
    let dir = tempdir().unwrap();
    let cfg = common::config(dir.path(), Mode::Live);
    let source_dir = dir.path().join("persist");
    std::fs::create_dir(&source_dir).unwrap();
    let source = source_dir.to_str().unwrap();
    let model =
        json!({"services":{"web":{"volumes":[{"type":"bind","source":source,"target":"/data"}]}}});
    let mut snapshot = StorageSnapshot::default();
    storage::capture_service(
        &cfg,
        &model,
        "web",
        &[bind(source, "/data", true)],
        &mut snapshot,
    )
    .unwrap();
    storage::validate_binds(&cfg, &snapshot).unwrap();
    std::fs::rename(&source_dir, dir.path().join("original")).unwrap();
    std::fs::create_dir(&source_dir).unwrap();
    assert!(storage::validate_binds(&cfg, &snapshot).is_err());
}

#[test]
fn ordinary_host_binds_are_accepted_and_duplicates_rejected() {
    let dir = tempdir().unwrap();
    let cfg = common::config(dir.path(), Mode::Live);
    // Typical short syntax: /etc/localtime:/etc/localtime:ro and a writable
    // device-like path outside the NAS volumes (create_host_path true).
    let model = json!({"services":{"web":{"volumes":[
        {"type":"bind","source":"/etc/localtime","target":"/etc/localtime","read_only":true,"bind":{"create_host_path":true}},
        {"type":"bind","source":"/run/udev","target":"/run/udev","bind":{"create_host_path":true}}
    ]}}});
    let mounts = [
        bind("/etc/localtime", "/etc/localtime", false),
        bind("/run/udev", "/run/udev", true),
    ];
    let mut snapshot = StorageSnapshot::default();
    storage::capture_service(&cfg, &model, "web", &mounts, &mut snapshot).unwrap();
    // Not on a NAS volume: recorded, but no inode identity is attempted.
    assert!(snapshot.binds.is_empty());
    assert!(storage::verify_service_mounts(&snapshot, "web", &mounts).is_ok());
    // The access mode is part of the identity.
    assert!(storage::verify_service_mounts(
        &snapshot,
        "web",
        &[
            bind("/etc/localtime", "/etc/localtime", true),
            bind("/run/udev", "/run/udev", true)
        ]
    )
    .is_err());
    let m = bind("/run/udev", "/run/udev", true);
    assert!(storage::persistent_mounts(&[m.clone(), m]).is_err());
    assert!(VolumeIdentity::from_inspect(&json!({"Name":"volume","Driver":"local"})).is_err());
}

#[test]
fn nas_paths_map_to_read_only_views() {
    let dir = tempdir().unwrap();
    let mut cfg = common::config(dir.path(), Mode::Live);
    let vol3 = dir.path().join("vol3");
    std::fs::create_dir_all(vol3.join("docker")).unwrap();
    Arc::get_mut(&mut cfg).unwrap().volumes = vec![
        ("Archivio".into(), dir.path().join("vol1")),
        ("Download".into(), dir.path().join("vol2")),
        ("SSD".into(), vol3.clone()),
    ];
    assert_eq!(
        storage::nas_path(&cfg, std::path::Path::new("/volume3/@docker")),
        Some(vol3.join("@docker"))
    );
    assert_eq!(
        storage::nas_path(&cfg, std::path::Path::new("/var/lib/docker")),
        None
    );
    // A missing or unreadable Docker directory falls back to the volume root.
    assert_eq!(
        storage::nearest_readable(&vol3.join("@docker/overlay2")).unwrap(),
        vol3
    );
}
