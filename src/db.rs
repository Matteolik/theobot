use crate::{
    config::{Mode, Policies, Policy},
    model::*,
};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::Notify;

pub type HistoryEntry = (String, String, String, i64, Option<String>);

pub struct Db {
    inner: Mutex<Connection>,
    /// New work for the worker / a new message for the outbox. Only a hint
    /// that shortens the wait: both loops still poll the database.
    pub job_ready: Notify,
    pub message_ready: Notify,
}

/// Signals both loops when a writing method returns, i.e. after its commit.
struct WakeOnDrop<'a>(&'a Db);
impl Drop for WakeOnDrop<'_> {
    fn drop(&mut self) {
        self.0.job_ready.notify_one();
        self.0.message_ready.notify_one();
    }
}

const JOB_COLUMNS: &str = "id,project,kind,source,state,target_id,snapshot,after_images";

fn decode_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    fn json<T: serde::de::DeserializeOwned>(
        row: &rusqlite::Row<'_>,
        idx: usize,
    ) -> rusqlite::Result<Option<T>> {
        let s: Option<String> = row.get(idx)?;
        s.map(|s| {
            serde_json::from_str(&s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    idx,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        })
        .transpose()
    }
    Ok(Job {
        id: row.get(0)?,
        project: row.get(1)?,
        kind: row.get(2)?,
        source: row.get(3)?,
        state: row.get(4)?,
        target_id: row.get(5)?,
        snapshot: json(row, 6)?,
        after: json(row, 7)?,
    })
}

fn notice(tx: &Transaction<'_>, value: &Notice) -> Result<()> {
    tx.execute(
        "INSERT INTO outbox(payload,created_at) VALUES(?1,?2)",
        params![serde_json::to_string(value)?, now()],
    )?;
    Ok(())
}
fn token(tx: &Transaction<'_>, c: &Confirmation) -> Result<()> {
    tx.execute(
        "INSERT INTO confirmations(token,scope,payload,expires) VALUES(?1,?2,?3,?4)",
        params![c.token, c.scope, serde_json::to_string(c)?, c.expires],
    )?;
    Ok(())
}
fn offset(tx: &Transaction<'_>, next: i32) -> Result<()> {
    tx.execute("INSERT INTO meta(key,value) VALUES('telegram_offset',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [next])?;
    tx.execute("INSERT INTO meta(key,value) VALUES('telegram_seen_at',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [now()])?;
    Ok(())
}
fn queue(
    tx: &Transaction<'_>,
    project: &str,
    kind: &str,
    source: &str,
    target: Option<&str>,
    batch: Option<&str>,
) -> Result<bool> {
    let n = tx.execute("INSERT OR IGNORE INTO jobs(id,project,kind,source,state,target_id,created_at,updated_at,batch_id) VALUES(?1,?2,?3,?4,'queued',?5,?6,?6,?7)",
        params![new_id(), project, kind, source, target, now(),batch])?;
    Ok(n == 1)
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let mut c = Connection::open(path).context("Open SQLite database")?;
        c.busy_timeout(Duration::from_secs(3))?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )?;
        let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let migrations = [
            include_str!("../migrations/001_initial.sql"),
            include_str!("../migrations/002_durable_inbox.sql"),
        ];
        ensure!(
            (0..=migrations.len() as i64).contains(&version),
            "Unsupported database version; refusing to downgrade"
        );
        for sql in migrations.iter().skip(version as usize) {
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(sql)?;
            tx.commit()?;
        }
        Ok(Self {
            inner: Mutex::new(c),
            job_ready: Notify::new(),
            message_ready: Notify::new(),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Database mutex poisoned"))
    }
    fn tx<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut c = self.lock()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = f(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn telegram_offset(&self) -> Result<i32> {
        let c = self.lock()?;
        let seen: i64 = c
            .query_row(
                "SELECT value FROM meta WHERE key='telegram_seen_at'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        // Telegram may randomize update IDs after a week without updates.
        if now() - seen > 6 * 86400 {
            return Ok(0);
        }
        Ok(c.query_row(
            "SELECT value FROM meta WHERE key='telegram_offset'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
    }

    pub fn commit_message(
        &self,
        next: i32,
        message: Option<&Notice>,
        tokens: &[Confirmation],
    ) -> Result<()> {
        let _wake = WakeOnDrop(self);
        self.tx(|tx| {
            tx.execute("DELETE FROM confirmations WHERE expires <= ?1", [now()])?;
            for t in tokens {
                token(tx, t)?
            }
            if let Some(message) = message {
                notice(tx, message)?
            }
            offset(tx, next)
        })
    }

    // Consume a capability, record the resulting action, and advance Telegram's
    // checkpoint in the same transaction. A replay cannot enqueue another job.
    pub fn callback(
        &self,
        next: i32,
        capability: &str,
        policies: &Policies,
        mode: Mode,
        ttl: u64,
    ) -> Result<()> {
        let _wake = WakeOnDrop(self);
        self.tx(|tx| {
            let raw: Option<String> = tx
                .query_row(
                    "SELECT payload FROM confirmations WHERE token=?1 AND expires>?2",
                    params![capability, now()],
                    |r| r.get(0),
                )
                .optional()?;
            tx.execute(
                "DELETE FROM confirmations WHERE token=?1 OR expires<=?2",
                params![capability, now()],
            )?;
            let result = if let Some(raw) = raw {
                let c: Confirmation = serde_json::from_str(&raw)?;
                tx.execute("DELETE FROM confirmations WHERE scope=?1", [&c.scope])?;
                let policy = policies.policy(&c.project);
                if c.action == Action::Ignore {
                    Notice::text("Operazione ignorata.")
                } else if mode != Mode::Live {
                    Notice::text("Modalità osservazione: nessuna modifica eseguita.")
                } else if policy == Policy::Protected {
                    Notice::text("Progetto protetto: operazione non consentita.")
                } else {
                    let is_rollback =
                        matches!(c.action, Action::Rollback | Action::ConfirmRollback);
                    let is_final =
                        matches!(c.action, Action::ConfirmUpdate | Action::ConfirmRollback);
                    if is_rollback
                        && tx
                            .query_row(
                                "SELECT job_id FROM current_rollback WHERE project=?1",
                                [&c.project],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()?
                            != c.target_id
                    {
                        Notice::text("Questa versione precedente non è più disponibile.")
                    } else if is_rollback && c.target_id.is_none() {
                        Notice::text("Nessuna versione precedente disponibile.")
                    } else if policy == Policy::Confirm && !is_final {
                        let action = if is_rollback {
                            Action::ConfirmRollback
                        } else {
                            Action::ConfirmUpdate
                        };
                        let yes = Confirmation::new(action, &c.project, c.target_id.clone(), ttl);
                        let no =
                            Confirmation::new(Action::Ignore, &c.project, None, ttl).paired(&yes);
                        token(tx, &yes)?;
                        token(tx, &no)?;
                        Notice {
                            text: format!(
                                "⚠️ Seconda conferma per {}: il servizio è critico. Procedere?",
                                c.project
                            ),
                            rows: vec![vec![yes.button("Conferma"), no.button("Annulla")]],
                        }
                    } else {
                        let kind = if is_rollback { "rollback" } else { "update" };
                        let source = if is_final { "confirmed" } else { "manual" };
                        let ok = queue(tx, &c.project, kind, source, c.target_id.as_deref(), None)?;
                        Notice::text(if ok {
                            format!("⏳ {}: operazione in coda.", c.project)
                        } else {
                            format!("⏳ {}: un'operazione è già in coda o in corso.", c.project)
                        })
                    }
                }
            } else {
                Notice::text("Pulsante scaduto o già usato. Per aggiornare ora usa /aggiorna.")
            };
            notice(tx, &result)?;
            offset(tx, next)
        })
    }

    fn group_event(
        tx: &Transaction<'_>,
        key: &str,
        project: &str,
        image: &str,
        digest: &str,
        window: u64,
    ) -> Result<bool> {
        let t = now();
        let first: Option<i64> = tx.query_row(
            "SELECT MIN(received_at) FROM diun_events WHERE project=?1 AND processed=0",
            [project],
            |r| r.get(0),
        )?;
        let due = (t + window as i64).min(first.unwrap_or(t) + window as i64 * 3);
        let inserted = tx.execute("INSERT OR IGNORE INTO diun_events(event_key,project,image,digest,received_at,due_at) VALUES(?1,?2,?3,?4,?5,?6)",
                params![key, project, image, digest, t, due])? == 1;
        if inserted {
            tx.execute(
                "UPDATE diun_events SET due_at=?2 WHERE project=?1 AND processed=0",
                params![project, due],
            )?;
        }
        Ok(inserted)
    }

    pub fn ingest_event(
        &self,
        key: &str,
        project: &str,
        image: &str,
        digest: &str,
        window: u64,
    ) -> Result<bool> {
        self.tx(|tx| Self::group_event(tx, key, project, image, digest, window))
    }

    // Accept the authenticated event before doing any Docker I/O. Bound the raw
    // inbox without discarding acknowledged, unresolved notifications.
    pub fn accept_diun(&self, key: &str, event: &DiunEvent) -> Result<bool> {
        self.tx(|tx|{
            let duplicate:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM diun_inbox WHERE event_key=?1)",[key],|r|r.get(0))?;
            if duplicate{return Ok(false)}
            let pending:i64=tx.query_row("SELECT COUNT(*) FROM diun_inbox",[],|r|r.get(0))?;
            ensure!(pending<4096,"Diun durable inbox is full");
            tx.execute("INSERT INTO diun_inbox(event_key,payload,received_at,next_attempt) VALUES(?1,?2,?3,?3)",params![key,serde_json::to_string(event)?,now()])?;
            Ok(true)
        })
    }
    pub fn pending_diun(&self, limit: u32) -> Result<Vec<(String, DiunEvent)>> {
        let c = self.lock()?;
        let mut stmt=c.prepare("SELECT event_key,payload FROM diun_inbox WHERE next_attempt<=?1 ORDER BY received_at,rowid LIMIT ?2")?;
        let rows = stmt.query_map(params![now(), limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut events = Vec::new();
        for row in rows {
            let (key, payload) = row?;
            events.push((key, serde_json::from_str(&payload)?));
        }
        Ok(events)
    }
    pub fn defer_diun(&self, key: &str) -> Result<()> {
        self.lock()?.execute(
            "UPDATE diun_inbox SET next_attempt=?2 WHERE event_key=?1",
            params![key, now() + 15],
        )?;
        Ok(())
    }
    pub fn resolve_diun(
        &self,
        raw_key: &str,
        key: &str,
        project: &str,
        event: &DiunEvent,
        window: u64,
    ) -> Result<()> {
        self.tx(|tx| {
            let present: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM diun_inbox WHERE event_key=?1)",
                [raw_key],
                |r| r.get(0),
            )?;
            if present {
                Self::group_event(tx, key, project, &event.image, &event.digest, window)?;
                tx.execute("DELETE FROM diun_inbox WHERE event_key=?1", [raw_key])?;
            }
            Ok(())
        })
    }
    pub fn maintain_inbox(&self) -> Result<()> {
        self.tx(|tx| {
            tx.execute("DELETE FROM confirmations WHERE expires<=?1", [now()])?;
            // Only processed Diun dedupe records expire; pending jobs/events and
            // operation history are never discarded.
            tx.execute(
                "DELETE FROM diun_events WHERE processed=1 AND received_at<?1",
                [now() - 90 * 86400],
            )?;
            Ok(())
        })
    }

    // Each group is dispatched transactionally: a crash never loses an event
    // between removing it from the inbox and creating a job/notification.
    pub fn dispatch_due(&self, policies: &Policies, mode: Mode, ttl: u64) -> Result<usize> {
        let _wake = WakeOnDrop(self);
        self.tx(|tx| {
            let mut groups = BTreeMap::<String, Vec<String>>::new();
            {
                let mut stmt = tx.prepare("SELECT project,image FROM diun_events WHERE processed=0 AND due_at<=?1 ORDER BY project,image")?;
                let rows = stmt.query_map([now()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                for row in rows {
                    let (p, i) = row?;
                    groups.entry(p).or_default().push(i);
                }
            }
            for (p, mut images) in groups.clone() {
                images.sort();
                images.dedup();
                let images = images.iter().take(15).map(|s| format!("• {s}")).collect::<Vec<_>>().join("\n");
                let title = if p == "__unknown__" { "progetto non identificato" } else { &p };
                let policy = policies.policy(&p);
                // No automatic updates: every new image becomes a message; an
                // update starts only from the owner's button.
                {
                    let mut msg = Notice::text(format!("🆕 Nuove immagini per {title}:\n{images}"));
                    if mode == Mode::Observe {
                        msg.text.push_str("\n\nModalità osservazione: nessuna modifica.");
                    } else if policy == Policy::Protected {
                        msg.text.push_str("\n\nAggiornamento manuale fuori da TheoBot.");
                    } else {
                        let yes = Confirmation::new(Action::Update, &p, None, ttl);
                        let no = Confirmation::new(Action::Ignore, &p, None, ttl).paired(&yes);
                        token(tx, &yes)?;
                        token(tx, &no)?;
                        msg.rows.push(vec![yes.button("Aggiorna"), no.button("Ignora")]);
                    }
                    notice(tx, &msg)?;
                }
                tx.execute("UPDATE diun_events SET processed=1 WHERE project=?1 AND processed=0 AND due_at<=?2", params![p, now()])?;
            }
            Ok(groups.len())
        })
    }

    pub fn outbox_cursor(&self) -> Result<Option<(i64, Notice, usize)>> {
        let c = self.lock()?;
        let row: Option<(i64, String, i64)> = c
            .query_row(
                "SELECT id,payload,next_chunk FROM outbox ORDER BY id LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        row.map(|(id, payload, chunk)| {
            Ok((id, serde_json::from_str(&payload)?, usize::try_from(chunk)?))
        })
        .transpose()
    }
    pub fn outbox_next(&self) -> Result<Option<(i64, Notice)>> {
        Ok(self.outbox_cursor()?.map(|(id, notice, _)| (id, notice)))
    }
    pub fn advance_outbox(&self, id: i64, chunk: usize, last: bool) -> Result<()> {
        let chunk = i64::try_from(chunk)?;
        let c = self.lock()?;
        let changed = if last {
            c.execute(
                "DELETE FROM outbox WHERE id=?1 AND next_chunk=?2",
                params![id, chunk],
            )?
        } else {
            c.execute(
                "UPDATE outbox SET next_chunk=next_chunk+1 WHERE id=?1 AND next_chunk=?2",
                params![id, chunk],
            )?
        };
        ensure!(changed == 1, "Outbox checkpoint changed");
        Ok(())
    }
    pub fn outbox_ack(&self, id: i64) -> Result<()> {
        self.lock()?
            .execute("DELETE FROM outbox WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn job(&self, id: &str) -> Result<Option<Job>> {
        let c = self.lock()?;
        Ok(c.query_row(
            &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id=?1"),
            [id],
            decode_job,
        )
        .optional()?)
    }

    pub fn claim(&self) -> Result<Option<Job>> {
        self.claim_for(true)
    }
    pub fn claim_for(&self, telegram_ready: bool) -> Result<Option<Job>> {
        self.tx(|tx| {
            let blocked: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM jobs WHERE state IN ('preparing','pulling','applying','verifying','rolling_back','recovery_required'))", [], |r| r.get(0))?;
            if blocked { return Ok(None) }
            let job = tx.query_row(&format!("SELECT {JOB_COLUMNS} FROM jobs WHERE state='queued' AND (?1 OR kind='rollback') ORDER BY created_at,rowid LIMIT 1"), [telegram_ready], decode_job).optional()?;
            if let Some(mut j) = job {
                tx.execute("UPDATE jobs SET state='preparing',updated_at=?2 WHERE id=?1 AND state='queued'", params![j.id,now()])?;
                j.state = "preparing".into();
                Ok(Some(j))
            } else { Ok(None) }
        })
    }
    pub fn interrupted(&self) -> Result<Vec<Job>> {
        let c = self.lock()?;
        let mut stmt = c.prepare(&format!("SELECT {JOB_COLUMNS} FROM jobs WHERE state IN ('preparing','pulling','applying','verifying','rolling_back','recovery_required') ORDER BY created_at,rowid"))?;
        let rows = stmt.query_map([], decode_job)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    pub fn save_snapshot(&self, id: &str, snapshot: &Snapshot) -> Result<()> {
        let n = self.lock()?.execute("UPDATE jobs SET snapshot=?2,updated_at=?3 WHERE id=?1 AND state='preparing' AND snapshot IS NULL AND project=?4", params![id,serde_json::to_string(snapshot)?,now(),snapshot.spec.project])?;
        if n != 1 {
            bail!("Cannot persist snapshot in current state")
        }
        Ok(())
    }
    pub fn transition(&self, id: &str, to: &str, allowed: &[&str]) -> Result<()> {
        self.tx(|tx| {
            let job = tx.query_row(
                &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id=?1"),
                [id],
                decode_job,
            )?;
            let valid = match (job.state.as_str(), to, job.kind.as_str()) {
                ("preparing", "pulling", "update") | ("preparing", "rolling_back", "rollback") => {
                    job.snapshot.is_some()
                }
                ("applying", "verifying", "update") => {
                    job.snapshot.is_some() && job.after.is_some()
                }
                (
                    "applying" | "verifying" | "rolling_back" | "recovery_required",
                    "rolling_back",
                    _,
                ) => job.snapshot.is_some(),
                _ => false,
            };
            ensure!(
                valid && allowed.contains(&job.state.as_str()),
                "Invalid job transition {} -> {to}",
                job.state
            );
            tx.execute(
                "UPDATE jobs SET state=?2,updated_at=?3 WHERE id=?1",
                params![id, to, now()],
            )?;
            Ok(())
        })
    }
    // Durable write-ahead barrier before compose up.
    pub fn begin_apply(&self, id: &str, images: &Images) -> Result<()> {
        self.tx(|tx| {
            let job = tx.query_row(
                &format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id=?1"),
                [id],
                decode_job,
            )?;
            let snapshot = job.snapshot.context("Missing write-ahead snapshot")?;
            ensure!(
                job.kind == "update"
                    && job.state == "pulling"
                    && images.keys().eq(snapshot.active.keys())
                    && *images != snapshot.old_images(),
                "Invalid applying barrier"
            );
            tx.execute(
                "UPDATE jobs SET state='applying',after_images=?2,updated_at=?3 WHERE id=?1",
                params![id, serde_json::to_string(images)?, now()],
            )?;
            Ok(())
        })
    }
    pub fn current_rollback(&self, project: &str) -> Result<Option<String>> {
        Ok(self
            .lock()?
            .query_row(
                "SELECT job_id FROM current_rollback WHERE project=?1",
                [project],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn finish(&self, job: &Job, state: &str, detail: &str, ttl: u64) -> Result<()> {
        let _wake = WakeOnDrop(self);
        self.tx(|tx| {
            let saved=tx.query_row(&format!("SELECT {JOB_COLUMNS} FROM jobs WHERE id=?1"),[&job.id],decode_job)?;
            let valid=match (saved.state.as_str(),state,saved.kind.as_str()) {
                ("verifying","success","update")=>saved.snapshot.is_some() && saved.after.is_some(),
                ("pulling","noop","update")=>saved.snapshot.is_some(),
                ("preparing"|"pulling","failed",_)=>true,
                ("rolling_back","rolled_back",_)=>saved.snapshot.is_some(),
                ("applying"|"verifying"|"rolling_back"|"recovery_required","recovery_required",_)=>true,
                _=>false,
            };
            ensure!(valid,"Invalid terminal job transition {} -> {state}",saved.state);
            tx.execute("UPDATE jobs SET state=?2,detail=?3,updated_at=?4 WHERE id=?1",params![saved.id,state,detail,now()])?;
            if state=="success" && saved.kind=="update" {
                tx.execute("INSERT INTO current_rollback(project,job_id) VALUES(?1,?2) ON CONFLICT(project) DO UPDATE SET job_id=excluded.job_id",params![saved.project,saved.id])?;
            } else if state=="rolled_back" && saved.kind=="rollback" {
                tx.execute("DELETE FROM current_rollback WHERE project=?1 AND job_id=?2",params![saved.project,saved.target_id])?;
            }
            {
                let mut msg=Notice::text(format!("{}: {detail}",saved.project));
                if state=="success" && saved.kind=="update" {
                    let t=Confirmation::new(Action::Rollback,&saved.project,Some(saved.id.clone()),ttl);
                    token(tx,&t)?;
                    msg.rows.push(vec![t.button("⏪ Torna indietro")]);
                }
                notice(tx,&msg)?;
            }
            Ok(())
        })
    }

    pub fn history(&self, limit: u32) -> Result<Vec<HistoryEntry>> {
        let c = self.lock()?;
        let mut stmt = c.prepare("SELECT project,kind,state,updated_at,detail FROM jobs ORDER BY updated_at DESC,rowid DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn available_rollbacks(&self) -> Result<Vec<(String, String)>> {
        let c = self.lock()?;
        let mut stmt = c.prepare("SELECT project,job_id FROM current_rollback ORDER BY project")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    pub fn retired_pins(&self) -> Result<Vec<ServiceSnapshot>> {
        let c = self.lock()?;
        let mut stmt = c.prepare("SELECT snapshot FROM jobs WHERE kind='update' AND snapshot IS NOT NULL AND state IN ('success','noop','rolled_back','failed') AND id NOT IN (SELECT job_id FROM current_rollback) AND id NOT IN (SELECT target_id FROM jobs WHERE target_id IS NOT NULL AND state IN ('queued','preparing','pulling','applying','verifying','rolling_back','recovery_required'))")?;
        let snapshots = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut pins = Vec::new();
        for row in snapshots {
            let snapshot: Snapshot = serde_json::from_str(&row?)?;
            for pin in snapshot.active.into_values() {
                let cleaned: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM cleaned_pins WHERE tag=?1)",
                    [&pin.pin],
                    |r| r.get(0),
                )?;
                if !cleaned {
                    pins.push(pin)
                }
            }
        }
        Ok(pins)
    }
    pub fn mark_cleaned(&self, tag: &str) -> Result<()> {
        self.lock()?
            .execute("INSERT OR IGNORE INTO cleaned_pins(tag) VALUES(?1)", [tag])?;
        Ok(())
    }
}
