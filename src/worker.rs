use crate::{
    config::{Config, Mode},
    db::Db,
    docker::Engine,
    model::*,
};
use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::time::{timeout, Duration};
use tracing::{error, info, warn};

pub struct Worker {
    pub db: Arc<Db>,
    pub engine: Arc<dyn Engine>,
    pub cfg: Arc<Config>,
    pub telegram_ready: Arc<ControlGate>,
}

impl Worker {
    fn ttl(&self) -> u64 {
        self.cfg.confirm_ttl.as_secs()
    }

    async fn restore_job(&self, job: &Job) -> Result<()> {
        // Snapshot and state are reloaded from disk, including after a panic/restart.
        let job = self.db.job(&job.id)?.context("Missing recovery job")?;
        let snapshot = match job.snapshot.as_ref() {
            Some(s) => s,
            None => {
                self.db.finish(
                    &job,
                    "recovery_required",
                    "🛑 Ripristino bloccato: snapshot mancante. Coda sospesa.",
                    self.ttl(),
                )?;
                return Ok(());
            }
        };
        self.db.transition(
            &job.id,
            "rolling_back",
            &["applying", "verifying", "rolling_back", "recovery_required"],
        )?;
        match self.engine.restore(snapshot, &job.id).await {
            Ok(()) => self.db.finish(
                &job,
                "rolled_back",
                "⏪ Versione precedente ripristinata e stabile.",
                self.ttl(),
            )?,
            Err(e) => {
                warn!(job=%job.id, project=%job.project, error=%format!("{e:#}"),"Recovery requires intervention");
                self.db.finish(&job,"recovery_required","🛑 Ripristino non verificato. Coda sospesa: controlla UGOS e i log, poi riavvia TheoBot per ritentare.",self.ttl())?;
            }
        }
        Ok(())
    }

    pub async fn recover(&self) -> Result<()> {
        if self.cfg.mode != Mode::Live {
            return Ok(());
        }
        for job in self.db.interrupted()? {
            match job.state.as_str() {
                "preparing" | "pulling" => {
                    // Pulls can change local tags, but no running container could
                    // have been recreated before the durable applying barrier.
                    self.db.finish(&job,"failed","⚠️ Operazione interrotta prima della ricreazione. Nessun container ricreato da TheoBot.",self.ttl())?;
                }
                "applying" | "verifying" | "rolling_back" | "recovery_required" => {
                    self.restore_job(&job).await?
                }
                _ => {}
            }
            if self
                .db
                .job(&job.id)?
                .is_some_and(|j| j.state == "recovery_required")
            {
                break;
            }
        }
        self.cleanup().await;
        Ok(())
    }

    pub async fn process_one(&self) -> Result<bool> {
        if self.cfg.mode != Mode::Live {
            return Ok(false);
        }
        let Some(job) = self.db.claim_for(self.telegram_ready.ready())? else {
            return Ok(false);
        };
        info!(job=%job.id,project=%job.project,kind=%job.kind,"Job started");
        let result = if job.kind == "update" {
            self.update(&job).await
        } else {
            self.manual_rollback(&job).await
        };
        if let Err(e) = result {
            warn!(job=%job.id,project=%job.project,error=%format!("{e:#}"),"Job failed");
            let saved = self.db.job(&job.id)?.context("Job disappeared")?;
            match saved.state.as_str() {
                "applying" | "verifying" | "rolling_back" | "recovery_required" => {
                    self.restore_job(&saved).await?
                }
                "preparing" | "pulling" => {
                    self.db
                        .finish(&saved, "failed", &blocked_message(&e), self.ttl())?
                }
                _ => return Err(e),
            }
        }
        self.cleanup().await;
        Ok(true)
    }

    async fn update(&self, job: &Job) -> Result<()> {
        self.engine.authorize(&job.project, &job.source).await?;
        self.engine.space_check().await?;
        let snapshot = self.engine.snapshot(&job.project, &job.id).await?;
        // A healthy baseline is essential; do not retain an already unstable release
        // as a known-good rollback candidate.
        self.engine
            .verify(&snapshot, &snapshot.old_images())
            .await?;
        self.db.save_snapshot(&job.id, &snapshot)?;
        self.engine.authorize(&job.project, &job.source).await?;
        self.engine.retain(&snapshot).await?;
        self.db.transition(&job.id, "pulling", &["preparing"])?;
        self.engine.space_check().await?;
        let expected = self.engine.pull(&snapshot).await?;
        if expected == snapshot.old_images() {
            return self.db.finish(
                job,
                "noop",
                "✅ Già aggiornato: nessun container ricreato.",
                self.ttl(),
            );
        }
        self.engine.space_check().await?;
        self.engine.authorize(&job.project, &job.source).await?;
        self.engine.preflight_apply(&snapshot, &expected).await?;
        self.db.begin_apply(&job.id, &expected)?;
        self.engine.apply(&snapshot, &expected).await?;
        self.db.transition(&job.id, "verifying", &["applying"])?;
        self.engine.verify(&snapshot, &expected).await?;
        self.db.finish(
            job,
            "success",
            "✅ Aggiornato e stabile. Versione precedente conservata.",
            self.ttl(),
        )
    }

    async fn manual_rollback(&self, job: &Job) -> Result<()> {
        self.engine.authorize(&job.project, &job.source).await?;
        let target = job.target_id.as_ref().context("Missing rollback target")?;
        anyhow::ensure!(
            self.db.current_rollback(&job.project)?.as_ref() == Some(target),
            "Rollback target is stale"
        );
        let previous = self
            .db
            .job(target)?
            .context("Missing rollback predecessor")?;
        anyhow::ensure!(
            previous.project == job.project && previous.state == "success",
            "Invalid rollback predecessor"
        );
        let snapshot = previous.snapshot.context("Missing predecessor snapshot")?;
        let expected = previous.after.context("Missing predecessor image set")?;
        self.engine
            .validate_manual_rollback(&snapshot, &expected)
            .await?;
        self.db.save_snapshot(&job.id, &snapshot)?;
        // Low disk space does not prohibit restoration. The snapshot references
        // retained local images, and Compose is instructed never to pull/build.
        self.db
            .transition(&job.id, "rolling_back", &["preparing"])?;
        self.restore_job(job).await
    }

    async fn cleanup(&self) {
        if self.cfg.mode != Mode::Live {
            return;
        }
        match self.db.interrupted() {
            Ok(jobs) if jobs.is_empty() => {}
            _ => return, // No cleanup while recovery requires attention.
        }
        let pins = match self.db.retired_pins() {
            Ok(pins) => pins,
            Err(e) => {
                warn!(error=%format!("{e:#}"),"Cannot list retired pins");
                return;
            }
        };
        // A failed cleanup is non-fatal; only our exact private tags are candidates.
        for pin in pins {
            match self.engine.remove_pin(&pin).await {
                Ok(true) => {
                    if let Err(e) = self.db.mark_cleaned(&pin.pin) {
                        warn!(error=%format!("{e:#}"),"Cannot checkpoint cleanup");
                    }
                }
                Ok(false) => {}
                Err(e) => warn!(error=%format!("{e:#}"),"Private tag cleanup deferred"),
            }
        }
    }

    pub async fn run(self) -> Result<()> {
        self.recover().await?;
        loop {
            match self.process_one().await {
                Ok(true) => {}
                Ok(false) => {
                    let _ = timeout(Duration::from_secs(2), self.db.job_ready.notified()).await;
                }
                // A failed persistence operation is not safe to ignore. Main will
                // terminate; Docker restarts the container and recovery runs first.
                Err(e) => {
                    error!(error=%format!("{e:#}"),"Worker persistence failure");
                    return Err(e);
                }
            }
        }
    }
}

/// Telegram text for a job stopped before any container was touched: the
/// full error chain, shortened, so the owner sees the cause without the log.
pub fn blocked_message(e: &anyhow::Error) -> String {
    let reason: String = format!("{e:#}").chars().take(300).collect();
    format!("❌ Operazione bloccata prima della ricreazione: nessun container toccato.\nMotivo: {reason}")
}
