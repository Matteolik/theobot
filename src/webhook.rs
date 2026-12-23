use crate::{config::Config, db::Db, docker::Engine, model::DiunEvent};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use tokio::time::{sleep, timeout};
use tracing::warn;

pub const MAX_BODY: usize = 64 * 1024;

#[derive(Clone)]
pub struct WebhookState {
    pub cfg: Arc<Config>,
    pub db: Arc<Db>,
    pub engine: Arc<dyn Engine>,
}

#[derive(Deserialize)]
struct Event {
    status: String,
    #[serde(default)]
    image: String,
    #[serde(default)]
    digest: String,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
}

fn valid_text(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}
fn valid_digest(s: &str) -> bool {
    s.strip_prefix("sha256:")
        .is_some_and(|x| x.len() == 64 && x.bytes().all(|b| b.is_ascii_hexdigit()))
}
pub fn authorized(headers: &HeaderMap, hash: &[u8; 32]) -> bool {
    let candidate = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(candidate) = candidate else {
        return false;
    };
    if candidate.len() > 256 {
        return false;
    }
    let actual: [u8; 32] = Sha256::digest(candidate.as_bytes()).into();
    bool::from(actual.ct_eq(hash))
}

async fn protect(State(s): State<WebhookState>, request: Request, next: Next) -> Response {
    // Reject unauthenticated callers before reading their request body.
    if !authorized(request.headers(), &s.cfg.webhook_hash) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match timeout(Duration::from_secs(12), next.run(request)).await {
        Ok(response) => response,
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

async fn diun(State(s): State<WebhookState>, body: Bytes) -> StatusCode {
    let event: Event = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return StatusCode::BAD_REQUEST,
    };
    if event.status != "update" {
        return StatusCode::NO_CONTENT;
    }
    if !valid_text(&event.image, 512)
        || !valid_digest(&event.digest)
        || event.platform.len() > 128
        || event.platform.chars().any(char::is_control)
    {
        return StatusCode::BAD_REQUEST;
    }
    let metadata = |key: &str| {
        event
            .metadata
            .get(key)
            .filter(|s| valid_text(s, 128))
            .cloned()
            .unwrap_or_default()
    };
    // Never persist ctn_command, raw payloads or unrelated Diun metadata.
    let payload = DiunEvent {
        image: event.image.clone(),
        digest: event.digest.to_ascii_lowercase(),
        platform: event.platform.clone(),
        container_id: metadata("ctn_id"),
        container_name: metadata("ctn_names"),
    };
    let encoded = match serde_json::to_vec(&payload) {
        Ok(v) => v,
        Err(_) => return StatusCode::BAD_REQUEST,
    };
    let key = hex::encode(Sha256::digest(encoded));
    match s.db.accept_diun(&key, &payload) {
        Ok(_) => StatusCode::ACCEPTED,
        Err(e) => {
            warn!(error=%format!("{e:#}"),"Cannot persist Diun event");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}
pub fn router(s: WebhookState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT }))
        .route(
            "/diun",
            post(diun)
                .layer(DefaultBodyLimit::max(MAX_BODY))
                .layer(middleware::from_fn_with_state(s.clone(), protect)),
        )
        .with_state(s)
}

pub async fn resolve_pending_once(s: &WebhookState) -> anyhow::Result<usize> {
    let mut resolved = 0;
    for (raw_key, event) in s.db.pending_diun(16)? {
        let project = timeout(Duration::from_secs(20), async {
            for hint in [&event.container_id, &event.container_name] {
                if hint.is_empty() {
                    continue;
                }
                if let Some(p) = s.engine.resolve_event(&event.image, hint).await? {
                    return Ok::<String, anyhow::Error>(p);
                }
            }
            Ok("__unknown__".into())
        })
        .await;
        match project {
            Ok(Ok(project)) => {
                let key = hex::encode(Sha256::digest(serde_json::to_vec(&(
                    &project,
                    crate::docker::canonical_image(&event.image),
                    &event.digest,
                    &event.platform,
                ))?));
                s.db.resolve_diun(
                    &raw_key,
                    &key,
                    &project,
                    &event,
                    s.cfg.group_window.as_secs(),
                )?;
                resolved += 1;
            }
            _ => {
                // Docker temporarily unavailable. The raw event has already
                // been acknowledged durably and will be tried again.
                s.db.defer_diun(&raw_key)?;
            }
        }
    }
    Ok(resolved)
}

pub async fn dispatch_loop(state: WebhookState) -> anyhow::Result<()> {
    let mut last_maintenance = tokio::time::Instant::now();
    loop {
        resolve_pending_once(&state).await?;
        state.db.dispatch_due(
            &state.cfg.policies,
            state.cfg.mode,
            state.cfg.notice_ttl.as_secs(),
        )?;
        if last_maintenance.elapsed() >= Duration::from_secs(60) {
            state.db.maintain_inbox()?;
            last_maintenance = tokio::time::Instant::now();
        }
        sleep(Duration::from_secs(2)).await;
    }
}
