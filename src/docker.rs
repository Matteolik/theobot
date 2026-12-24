use crate::{
    config::{
        protected_identity, valid_name, valid_service, Config, Mode, Policy, SELF_CONTAINERS,
    },
    model::*,
    process::run_bounded,
    storage::{self, MountIdentity, StorageSnapshot, VolumeIdentity},
};
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use bollard::{
    container::{InspectContainerOptions, ListContainersOptions},
    errors::Error as DockerError,
    Docker, API_DEFAULT_VERSION,
};
use futures_util::{stream, StreamExt, TryStreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    process::Command,
    time::{sleep, timeout_at, Instant},
};

#[derive(Debug, Clone)]
struct Container {
    id: String,
    name: String,
    project: String,
    service: String,
    image_ref: String,
    image_id: String,
    state: String,
    health: String,
    restart_count: i64,
    started_at: Option<jiff::Timestamp>,
    health_declared: bool,
    mounts: Vec<MountIdentity>,
    labels: BTreeMap<String, String>,
}
impl Container {
    fn from_value(v: Value) -> Result<Self> {
        fn s(v: &Value, key: &str) -> String {
            v.pointer(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into()
        }
        let labels: BTreeMap<String, String> = serde_json::from_value(
            v.pointer("/Config/Labels")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or(json!({})),
        )?;
        let id = s(&v, "/Id");
        ensure!(!id.is_empty(), "Missing container ID");
        let health_declared = v
            .pointer("/Config/Healthcheck/Test")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .is_some_and(|s| s != "NONE");
        let mounts = v
            .get("Mounts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(MountIdentity::from_inspect)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            id,
            name: s(&v, "/Name").trim_start_matches('/').into(),
            project: labels
                .get("com.docker.compose.project")
                .cloned()
                .unwrap_or_default(),
            service: labels
                .get("com.docker.compose.service")
                .cloned()
                .unwrap_or_default(),
            image_ref: s(&v, "/Config/Image"),
            image_id: s(&v, "/Image"),
            state: s(&v, "/State/Status"),
            health: s(&v, "/State/Health/Status"),
            restart_count: v
                .pointer("/RestartCount")
                .and_then(Value::as_i64)
                .unwrap_or(-1),
            started_at: s(&v, "/State/StartedAt").parse().ok(),
            health_declared,
            mounts,
            labels,
        })
    }
    fn healthy(&self) -> bool {
        self.state == "running"
            && (self.health == "healthy" || (!self.health_declared && self.health.is_empty()))
            && self.restart_count >= 0
    }
    /// Time since the last (re)start. Docker resets StartedAt on every restart,
    /// so this is also how long the container has run without one. Unknown or
    /// future times count as zero.
    fn uptime(&self, now: jiff::Timestamp) -> Duration {
        self.started_at
            .and_then(|start| Duration::try_from(now.duration_since(start)).ok())
            .unwrap_or_default()
    }
    fn stopped(&self) -> bool {
        matches!(self.state.as_str(), "exited" | "created")
    }
    fn oneoff(&self) -> bool {
        self.labels
            .get("com.docker.compose.oneoff")
            .is_some_and(|s| s.eq_ignore_ascii_case("true"))
    }
    fn icon(&self) -> String {
        if self.healthy() {
            "🟢"
        } else if self.stopped() || self.state == "dead" {
            "🔴"
        } else {
            "🟡"
        }
        .into()
    }
    fn protected_identity(&self) -> bool {
        [
            self.name.as_str(),
            self.service.as_str(),
            image_repository(&self.image_ref).as_str(),
        ]
        .iter()
        .any(|s| protected_identity(s))
    }
    fn critical_identity(&self) -> bool {
        [
            self.name.as_str(),
            self.service.as_str(),
            image_repository(&self.image_ref).as_str(),
        ]
        .iter()
        .any(|s| {
            matches!(
                *s,
                "adguard" | "adguardhome" | "nginx" | "nginx-proxy-manager" | "tailscale"
            )
        })
    }
}

fn image_repository(s: &str) -> String {
    let last = s
        .split('@')
        .next()
        .unwrap_or(s)
        .rsplit('/')
        .next()
        .unwrap_or(s);
    last.split(':').next().unwrap_or(last).to_ascii_lowercase()
}
pub fn canonical_image(s: &str) -> String {
    let s = s
        .strip_prefix("docker.io/")
        .or_else(|| s.strip_prefix("index.docker.io/"))
        .unwrap_or(s);
    let s = s.strip_prefix("library/").unwrap_or(s);
    if s.contains('@') || s.rsplit('/').next().is_some_and(|last| last.contains(':')) {
        s.into()
    } else {
        format!("{s}:latest")
    }
}
fn valid_image_id(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|x| x.len() == 64 && x.bytes().all(|b| b.is_ascii_hexdigit()))
}
fn owned_pin(s: &str) -> bool {
    s.strip_prefix("theobot-rollback:").is_some_and(|x| {
        let mut parts = x.split('-');
        matches!((parts.next(), parts.next(), parts.next()),(Some(id),Some(n),None) if id.len()==32 && id.bytes().all(|b| b.is_ascii_hexdigit()) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

#[async_trait]
pub trait Engine: Send + Sync {
    async fn projects(&self) -> Result<Vec<ProjectView>>;
    async fn resolve_event(&self, image: &str, container: &str) -> Result<Option<String>>;
    async fn authorize(&self, project: &str, source: &str) -> Result<()>;
    async fn space_check(&self) -> Result<()>;
    async fn snapshot(&self, project: &str, job_id: &str) -> Result<Snapshot>;
    async fn retain(&self, snapshot: &Snapshot) -> Result<()>;
    async fn pull(&self, snapshot: &Snapshot) -> Result<Images>;
    async fn preflight_apply(&self, snapshot: &Snapshot, expected: &Images) -> Result<()>;
    async fn apply(&self, snapshot: &Snapshot, expected: &Images) -> Result<()>;
    async fn verify(&self, snapshot: &Snapshot, expected: &Images) -> Result<()>;
    async fn validate_manual_rollback(&self, snapshot: &Snapshot, expected: &Images) -> Result<()>;
    async fn restore(&self, snapshot: &Snapshot, job_id: &str) -> Result<()>;
    // Return true only if the pin is absent or safely removed.
    async fn remove_pin(&self, pin: &ServiceSnapshot) -> Result<bool>;
}

pub struct DockerEngine {
    cfg: Arc<Config>,
    api: Docker,
}

impl DockerEngine {
    pub async fn new(cfg: Arc<Config>) -> Result<Self> {
        let api = Docker::connect_with_unix(&cfg.docker_socket, 10, API_DEFAULT_VERSION)?
            .negotiate_version()
            .await
            .context("Negotiate Docker API version")?;
        Ok(Self { cfg, api })
    }
    fn live(&self) -> Result<()> {
        ensure!(
            self.cfg.mode == Mode::Live,
            "Docker mutation disabled in observation mode"
        );
        Ok(())
    }
    async fn inspect(&self, id: &str) -> Result<Container> {
        let v = self
            .api
            .inspect_container(id, None::<InspectContainerOptions>)
            .await
            .context("Inspect container")?;
        Container::from_value(serde_json::to_value(v)?)
    }
    async fn all(&self) -> Result<Vec<Container>> {
        let list = self
            .api
            .list_containers(Some(ListContainersOptions::<String> {
                all: true,
                ..Default::default()
            }))
            .await?;
        self.inspect_many(list.into_iter().filter_map(|row| row.id).collect())
            .await
    }
    /// Inspect a few containers at a time: one by one, two dozen containers
    /// make every command wait for the sum of the calls. Order is preserved.
    async fn inspect_many(&self, ids: Vec<String>) -> Result<Vec<Container>> {
        stream::iter(ids)
            .map(|id| async move { self.inspect(&id).await })
            .buffered(8)
            .try_collect()
            .await
    }
    async fn project_containers(&self, project: &str) -> Result<Vec<Container>> {
        ensure!(valid_name(project), "Invalid project name");
        let filters = std::collections::HashMap::from([(
            "label".to_owned(),
            vec![format!("com.docker.compose.project={project}")],
        )]);
        let list = self
            .api
            .list_containers(Some(ListContainersOptions::<String> {
                all: true,
                filters,
                ..Default::default()
            }))
            .await?;
        let ids = list
            .into_iter()
            .map(|row| row.id.context("Missing project container ID"))
            .collect::<Result<Vec<_>>>()?;
        let cs = self.inspect_many(ids).await?;
        ensure!(
            cs.iter().all(|c| c.project == project),
            "Project labels changed during inspection"
        );
        Ok(cs)
    }
    async fn self_container(&self) -> Result<Container> {
        // Identify the container by its own ID (see config::container_id), never by a
        // name alone: during the migration a Python "nas-bot" may still exist
        // next to "Theo-Bot".
        let hint = &self.cfg.self_id_hint;
        ensure!(
            (12..=64).contains(&hint.len()) && hint.bytes().all(|b| b.is_ascii_hexdigit()),
            "Running process does not match the fixed TheoBot container"
        );
        let me = self
            .inspect(hint)
            .await
            .context("Cannot prove TheoBot identity; refusing mutation")?;
        ensure!(
            me.id.starts_with(hint),
            "Running process does not match the fixed TheoBot container"
        );
        ensure!(
            SELF_CONTAINERS.contains(&me.name.as_str())
                && valid_name(&me.project)
                && me.state == "running",
            "Cannot prove TheoBot project identity"
        );
        if self.cfg.mode == Mode::Live {
            ensure!(
                Self::has_bind(&me, &self.cfg.stack_dir, false),
                "Project tree is not a same-path read-only bind"
            );
            ensure!(
                Self::has_bind(&me, &self.cfg.data_dir, true),
                "Database directory is not a dedicated same-path writable bind"
            );
            for (index, (_, target)) in self.cfg.volumes.iter().enumerate() {
                let source = format!("/volume{}", index + 1);
                ensure!(
                    me.mounts.iter().any(|m| m.kind == "bind"
                        && m.source == source
                        && Path::new(&m.destination) == target
                        && !m.writable),
                    "NAS volume mount source or destination is not verified"
                );
            }
        }
        Ok(me)
    }
    fn has_bind(me: &Container, p: &Path, writable: bool) -> bool {
        me.mounts.iter().any(|m| {
            m.kind == "bind"
                && Path::new(&m.source) == p
                && Path::new(&m.destination) == p
                && m.writable == writable
        })
    }
    async fn self_project(&self) -> Result<String> {
        Ok(self.self_container().await?.project)
    }
    fn protected(&self, project: &str, own: &str, cs: &[Container]) -> bool {
        project == own
            || self.cfg.policies.policy(project) == Policy::Protected
            || cs.iter().any(Container::protected_identity)
    }
    async fn guarded(&self, project: &str, source: &str) -> Result<Vec<Container>> {
        self.live()?;
        let own = self.self_project().await?;
        let cs = self.project_containers(project).await?;
        ensure!(!cs.is_empty(), "Project has no containers");
        ensure!(!self.protected(project, &own, &cs), "Protected project");
        let policy = self.cfg.policies.policy(project);
        // Repair of an already authorized operation never asks for new confirmation.
        ensure!(
            matches!(source, "manual" | "confirmed" | "recovery"),
            "Unknown operation authorization source"
        );
        if source != "recovery"
            && (policy == Policy::Confirm || cs.iter().any(Container::critical_identity))
        {
            ensure!(source == "confirmed", "Second confirmation required");
        }
        Ok(cs)
    }

    fn compose_args(spec: &ComposeSpec, override_file: Option<&Path>) -> Vec<String> {
        let mut args = vec![
            "compose".into(),
            "-p".into(),
            spec.project.clone(),
            "--project-directory".into(),
            spec.working_dir.to_string_lossy().into_owned(),
        ];
        for f in &spec.files {
            args.extend(["-f".into(), f.to_string_lossy().into_owned()]);
        }
        if let Some(f) = override_file {
            args.extend(["-f".into(), f.to_string_lossy().into_owned()]);
        }
        args
    }

    // Never invoke a shell or inherit bot credentials into Compose interpolation.
    async fn cli(
        &self,
        args: &[String],
        cwd: &Path,
        limit: Duration,
        stage: &str,
    ) -> Result<Vec<u8>> {
        let mut cmd = Command::new("docker");
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", "/tmp")
            .env("DOCKER_HOST", format!("unix://{}", self.cfg.docker_socket))
            .env("LANG", "C.UTF-8");
        if let Some(p) = &self.cfg.docker_config {
            cmd.env("DOCKER_CONFIG", p);
        }
        run_bounded(cmd, limit, stage).await
    }
    async fn compose(
        &self,
        spec: &ComposeSpec,
        override_file: Option<&Path>,
        extra: Vec<String>,
        seconds: u64,
        stage: &str,
    ) -> Result<Vec<u8>> {
        let mut args = Self::compose_args(spec, override_file);
        args.extend(extra);
        self.cli(
            &args,
            &spec.working_dir,
            Duration::from_secs(seconds),
            stage,
        )
        .await
    }
    fn checked_path(&self, p: &Path, directory: bool) -> Result<PathBuf> {
        ensure!(p.is_absolute(), "Relative Compose path is unsupported");
        let p = p.canonicalize().context("Compose path missing")?;
        ensure!(
            p.starts_with(&self.cfg.stack_dir) && !p.starts_with(&self.cfg.data_dir),
            "Compose path outside permitted project tree"
        );
        ensure!(
            if directory { p.is_dir() } else { p.is_file() },
            "Unexpected Compose file type"
        );
        Ok(p)
    }
    fn paths_from(&self, c: &Container) -> Result<(PathBuf, Vec<PathBuf>)> {
        let work = self.checked_path(
            Path::new(
                c.labels
                    .get("com.docker.compose.project.working_dir")
                    .context("Missing Compose working directory label")?,
            ),
            true,
        )?;
        let files = c
            .labels
            .get("com.docker.compose.project.config_files")
            .context("Missing Compose files label")?;
        let mut base = Vec::new();
        for f in files.split(',').filter(|f| !f.is_empty()) {
            let p = self.checked_path(Path::new(f), false)?;
            ensure!(
                p.starts_with(&work),
                "Compose file outside its working directory"
            );
            base.push(p);
        }
        ensure!(!base.is_empty(), "No base Compose files");
        Ok((work, base))
    }
    async fn resolved(&self, spec: &ComposeSpec) -> Result<(String, Value)> {
        let raw = self
            .compose(
                spec,
                None,
                vec!["config".into(), "--format".into(), "json".into()],
                30,
                "Resolve Compose configuration",
            )
            .await?;
        let v: Value = serde_json::from_slice(&raw).context("Invalid resolved Compose JSON")?;
        let hash = hex::encode(Sha256::digest(serde_json::to_vec(&v)?));
        Ok((hash, v))
    }
    fn validate_protected_services(resolved: &Value) -> Result<()> {
        let services = resolved
            .get("services")
            .and_then(Value::as_object)
            .context("Missing Compose services")?;
        for (name, service) in services {
            let repo = image_repository(
                service
                    .get("image")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            );
            let named = service
                .get("container_name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            ensure!(
                ![name.as_str(), repo.as_str(), named]
                    .iter()
                    .any(|s| protected_identity(s)),
                "Protected service in Compose config"
            );
        }
        Ok(())
    }
    async fn validate_spec(&self, spec: &ComposeSpec) -> Result<()> {
        ensure!(valid_name(&spec.project), "Invalid stored project");
        ensure!(
            self.checked_path(&spec.working_dir, true)? == spec.working_dir,
            "Working directory changed"
        );
        ensure!(!spec.files.is_empty(), "Empty stored Compose files");
        for p in &spec.files {
            ensure!(
                self.checked_path(p, false)? == *p && p.starts_with(&spec.working_dir),
                "Compose path changed"
            );
        }
        let (hash, resolved) = self.resolved(spec).await?;
        ensure!(
            hash == spec.config_hash,
            "Compose configuration changed; refusing to apply or restore"
        );
        Self::validate_protected_services(&resolved)
    }
    async fn image_id(&self, reference: &str) -> Result<Option<String>> {
        match self.api.inspect_image(reference).await {
            Ok(info) => {
                let id = info.id.context("Image has no ID")?;
                ensure!(valid_image_id(&id), "Invalid image ID");
                Ok(Some(id))
            }
            Err(DockerError::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn volume_identity(&self, name: &str) -> Result<VolumeIdentity> {
        let v = self
            .api
            .inspect_volume(name)
            .await
            .context("Required named volume is missing")?;
        VolumeIdentity::from_inspect(&serde_json::to_value(v)?)
    }
    async fn validate_storage(&self, snapshot: &Snapshot) -> Result<()> {
        let storage = snapshot
            .storage
            .as_ref()
            .context("Snapshot predates storage safety checks; manual recovery required")?;
        ensure!(
            storage.mounts.keys().eq(snapshot.active.keys()),
            "Stored mount inventory does not match active services"
        );
        storage::validate_binds(&self.cfg, storage)?;
        for (name, expected) in &storage.named_volumes {
            ensure!(
                &self.volume_identity(name).await? == expected,
                "Named volume identity changed"
            );
        }
        Ok(())
    }
    fn active_args(snapshot: &Snapshot) -> Vec<String> {
        let mut args = vec![
            "up".into(),
            "-d".into(),
            "--no-deps".into(),
            "--no-build".into(),
            "--pull".into(),
            "never".into(),
            "--force-recreate".into(),
        ];
        for (name, s) in &snapshot.active {
            args.extend(["--scale".into(), format!("{name}={}", s.replicas)]);
        }
        args.extend(snapshot.active.keys().cloned());
        args
    }
    /// Compose recreates a container by creating "<old id[:12]>_<name>",
    /// stopping and removing the old one, then renaming. A crash in between
    /// leaves that stopped temporary container next to the original, and with
    /// `container_name` (used by every UGOS project) the next `up` fails on the
    /// name conflict. Only that exact, stopped leftover is removed; volumes are
    /// kept (no -v) and stay attached to the original container.
    async fn remove_recreate_leftovers(&self, snapshot: &Snapshot) -> Result<()> {
        let cs = self.project_containers(&snapshot.spec.project).await?;
        for c in &cs {
            if !snapshot.active.contains_key(&c.service) || !c.stopped() {
                continue;
            }
            let Some((prefix, rest)) = c.name.split_once('_') else {
                continue;
            };
            let leftover = prefix.len() == 12
                && prefix.bytes().all(|b| b.is_ascii_hexdigit())
                && cs.iter().any(|o| {
                    o.id != c.id
                        && o.service == c.service
                        && o.id.starts_with(prefix)
                        && o.name == rest
                });
            if leftover {
                tracing::warn!(container = %c.name, "Removing leftover of an interrupted recreation");
                self.cli(
                    &["container".into(), "rm".into(), c.id.clone()],
                    &self.cfg.data_dir,
                    Duration::from_secs(60),
                    "Remove interrupted recreation leftover",
                )
                .await?;
            }
        }
        Ok(())
    }

    fn read_current_shape(
        &self,
        snapshot: &Snapshot,
        cs: &[Container],
        expected: Option<&Images>,
        require_original_ids: bool,
        require_healthy: bool,
    ) -> Result<Vec<(String, i64)>> {
        let mut active = BTreeMap::<String, Vec<&Container>>::new();
        let mut stopped = Vec::new();
        for c in cs {
            ensure!(!c.oneoff(), "One-off container appeared");
            if snapshot.active.contains_key(&c.service) {
                if require_healthy {
                    ensure!(c.healthy(), "Active container is not healthy");
                } else {
                    ensure!(
                        matches!(c.state.as_str(), "running" | "restarting"),
                        "Active service was stopped or paused after update"
                    );
                }
                let inventory = snapshot
                    .storage
                    .as_ref()
                    .context("Missing stored persistent mount inventory")?;
                storage::verify_service_mounts(inventory, &c.service, &c.mounts)?;
                active.entry(c.service.clone()).or_default().push(c);
            } else {
                ensure!(c.stopped(), "Unexpected active container");
                stopped.push(StoppedContainer {
                    id: c.id.clone(),
                    service: c.service.clone(),
                    image_id: c.image_id.clone(),
                });
            }
        }
        stopped.sort_by(|a, b| a.id.cmp(&b.id));
        ensure!(
            stopped == snapshot.stopped,
            "Intentionally stopped containers changed"
        );
        let mut signature = Vec::new();
        for (name, s) in &snapshot.active {
            let group = active.get(name).context("Expected service missing")?;
            ensure!(group.len() == s.replicas, "Unexpected replica count");
            let mut ids = Vec::new();
            for c in group {
                if let Some(expected) = expected {
                    ensure!(
                        expected.get(name) == Some(&c.image_id),
                        "Unexpected running image"
                    );
                }
                ensure!(
                    !require_healthy || !s.healthcheck || c.health == "healthy",
                    "Healthcheck missing or not healthy"
                );
                ids.push(c.id.clone());
                signature.push((c.id.clone(), c.restart_count));
            }
            ids.sort();
            if require_original_ids {
                ensure!(ids == s.container_ids, "Containers changed since snapshot");
            }
        }
        signature.sort();
        Ok(signature)
    }
    async fn ensure_repair_shape(&self, snapshot: &Snapshot) -> Result<Vec<String>> {
        self.live()?;
        let own = self.self_project().await?;
        let cs = self.project_containers(&snapshot.spec.project).await?;
        ensure!(
            !self.protected(&snapshot.spec.project, &own, &cs),
            "Protected project"
        );
        // Missing active containers can be recreated only from a validated
        // snapshot with explicit, unchanged persistence sources.
        let inventory = snapshot
            .storage
            .as_ref()
            .context("Missing stored persistent mount inventory")?;
        let mut counts = BTreeMap::<String, usize>::new();
        let mut signature = Vec::new();
        let stopped_ids: BTreeSet<_> = snapshot.stopped.iter().map(|c| c.id.as_str()).collect();
        let mut seen = BTreeSet::new();
        for c in &cs {
            ensure!(!c.oneoff(), "Unexpected one-off container");
            let (work, files) = self.paths_from(c)?;
            ensure!(
                work == snapshot.spec.working_dir && files == snapshot.spec.files,
                "Project topology changed"
            );
            signature.push(c.id.clone());
            if let Some(s) = snapshot.active.get(&c.service) {
                storage::verify_service_mounts(inventory, &c.service, &c.mounts)?;
                // A Compose recreation interrupted by a crash leaves the old
                // container stopped next to a created "<id>_<name>" one. Those
                // stopped leftovers are converged by the restoring `up`, which
                // keeps the configured replica count; running extras are not.
                if c.stopped() {
                    continue;
                }
                let count = counts.entry(c.service.clone()).or_default();
                *count += 1;
                ensure!(
                    *count <= s.replicas,
                    "Unexpected additional active replicas"
                );
                continue;
            }
            ensure!(
                c.stopped()
                    && stopped_ids.contains(c.id.as_str())
                    && snapshot.stopped.iter().any(|s| s.id == c.id
                        && s.service == c.service
                        && s.image_id == c.image_id),
                "Unexpected stopped or foreign container"
            );
            seen.insert(c.id.as_str());
        }
        ensure!(seen == stopped_ids, "Stopped container missing");
        signature.sort();
        Ok(signature)
    }
}

#[async_trait]
impl Engine for DockerEngine {
    async fn projects(&self) -> Result<Vec<ProjectView>> {
        let own = self.self_project().await.ok();
        let mut groups = BTreeMap::<String, Vec<Container>>::new();
        for c in self.all().await? {
            groups
                .entry(if c.project.is_empty() {
                    "altri".into()
                } else {
                    c.project.clone()
                })
                .or_default()
                .push(c);
        }
        Ok(groups
            .into_iter()
            .map(|(name, cs)| {
                let protected = own
                    .as_deref()
                    .is_none_or(|own| self.protected(&name, own, &cs))
                    || name == "altri";
                let mut containers: Vec<_> =
                    cs.into_iter().map(|c| (c.name.clone(), c.icon())).collect();
                containers.sort();
                ProjectView {
                    name,
                    protected,
                    containers,
                }
            })
            .collect())
    }

    async fn resolve_event(&self, image: &str, container: &str) -> Result<Option<String>> {
        // Container identity is validated against live Docker state, never trusted
        // from arbitrary webhook project names. Unknown events are notification-only.
        if container.is_empty()
            || container.len() > 128
            || !container
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'/'))
        {
            return Ok(None);
        }
        let c = match self
            .api
            .inspect_container(
                container.trim_start_matches('/'),
                None::<InspectContainerOptions>,
            )
            .await
        {
            Ok(c) => Container::from_value(serde_json::to_value(c)?)?,
            Err(DockerError::DockerResponseServerError {
                status_code: 404, ..
            }) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if !valid_name(&c.project) || c.state != "running" {
            return Ok(None);
        }
        // After a rollback the container keeps its original registry reference
        // (the local tag is re-pointed), so Diun keeps reporting that reference.
        if canonical_image(image) == canonical_image(&c.image_ref) {
            return Ok(Some(c.project));
        }
        Ok(None)
    }
    async fn authorize(&self, project: &str, source: &str) -> Result<()> {
        self.guarded(project, source).await?;
        Ok(())
    }
    async fn space_check(&self) -> Result<()> {
        self.live()?;
        if self.cfg.min_free_bytes == 0 {
            return Ok(());
        }
        // Docker storage lives on one of the NAS volumes (on TheoNAS: Vol 3).
        // Measure the free space of that filesystem through TheoBot's read-only
        // view of the volume; no bind of the Docker storage itself is needed.
        let info = self.api.info().await?;
        let root = PathBuf::from(info.docker_root_dir.context("Docker root not reported")?);
        let local = storage::nas_path(&self.cfg, &root).with_context(|| {
            format!(
                "Docker storage {} is not on a NAS volume mounted in TheoBot; \
                 set MIN_FREE_GIB=0 to disable the free-space check",
                root.display()
            )
        })?;
        let probe = storage::nearest_readable(&local)?;
        ensure!(
            self.cfg
                .volumes
                .iter()
                .any(|(_, mount)| probe.starts_with(mount)),
            "Free-space probe left the mounted NAS volume"
        );
        ensure!(
            fs2::available_space(&probe)? >= self.cfg.min_free_bytes,
            "Insufficient Docker storage space"
        );
        ensure!(
            fs2::available_space(&self.cfg.data_dir)? >= self.cfg.min_free_bytes,
            "Insufficient database filesystem space"
        );
        Ok(())
    }
    async fn snapshot(&self, project: &str, job_id: &str) -> Result<Snapshot> {
        let cs = self.guarded(project, "recovery").await?;
        ensure!(
            job_id.len() == 32 && job_id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid job ID"
        );
        let (work, files) = self.paths_from(&cs[0])?;
        let mut spec = ComposeSpec {
            project: project.into(),
            working_dir: work,
            files,
            config_hash: String::new(),
        };
        for c in &cs {
            let (work, files) = self.paths_from(c)?;
            ensure!(
                work == spec.working_dir && files == spec.files,
                "Conflicting Compose metadata"
            );
            ensure!(
                !c.oneoff() && valid_service(&c.service),
                "Unsupported one-off or service"
            );
            ensure!(valid_image_id(&c.image_id), "Unknown container image");
        }
        let (hash, resolved) = self.resolved(&spec).await?;
        spec.config_hash = hash;
        let services = resolved
            .get("services")
            .and_then(Value::as_object)
            .context("Missing Compose services")?;
        Self::validate_protected_services(&resolved)?;
        let mut groups = BTreeMap::<String, Vec<&Container>>::new();
        for c in &cs {
            groups.entry(c.service.clone()).or_default().push(c);
        }
        let mut active = BTreeMap::new();
        let mut stopped = Vec::new();
        let mut inventory = StorageSnapshot::default();
        for (index, (name, group)) in groups.into_iter().enumerate() {
            let svc = services
                .get(&name)
                .context("Deployed service missing from base Compose config")?;
            if group.iter().all(|c| c.stopped()) {
                for c in group {
                    stopped.push(StoppedContainer {
                        id: c.id.clone(),
                        service: c.service.clone(),
                        image_id: c.image_id.clone(),
                    });
                }
                continue;
            }
            ensure!(
                group.iter().all(|c| c.healthy()),
                "Mixed running/stopped replicas or unhealthy baseline"
            );
            ensure!(
                svc.get("build").is_none(),
                "Buildable service unsupported for automated registry updates"
            );
            let image = svc
                .get("image")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .context("Service image missing")?;
            ensure!(
                !owned_pin(image) && !image.starts_with("theobot-rollback:"),
                "Base file may not use a bot rollback pin"
            );
            let first = group[0];
            let volumes = storage::capture_service(
                &self.cfg,
                &resolved,
                &name,
                &first.mounts,
                &mut inventory,
            )?;
            for c in &group {
                storage::verify_service_mounts(&inventory, &name, &c.mounts)?;
            }
            for volume in volumes {
                if !inventory.named_volumes.contains_key(&volume) {
                    inventory
                        .named_volumes
                        .insert(volume.clone(), self.volume_identity(&volume).await?);
                }
            }
            ensure!(
                group.iter().all(|c| c.image_id == first.image_id
                    && (c.health_declared == first.health_declared)
                    && canonical_image(&c.image_ref) == canonical_image(image)),
                "Replica images or healthchecks differ"
            );
            let mut ids: Vec<_> = group.iter().map(|c| c.id.clone()).collect();
            ids.sort();
            active.insert(
                name,
                ServiceSnapshot {
                    original_image: image.into(),
                    image_id: first.image_id.clone(),
                    pin: format!("theobot-rollback:{job_id}-{index}"),
                    replicas: group.len(),
                    container_ids: ids,
                    healthcheck: first.health_declared || !first.health.is_empty(),
                },
            );
        }
        ensure!(
            !active.is_empty(),
            "Project is intentionally stopped; nothing to update"
        );
        stopped.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Snapshot {
            spec,
            active,
            stopped,
            storage: Some(inventory),
        })
    }
    async fn retain(&self, snapshot: &Snapshot) -> Result<()> {
        self.live()?;
        for s in snapshot.active.values() {
            ensure!(
                owned_pin(&s.pin) && valid_image_id(&s.image_id),
                "Invalid rollback pin"
            );
            if let Some(id) = self.image_id(&s.pin).await? {
                ensure!(id == s.image_id, "Rollback pin collision");
                continue;
            }
            self.cli(
                &[
                    "image".into(),
                    "tag".into(),
                    s.image_id.clone(),
                    s.pin.clone(),
                ],
                &self.cfg.data_dir,
                Duration::from_secs(60),
                "Retain rollback image",
            )
            .await?;
            ensure!(
                self.image_id(&s.pin).await?.as_deref() == Some(s.image_id.as_str()),
                "Rollback pin validation failed"
            );
        }
        Ok(())
    }
    async fn pull(&self, snapshot: &Snapshot) -> Result<Images> {
        self.live()?;
        self.validate_spec(&snapshot.spec).await?;
        let cs = self.guarded(&snapshot.spec.project, "recovery").await?;
        self.read_current_shape(snapshot, &cs, Some(&snapshot.old_images()), true, true)?;
        self.validate_storage(snapshot).await?;
        let mut args = vec![
            "pull".into(),
            "--policy".into(),
            "always".into(),
            "--quiet".into(),
        ];
        args.extend(snapshot.active.keys().cloned());
        self.compose(&snapshot.spec, None, args, 1800, "Pull project images")
            .await?;
        let mut images = Images::new();
        for (name, s) in &snapshot.active {
            images.insert(
                name.clone(),
                self.image_id(&s.original_image)
                    .await?
                    .context("Pulled image unavailable")?,
            );
        }
        Ok(images)
    }
    async fn preflight_apply(&self, snapshot: &Snapshot, expected: &Images) -> Result<()> {
        self.live()?;
        self.validate_spec(&snapshot.spec).await?;
        let cs = self.guarded(&snapshot.spec.project, "recovery").await?;
        self.read_current_shape(snapshot, &cs, Some(&snapshot.old_images()), true, true)?;
        self.validate_storage(snapshot).await?;
        for (name, s) in &snapshot.active {
            ensure!(
                self.image_id(&s.original_image).await?.as_ref() == expected.get(name),
                "Image tag changed after pull"
            );
        }
        Ok(())
    }
    async fn apply(&self, snapshot: &Snapshot, expected: &Images) -> Result<()> {
        self.preflight_apply(snapshot, expected).await?;
        self.compose(
            &snapshot.spec,
            None,
            Self::active_args(snapshot),
            900,
            "Apply project update",
        )
        .await?;
        Ok(())
    }
    async fn verify(&self, snapshot: &Snapshot, expected: &Images) -> Result<()> {
        let deadline = Instant::now() + self.cfg.verify_timeout;
        while Instant::now() < deadline {
            let check = timeout_at(deadline, self.project_containers(&snapshot.spec.project)).await;
            if let Ok(Ok(cs)) = check {
                // Healthy now, and no container (re)started within the stable
                // period. Containers that have been up for days pass at once.
                let now = jiff::Timestamp::now();
                if self
                    .read_current_shape(snapshot, &cs, Some(expected), false, true)
                    .is_ok()
                    && cs
                        .iter()
                        .filter(|c| snapshot.active.contains_key(&c.service))
                        .all(|c| c.uptime(now) >= self.cfg.stable_period)
                {
                    timeout_at(deadline, self.validate_storage(snapshot))
                        .await
                        .context("Filesystem verification timed out")??;
                    return Ok(());
                }
            }
            sleep(Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())))
                .await;
        }
        bail!("Project did not stabilize before verification deadline")
    }
    async fn validate_manual_rollback(&self, snapshot: &Snapshot, expected: &Images) -> Result<()> {
        self.validate_spec(&snapshot.spec).await?;
        let cs = self.guarded(&snapshot.spec.project, "recovery").await?;
        self.read_current_shape(snapshot, &cs, Some(expected), false, false)?;
        self.validate_storage(snapshot).await
    }
    async fn restore(&self, snapshot: &Snapshot, _job_id: &str) -> Result<()> {
        self.live()?;
        self.validate_spec(&snapshot.spec).await?;
        self.validate_storage(snapshot).await?;
        let first = self.ensure_repair_shape(snapshot).await?;
        // Allow already-issued daemon operations a short settling period after a
        // timeout; a changing project is not safe to restore concurrently.
        sleep(Duration::from_secs(3)).await;
        ensure!(
            first == self.ensure_repair_shape(snapshot).await?,
            "Project membership still changing; refusing concurrent restore"
        );
        for s in snapshot.active.values() {
            ensure!(
                owned_pin(&s.pin)
                    && self.image_id(&s.pin).await?.as_deref() == Some(s.image_id.as_str()),
                "Retained rollback image missing or changed"
            );
        }
        self.remove_recreate_leftovers(snapshot).await?;
        // Re-point each original tag at the retained image, exactly as the
        // Python bot did. The Compose files stay untouched, UGOS recreating the
        // project keeps the restored version, and Diun keeps watching the
        // original registry reference. A digest-pinned reference needs no tag.
        let mut shared = BTreeSet::new();
        let outside: Vec<Container> = self
            .all()
            .await?
            .into_iter()
            .filter(|c| c.project != snapshot.spec.project)
            .collect();
        for s in snapshot.active.values() {
            if s.original_image.contains('@') {
                continue;
            }
            if outside
                .iter()
                .any(|c| canonical_image(&c.image_ref) == canonical_image(&s.original_image))
            {
                shared.insert(s.original_image.clone());
            }
            self.cli(
                &[
                    "image".into(),
                    "tag".into(),
                    s.pin.clone(),
                    s.original_image.clone(),
                ],
                &self.cfg.data_dir,
                Duration::from_secs(60),
                "Restore original image tag",
            )
            .await?;
            ensure!(
                self.image_id(&s.original_image).await?.as_deref() == Some(s.image_id.as_str()),
                "Original tag does not point at the retained image"
            );
        }
        for image in &shared {
            // Other projects keep running their current image; only their next
            // recreation would use the restored version of this shared tag.
            tracing::warn!(%image, "Restored tag is also used by another project");
        }
        self.compose(
            &snapshot.spec,
            None,
            Self::active_args(snapshot),
            900,
            "Restore project images",
        )
        .await?;
        self.verify(snapshot, &snapshot.old_images()).await
    }
    async fn remove_pin(&self, pin: &ServiceSnapshot) -> Result<bool> {
        self.live()?;
        self.self_container().await?;
        ensure!(owned_pin(&pin.pin), "Refusing to remove non-TheoBot tag");
        match self.image_id(&pin.pin).await? {
            None => return Ok(true),
            Some(id) => ensure!(id == pin.image_id, "Rollback tag ownership changed"),
        }
        // Never remove a tag in use by any container, including stopped ones.
        if self.all().await?.iter().any(|c| c.image_ref == pin.pin) {
            return Ok(false);
        }
        self.cli(
            &["image".into(), "rm".into(), pin.pin.clone()],
            &self.cfg.data_dir,
            Duration::from_secs(60),
            "Remove obsolete rollback tag",
        )
        .await?;
        Ok(self.image_id(&pin.pin).await?.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(at: &str) -> Container {
        Container::from_value(json!({"Id": "x", "State": {"StartedAt": at}})).unwrap()
    }

    #[test]
    fn uptime_counts_from_the_last_start_and_never_guesses() {
        let now: jiff::Timestamp = "2026-12-24T08:00:40Z".parse().unwrap();
        let up = |at| started(at).uptime(now);
        assert_eq!(up("2026-12-24T08:00:00Z"), Duration::from_secs(40));
        assert!(up("2026-12-20T08:00:00.123456789Z") > Duration::from_secs(86400));
        // Never started, in the future or unreadable: not stable yet.
        assert_eq!(up("2026-12-24T09:00:00Z"), Duration::ZERO);
        assert_eq!(up(""), Duration::ZERO);
        // Docker's zero time belongs to a container that is not running, which
        // the health check refuses before uptime matters.
        assert!(!started("0001-01-01T00:00:00Z").healthy());
    }
}
