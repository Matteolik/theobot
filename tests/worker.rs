mod common;
use std::sync::Arc;
use tempfile::tempdir;
use theobot::{
    config::{Config, Mode},
    db::Db,
    model::{Action, Confirmation},
    worker::Worker,
};

fn enqueue(db: &Db, cfg: &Config, p: &str, action: Action, target: Option<String>) {
    let c = Confirmation::new(action, p, target, 600);
    db.commit_message(1, None, std::slice::from_ref(&c))
        .unwrap();
    db.callback(2, &c.token, &cfg.policies, Mode::Live, 600)
        .unwrap();
}
fn setup(path: &std::path::Path) -> (Worker, Arc<common::Fake>) {
    let cfg = common::config(path, Mode::Live);
    let db = Arc::new(Db::open(&path.join("db")).unwrap());
    let fake = Arc::new(common::Fake::default());
    (
        Worker {
            cfg,
            db,
            engine: fake.clone(),
            telegram_ready: Arc::new(theobot::model::ControlGate::new(true)),
        },
        fake,
    )
}
#[tokio::test]
async fn successful_job_records_prior_image_and_fifo() {
    let d = tempdir().unwrap();
    let (w, f) = setup(d.path());
    enqueue(&w.db, &w.cfg, "homepage", Action::Update, None);
    enqueue(&w.db, &w.cfg, "beszel", Action::Update, None);
    assert!(w.process_one().await.unwrap());
    let current = w.db.current_rollback("homepage").unwrap().unwrap();
    let j = w.db.job(&current).unwrap().unwrap();
    assert_eq!(j.state, "success");
    assert!(j.snapshot.is_some());
    assert!(j.after.is_some());
    assert!(w.process_one().await.unwrap());
    assert!(w.db.current_rollback("beszel").unwrap().is_some());
    assert!(!f.called("restore"));
    assert!(!w.process_one().await.unwrap());
}
#[tokio::test]
async fn unchanged_images_do_not_recreate() {
    let d = tempdir().unwrap();
    let (w, f) = setup(d.path());
    *f.unchanged.lock().unwrap() = true;
    enqueue(&w.db, &w.cfg, "homepage", Action::Update, None);
    w.process_one().await.unwrap();
    assert!(!f.called("apply"));
    assert!(!f.called("restore"));
    assert_eq!(w.db.history(1).unwrap()[0].2, "noop");
}
#[tokio::test]
async fn partial_apply_failure_and_failed_verification_restore() {
    for phase in ["apply", "verify"] {
        let d = tempdir().unwrap();
        let (w, f) = setup(d.path());
        f.fail_at(&[phase]);
        enqueue(&w.db, &w.cfg, "homepage", Action::Update, None);
        w.process_one().await.unwrap();
        assert!(f.called("restore"));
        assert_eq!(w.db.history(1).unwrap()[0].2, "rolled_back");
    }
}
#[tokio::test]
async fn pull_failure_and_low_space_never_recreate() {
    for phase in ["pull", "space", "retain", "baseline", "preflight"] {
        let d = tempdir().unwrap();
        let (w, f) = setup(d.path());
        f.fail_at(&[phase]);
        enqueue(&w.db, &w.cfg, "homepage", Action::Update, None);
        w.process_one().await.unwrap();
        assert!(!f.called("apply"));
        assert!(!f.called("restore"));
        assert_eq!(w.db.history(1).unwrap()[0].2, "failed");
    }
}
#[tokio::test]
async fn failed_recovery_blocks_other_projects_and_restart_retries() {
    let d = tempdir().unwrap();
    let (w, f) = setup(d.path());
    f.fail_at(&["apply", "restore"]);
    enqueue(&w.db, &w.cfg, "homepage", Action::Update, None);
    enqueue(&w.db, &w.cfg, "beszel", Action::Update, None);
    w.process_one().await.unwrap();
    assert!(!w.process_one().await.unwrap());
    assert_eq!(w.db.interrupted().unwrap()[0].state, "recovery_required");
    f.fail_at(&[]);
    w.recover().await.unwrap();
    assert!(w.db.interrupted().unwrap().is_empty());
    assert!(w.process_one().await.unwrap());
}
#[tokio::test]
async fn durable_applying_barrier_recovers_after_restart() {
    let d = tempdir().unwrap();
    let (w, _) = setup(d.path());
    enqueue(&w.db, &w.cfg, "homepage", Action::Update, None);
    let j = w.db.claim().unwrap().unwrap();
    let s = common::snapshot(&j.project, &j.id);
    w.db.save_snapshot(&j.id, &s).unwrap();
    w.db.transition(&j.id, "pulling", &["preparing"]).unwrap();
    w.db.begin_apply(
        &j.id,
        &std::collections::BTreeMap::from([("web".into(), "new".into())]),
    )
    .unwrap();
    drop(w);
    let (w, f) = setup(d.path());
    w.recover().await.unwrap();
    assert!(f.called("restore"));
    assert!(!f.called("pull"));
    assert_eq!(w.db.history(1).unwrap()[0].2, "rolled_back");
}
#[tokio::test]
async fn manual_rollback_bypasses_space_gate_and_consumes_target() {
    let d = tempdir().unwrap();
    let (w, f) = setup(d.path());
    enqueue(&w.db, &w.cfg, "homepage", Action::Update, None);
    w.process_one().await.unwrap();
    let id = w.db.current_rollback("homepage").unwrap().unwrap();
    f.fail_at(&["space"]);
    enqueue(
        &w.db,
        &w.cfg,
        "homepage",
        Action::Rollback,
        Some(id.clone()),
    );
    assert!(w.process_one().await.unwrap());
    assert!(f.called("restore"));
    assert!(w.db.current_rollback("homepage").unwrap().is_none());
    enqueue(&w.db, &w.cfg, "homepage", Action::Rollback, Some(id));
    assert!(!w.process_one().await.unwrap());
}

#[tokio::test]
async fn telegram_outage_suspends_new_updates_but_not_rollback() {
    let d = tempdir().unwrap();
    let (w, f) = setup(d.path());
    enqueue(&w.db, &w.cfg, "homepage", Action::Update, None);
    w.telegram_ready.set_poll(false);
    assert!(!w.process_one().await.unwrap());
    assert!(!f.called("apply"));
    w.telegram_ready.set_poll(true);
    assert!(w.process_one().await.unwrap());
    let target = w.db.current_rollback("homepage").unwrap().unwrap();
    w.telegram_ready.set_poll(false);
    enqueue(&w.db, &w.cfg, "homepage", Action::Rollback, Some(target));
    assert!(w.process_one().await.unwrap());
    assert!(f.called("restore"));
}

#[tokio::test]
async fn new_images_never_start_an_update_by_themselves() {
    let d = tempdir().unwrap();
    let (w, f) = setup(d.path());
    // homepage and beszel were automatic in the Python bot.
    w.db.ingest_event("a", "homepage", "homepage:latest", "digest", 0)
        .unwrap();
    w.db.ingest_event("b", "beszel", "beszel:latest", "digest", 0)
        .unwrap();
    assert_eq!(
        w.db.dispatch_due(&w.cfg.policies, Mode::Live, 600).unwrap(),
        2
    );
    assert!(!w.process_one().await.unwrap());
    assert!(!f.called("pull") && !f.called("apply"));
    for _ in 0..2 {
        let (id, n) = w.db.outbox_next().unwrap().unwrap();
        assert!(n.text.starts_with("🆕"));
        assert_eq!(n.rows[0].len(), 2, "Aggiorna / Ignora");
        w.db.outbox_ack(id).unwrap();
    }
    assert!(w.db.outbox_next().unwrap().is_none());
}

#[test]
fn automatic_policy_cannot_be_configured() {
    std::env::set_var("AUTO", "homepage");
    let err = theobot::config::Config::from_env()
        .err()
        .unwrap()
        .to_string();
    std::env::remove_var("AUTO");
    assert!(err.contains("AUTO is not supported"), "{err}");
}

#[test]
fn both_container_names_are_protected_identities() {
    for name in [
        "Theo-Bot",
        "theo-bot",
        "nas-bot",
        "NAS-BOT",
        "theobot",
        "diun",
        "uptime-kuma",
    ] {
        assert!(theobot::config::protected_identity(name), "{name}");
    }
    assert!(!theobot::config::protected_identity("homepage"));
    assert_eq!(w_policy("theo-bot"), theobot::config::Policy::Protected);
}

fn w_policy(project: &str) -> theobot::config::Policy {
    let d = tempdir().unwrap();
    common::config(d.path(), Mode::Live)
        .policies
        .policy(project)
}

#[test]
fn polling_cannot_override_failed_delivery() {
    let gate = theobot::model::ControlGate::new(true);
    gate.set_delivery(false);
    gate.set_poll(true);
    assert!(!gate.ready());
    gate.set_delivery(true);
    assert!(gate.ready());
    gate.set_poll(false);
    gate.set_delivery(true);
    assert!(!gate.ready());
}

#[test]
fn blocked_message_shows_the_whole_cause() {
    let e = anyhow::anyhow!("socket said no")
        .context("Inspect container")
        .context("Cannot prove TheoBot identity; refusing mutation");
    let m = theobot::worker::blocked_message(&e);
    assert!(m.contains("nessun container toccato"), "{m}");
    assert!(m.contains("Cannot prove TheoBot identity"), "{m}");
    assert!(m.contains("socket said no"), "{m}");
}

#[test]
fn container_id_comes_from_docker_mounts_not_from_the_hostname() {
    use theobot::config::container_id;
    let (a, b) = ("a1".repeat(32), "b2".repeat(32));
    let line = |id: &str, file: &str| {
        format!("812 790 0:45 /@docker/containers/{id}/{file} /etc/{file} rw,relatime - btrfs /dev/sda rw\n")
    };
    let table = format!(
        "790 700 0:60 / / ro,relatime - overlay overlay ro\n{}{}{}",
        line(&a, "resolv.conf"),
        line(&a, "hostname"),
        line(&a, "hosts")
    );
    assert_eq!(container_id(&table), Some(a.clone()));
    // Contradictory, unrelated or malformed entries prove nothing.
    assert_eq!(
        container_id(&(line(&a, "hosts") + &line(&b, "hostname"))),
        None
    );
    assert_eq!(
        container_id(&format!(
            "1 2 0:45 /containers/{a}/x /vol3/x rw - ext4 d rw"
        )),
        None
    );
    assert_eq!(container_id(&line("abc123", "hostname")), None);
    assert_eq!(container_id(""), None);
}
