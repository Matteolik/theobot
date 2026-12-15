//! Persistence checks independent of Compose execution.
use crate::config::Config;
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct MountIdentity {
    pub kind: String,
    pub source: String,
    pub destination: String,
    pub name: String,
    pub writable: bool,
}

impl MountIdentity {
    pub fn from_inspect(value: &Value) -> Result<Self> {
        fn s(v: &Value, key: &str) -> String {
            v.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into()
        }
        let mount = Self {
            kind: s(value, "Type"),
            source: s(value, "Source"),
            destination: s(value, "Destination"),
            name: s(value, "Name"),
            writable: value
                .get("RW")
                .and_then(Value::as_bool)
                .context("Mount read/write identity missing")?,
        };
        ensure!(
            !mount.kind.is_empty() && Path::new(&mount.destination).is_absolute(),
            "Invalid mount identity"
        );
        Ok(mount)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeIdentity {
    pub name: String,
    pub created_at: String,
    pub driver: String,
    pub mountpoint: String,
}

impl VolumeIdentity {
    pub fn from_inspect(v: &Value) -> Result<Self> {
        fn require(v: &Value, k: &str) -> Result<String> {
            Ok(v.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .context("Incomplete named volume identity")?
                .into())
        }
        Ok(Self {
            name: require(v, "Name")?,
            created_at: require(v, "CreatedAt")?,
            driver: require(v, "Driver")?,
            mountpoint: require(v, "Mountpoint")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BindIdentity {
    pub source: String,
    pub device: u64,
    pub inode: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorageSnapshot {
    pub mounts: BTreeMap<String, Vec<MountIdentity>>,
    pub named_volumes: BTreeMap<String, VolumeIdentity>,
    pub binds: BTreeMap<String, BindIdentity>,
}

pub fn persistent_mounts(mounts: &[MountIdentity]) -> Result<Vec<MountIdentity>> {
    let mut out = Vec::new();
    for m in mounts {
        match m.kind.as_str() {
            "bind" | "volume" => out.push(m.clone()),
            "tmpfs" => {}
            _ => bail!("Unsupported mount type"),
        }
    }
    out.sort();
    let destinations: std::collections::BTreeSet<_> =
        out.iter().map(|m| m.destination.as_str()).collect();
    ensure!(
        destinations.len() == out.len(),
        "Duplicate persistent mount destination"
    );
    Ok(out)
}

fn mapped_source(cfg: &Config, source: &Path) -> Option<PathBuf> {
    if source.starts_with(&cfg.stack_dir) {
        return Some(source.to_owned());
    }
    if source == Path::new(&cfg.docker_socket) {
        return Some(source.to_owned());
    }
    nas_path(cfg, source)
}

/// Map a host path under /volume1..3 to the read-only view mounted in TheoBot
/// at /vol1..3. Returns None for host paths outside the three NAS volumes.
pub fn nas_path(cfg: &Config, host: &Path) -> Option<PathBuf> {
    for (index, (_, local)) in cfg.volumes.iter().enumerate() {
        let root = PathBuf::from(format!("/volume{}", index + 1));
        if let Ok(rel) = host.strip_prefix(&root) {
            return Some(local.join(rel));
        }
    }
    None
}

/// The path itself, or its nearest ancestor that can be examined (statfs needs
/// search permission on every component). Ancestors share the filesystem
/// unless a nested mount sits in between, which TheoNAS does not use.
pub fn nearest_readable(path: &Path) -> Result<PathBuf> {
    let mut current = path;
    loop {
        if fs::metadata(current).is_ok() {
            return Ok(current.to_owned());
        }
        current = current
            .parent()
            .context("No readable ancestor for the free-space check")?;
    }
}

pub fn bind_identity(cfg: &Config, source: &str) -> Result<Option<BindIdentity>> {
    let path = Path::new(source);
    ensure!(path.is_absolute(), "Bind source is not an absolute path");
    let Some(mapped) = mapped_source(cfg, path) else {
        return Ok(None);
    };
    let meta = fs::metadata(&mapped).context("Existing bind source unavailable")?;
    Ok(Some(BindIdentity {
        source: source.into(),
        device: meta.dev(),
        inode: meta.ino(),
    }))
}

pub fn validate_binds(cfg: &Config, snapshot: &StorageSnapshot) -> Result<()> {
    for bind in snapshot.binds.values() {
        ensure!(
            bind_identity(cfg, &bind.source)?.as_ref() == Some(bind),
            "Bind source was replaced or is no longer visible"
        );
    }
    Ok(())
}

// Record the persistent mounts of a running service. Named volumes are
// resolved from the canonical Compose model. Anonymous volumes (declared in
// Compose without a source, or implicitly by an image VOLUME) are supported:
// Compose reattaches them on recreation, and the recorded volume name proves
// afterwards that the same data is still mounted. Host binds outside the NAS
// volumes cannot be inspected from inside TheoBot; Compose recreates them from
// the unchanged configuration, so they are recorded but not identity-checked.
pub fn capture_service(
    cfg: &Config,
    resolved: &Value,
    service: &str,
    mounts: &[MountIdentity],
    snapshot: &mut StorageSnapshot,
) -> Result<Vec<String>> {
    let mounts = persistent_mounts(mounts)?;
    let service_def = resolved
        .get("services")
        .and_then(|v| v.get(service))
        .context("Service absent from Compose model")?;
    let definitions = service_def.get("volumes").and_then(Value::as_array);
    let mut volume_names = Vec::new();
    for mount in &mounts {
        let definition = definitions
            .into_iter()
            .flatten()
            .find(|m| m.get("target").and_then(Value::as_str) == Some(mount.destination.as_str()));
        let Some(definition) = definition else {
            // Implicit image VOLUME: only an anonymous Docker volume can appear here.
            ensure!(
                mount.kind == "volume" && !mount.name.is_empty(),
                "Persistent mount is not declared in Compose"
            );
            continue;
        };
        ensure!(
            definition.get("type").and_then(Value::as_str) == Some(mount.kind.as_str()),
            "Persistent mount type differs"
        );
        let source = definition
            .get("source")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        match (mount.kind.as_str(), source) {
            ("volume", None) => {
                ensure!(!mount.name.is_empty(), "Anonymous volume has no name");
            }
            ("volume", Some(source)) => {
                let name = resolved
                    .get("volumes")
                    .and_then(|v| v.get(source))
                    .and_then(|v| v.get("name"))
                    .and_then(Value::as_str)
                    .context("Named volume is not resolved")?;
                ensure!(
                    mount.name == name,
                    "Named volume differs from deployed configuration"
                );
                volume_names.push(name.into());
            }
            ("bind", Some(source)) => {
                ensure!(
                    source == mount.source,
                    "Bind source differs from deployed configuration"
                );
                if let Some(identity) = bind_identity(cfg, source)? {
                    snapshot.binds.insert(source.into(), identity);
                }
            }
            _ => bail!("Unsupported persistent mount definition"),
        }
    }
    // A configured non-tmpfs persistence target missing at runtime is unsafe.
    for def in definitions.into_iter().flatten() {
        if matches!(
            def.get("type").and_then(Value::as_str),
            Some("bind" | "volume")
        ) {
            let target = def
                .get("target")
                .and_then(Value::as_str)
                .context("Missing Compose mount target")?;
            ensure!(
                mounts.iter().any(|m| m.destination == target),
                "Configured persistent mount missing from container"
            );
        }
    }
    snapshot.mounts.insert(service.into(), mounts);
    Ok(volume_names)
}

/// Every recorded persistent mount must still be attached with the same
/// identity (same volume name, bind source and access mode). A newer image may
/// add an anonymous volume for a new path; nothing else may appear.
pub fn verify_service_mounts(
    snapshot: &StorageSnapshot,
    service: &str,
    mounts: &[MountIdentity],
) -> Result<()> {
    let actual = persistent_mounts(mounts)?;
    let expected = snapshot
        .mounts
        .get(service)
        .context("Missing stored persistent mount inventory")?;
    for m in expected {
        ensure!(actual.contains(m), "Persistent mount identity changed");
    }
    for m in &actual {
        ensure!(
            expected.contains(m)
                || (m.kind == "volume" && !expected.iter().any(|e| e.destination == m.destination)),
            "Unexpected persistent mount appeared"
        );
    }
    Ok(())
}
