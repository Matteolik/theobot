use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
pub fn new_id() -> String {
    Uuid::new_v4().simple().to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ComposeSpec {
    pub project: String,
    pub working_dir: PathBuf,
    pub files: Vec<PathBuf>,
    pub config_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceSnapshot {
    pub original_image: String,
    pub image_id: String,
    pub pin: String,
    pub replicas: usize,
    pub container_ids: Vec<String>,
    pub healthcheck: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoppedContainer {
    pub id: String,
    pub service: String,
    pub image_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub spec: ComposeSpec,
    pub active: BTreeMap<String, ServiceSnapshot>,
    pub stopped: Vec<StoppedContainer>,
    #[serde(default)]
    pub storage: Option<crate::storage::StorageSnapshot>,
}

pub type Images = BTreeMap<String, String>;

impl Snapshot {
    pub fn old_images(&self) -> Images {
        self.active
            .iter()
            .map(|(name, s)| (name.clone(), s.image_id.clone()))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: String,
    pub project: String,
    pub kind: String,
    pub source: String,
    pub state: String,
    pub target_id: Option<String>,
    pub snapshot: Option<Snapshot>,
    pub after: Option<Images>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Button {
    pub text: String,
    pub data: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    #[serde(default)]
    pub rows: Vec<Vec<Button>>,
}
impl Notice {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            rows: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Update,
    ConfirmUpdate,
    Rollback,
    ConfirmRollback,
    Ignore,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Confirmation {
    pub token: String,
    pub scope: String,
    pub action: Action,
    pub project: String,
    pub target_id: Option<String>,
    pub expires: i64,
}
impl Confirmation {
    pub fn new(action: Action, project: &str, target_id: Option<String>, ttl: u64) -> Self {
        Self {
            token: format!("t:{}", new_id()),
            scope: new_id(),
            action,
            project: project.into(),
            target_id,
            expires: now() + ttl as i64,
        }
    }
    pub fn paired(mut self, other: &Self) -> Self {
        self.scope = other.scope.clone();
        self
    }
    pub fn button(&self, text: impl Into<String>) -> Button {
        Button {
            text: text.into(),
            data: self.token.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProjectView {
    pub name: String,
    pub protected: bool,
    pub containers: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiunEvent {
    pub image: String,
    pub digest: String,
    pub platform: String,
    pub container_id: String,
    pub container_name: String,
}

/// Independent Telegram health signals. Successful polling cannot undo a
/// failed delivery, and successful delivery cannot hide a polling conflict.
pub struct ControlGate {
    poll: std::sync::atomic::AtomicBool,
    delivery: std::sync::atomic::AtomicBool,
}
impl ControlGate {
    pub fn new(poll_ready: bool) -> Self {
        Self {
            poll: std::sync::atomic::AtomicBool::new(poll_ready),
            delivery: std::sync::atomic::AtomicBool::new(true),
        }
    }
    pub fn ready(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.poll.load(Ordering::Acquire) && self.delivery.load(Ordering::Acquire)
    }
    pub fn set_poll(&self, ready: bool) {
        self.poll.store(ready, std::sync::atomic::Ordering::Release)
    }
    pub fn set_delivery(&self, ready: bool) {
        self.delivery
            .store(ready, std::sync::atomic::Ordering::Release)
    }
}
