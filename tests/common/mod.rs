#![allow(dead_code)]
use anyhow::{bail, Result};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use theobot::{
    config::{Config, Mode, Policies, CONFIRM_DEFAULT, PROTECTED_DEFAULT},
    docker::Engine,
    model::*,
};

pub fn config(path: &Path, mode: Mode) -> Arc<Config> {
    Arc::new(Config {
        mode,
        token: "123456:placeholder-test-token".into(),
        chat_id: 100,
        user_id: 100,
        webhook_hash: Sha256::digest(b"test-secret-of-at-least-32-characters").into(),
        listen: "127.0.0.1:8080".into(),
        stack_dir: path.into(),
        data_dir: path.join("data"),
        docker_socket: "/var/run/docker.sock".into(),
        self_id_hint: String::new(),
        docker_config: None,
        kuma_url: "http://localhost:3001".into(),
        telegram_api: None,
        kuma_slug: "nas".into(),
        policies: Policies::from_lists(CONFIRM_DEFAULT, PROTECTED_DEFAULT).unwrap(),
        group_window: Duration::ZERO,
        confirm_ttl: Duration::from_secs(600),
        notice_ttl: Duration::from_secs(7 * 86400),
        verify_timeout: Duration::from_secs(180),
        stable_period: Duration::from_secs(30),
        min_free_bytes: 5 * 1024 * 1024 * 1024,
        volumes: vec![],
    })
}
pub fn snapshot(project: &str, id: &str) -> Snapshot {
    Snapshot {
        spec: ComposeSpec {
            project: project.into(),
            working_dir: "/stack".into(),
            files: vec!["/stack/compose.yaml".into()],
            config_hash: "hash".into(),
        },
        active: BTreeMap::from([(
            "web".into(),
            ServiceSnapshot {
                original_image: "registry/example:latest".into(),
                image_id: "old".into(),
                pin: format!("theobot-rollback:{id}-0"),
                replicas: 1,
                container_ids: vec!["running".into()],
                healthcheck: true,
            },
        )]),
        stopped: vec![StoppedContainer {
            id: "stopped".into(),
            service: "optional".into(),
            image_id: "offline".into(),
        }],
        storage: Some(theobot::storage::StorageSnapshot::default()),
    }
}

#[derive(Default)]
pub struct Fake {
    pub calls: Mutex<Vec<String>>,
    pub fail: Mutex<Vec<String>>,
    pub unchanged: Mutex<bool>,
}
impl Fake {
    fn step(&self, name: &str) -> Result<()> {
        self.calls.lock().unwrap().push(name.into());
        if self.fail.lock().unwrap().iter().any(|s| s == name) {
            bail!("Injected failure")
        }
        Ok(())
    }
    pub fn fail_at(&self, names: &[&str]) {
        *self.fail.lock().unwrap() = names.iter().map(|s| s.to_string()).collect()
    }
    pub fn called(&self, name: &str) -> bool {
        self.calls.lock().unwrap().iter().any(|s| s == name)
    }
}
#[async_trait]
impl Engine for Fake {
    async fn projects(&self) -> Result<Vec<ProjectView>> {
        Ok(vec![])
    }
    async fn resolve_event(&self, _: &str, c: &str) -> Result<Option<String>> {
        self.step("resolve")?;
        Ok(if c == "known" {
            Some("homepage".into())
        } else {
            None
        })
    }
    async fn authorize(&self, p: &str, _: &str) -> Result<()> {
        if p == "uptime-kuma" {
            bail!("protected")
        }
        self.step("authorize")
    }
    async fn space_check(&self) -> Result<()> {
        self.step("space")
    }
    async fn snapshot(&self, p: &str, id: &str) -> Result<Snapshot> {
        self.step("snapshot")?;
        Ok(snapshot(p, id))
    }
    async fn retain(&self, _: &Snapshot) -> Result<()> {
        self.step("retain")
    }
    async fn pull(&self, s: &Snapshot) -> Result<Images> {
        self.step("pull")?;
        Ok(if *self.unchanged.lock().unwrap() {
            s.old_images()
        } else {
            BTreeMap::from([("web".into(), "new".into())])
        })
    }
    async fn preflight_apply(&self, _: &Snapshot, _: &Images) -> Result<()> {
        self.step("preflight")
    }
    async fn apply(&self, _: &Snapshot, _: &Images) -> Result<()> {
        self.step("apply")
    }
    async fn verify(&self, s: &Snapshot, i: &Images) -> Result<()> {
        self.step(if &s.old_images() == i {
            "baseline"
        } else {
            "verify"
        })
    }
    async fn validate_manual_rollback(&self, _: &Snapshot, _: &Images) -> Result<()> {
        self.step("validate_rollback")
    }
    async fn restore(&self, _: &Snapshot, _: &str) -> Result<()> {
        self.step("restore")
    }
    async fn remove_pin(&self, _: &ServiceSnapshot) -> Result<bool> {
        self.step("cleanup")?;
        Ok(true)
    }
}
