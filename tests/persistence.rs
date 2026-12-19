mod common;
use tempfile::tempdir;
use theobot::{
    config::{Mode, Policies, Policy},
    db::Db,
    model::{now, Action, Confirmation, Notice},
};

#[test]
fn mandatory_policies_override_user_lists() {
    let p = Policies::from_lists("homepage", "homepage").unwrap();
    assert_eq!(p.policy("uptime-kuma"), Policy::Protected);
    assert_eq!(p.policy("diun"), Policy::Protected);
    assert_eq!(p.policy("theo-bot"), Policy::Protected);
    assert_eq!(p.policy("nas-bot"), Policy::Protected);
    assert_eq!(p.policy("adguard"), Policy::Confirm);
    assert_eq!(p.policy("tailscale"), Policy::Confirm);
    assert_eq!(p.policy("homepage"), Policy::Protected);
    assert_eq!(p.policy("unknown"), Policy::Manual);
    assert_eq!(p.policy("../bad"), Policy::Protected);
}
#[test]
fn critical_confirmation_is_two_stage_single_use_and_persistent() {
    let d = tempdir().unwrap();
    let cfg = common::config(d.path(), Mode::Live);
    let path = d.path().join("test.db");
    let db = Db::open(&path).unwrap();
    let first = Confirmation::new(Action::Update, "adguard", None, 600);
    db.commit_message(1, None, std::slice::from_ref(&first))
        .unwrap();
    db.callback(2, &first.token, &cfg.policies, Mode::Live, 600)
        .unwrap();
    assert!(db.claim().unwrap().is_none());
    let (id, notice) = db.outbox_next().unwrap().unwrap();
    db.outbox_ack(id).unwrap();
    let yes = notice.rows[0][0].data.clone();
    let no = notice.rows[0][1].data.clone();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.telegram_offset().unwrap(), 2);
    db.callback(3, &yes, &cfg.policies, Mode::Live, 600)
        .unwrap();
    db.callback(4, &yes, &cfg.policies, Mode::Live, 600)
        .unwrap();
    db.callback(5, &no, &cfg.policies, Mode::Live, 600).unwrap();
    let j = db.claim().unwrap().unwrap();
    assert_eq!(j.source, "confirmed");
    assert_eq!(j.project, "adguard");
    assert_eq!(db.history(20).unwrap().len(), 1);
    assert_eq!(db.telegram_offset().unwrap(), 5);
}
#[test]
fn cancellation_invalidates_paired_confirm_and_expiration_is_enforced() {
    let d = tempdir().unwrap();
    let cfg = common::config(d.path(), Mode::Live);
    let db = Db::open(&d.path().join("db")).unwrap();
    let yes = Confirmation::new(Action::Update, "homepage", None, 600);
    let no = Confirmation::new(Action::Ignore, "homepage", None, 600).paired(&yes);
    let mut stale = Confirmation::new(Action::Update, "homepage", None, 600);
    stale.expires = now() - 1;
    db.commit_message(1, None, &[yes.clone(), no.clone(), stale.clone()])
        .unwrap();
    for (i, t) in [&no, &yes, &stale].iter().enumerate() {
        db.callback(2 + i as i32, &t.token, &cfg.policies, Mode::Live, 600)
            .unwrap()
    }
    assert!(db.claim().unwrap().is_none());
}
#[test]
fn protected_and_observe_callbacks_never_queue() {
    let d = tempdir().unwrap();
    let cfg = common::config(d.path(), Mode::Live);
    let db = Db::open(&d.path().join("db")).unwrap();
    let x = Confirmation::new(Action::Update, "uptime-kuma", None, 600);
    let y = Confirmation::new(Action::Update, "homepage", None, 600);
    db.commit_message(1, None, &[x.clone(), y.clone()]).unwrap();
    db.callback(2, &x.token, &cfg.policies, Mode::Live, 600)
        .unwrap();
    db.callback(3, &y.token, &cfg.policies, Mode::Observe, 600)
        .unwrap();
    assert!(db.claim().unwrap().is_none());
}
#[test]
fn diun_groups_dedupe_and_outbox_survive_restart() {
    let d = tempdir().unwrap();
    let cfg = common::config(d.path(), Mode::Live);
    let path = d.path().join("db");
    let db = Db::open(&path).unwrap();
    assert!(db.ingest_event("1", "homepage", "a", "digest", 0).unwrap());
    assert!(!db.ingest_event("1", "homepage", "a", "digest", 0).unwrap());
    assert!(db.ingest_event("2", "homepage", "b", "digest", 0).unwrap());
    assert!(db
        .ingest_event("3", "uptime-kuma", "c", "digest", 0)
        .unwrap());
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.dispatch_due(&cfg.policies, Mode::Live, 600).unwrap(), 2);
    assert_eq!(db.dispatch_due(&cfg.policies, Mode::Live, 600).unwrap(), 0);
    // Never an automatic job: one message per project, buttons only where allowed.
    assert!(db.claim().unwrap().is_none());
    assert!(db.history(10).unwrap().is_empty());
    let (id, first) = db.outbox_next().unwrap().unwrap();
    assert!(first.text.contains("homepage") && first.rows.len() == 1);
    db.outbox_ack(id).unwrap();
    let (_, second) = db.outbox_next().unwrap().unwrap();
    assert!(second.text.contains("fuori da TheoBot") && second.rows.is_empty());
}
#[test]
fn message_checkpoint_and_outbox_are_atomic_and_utf16_split_is_safe() {
    let d = tempdir().unwrap();
    let path = d.path().join("db");
    let db = Db::open(&path).unwrap();
    db.commit_message(123, Some(&Notice::text("hello")), &[])
        .unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.telegram_offset().unwrap(), 123);
    let (id, msg) = db.outbox_next().unwrap().unwrap();
    assert_eq!(msg.text, "hello");
    db.outbox_ack(id).unwrap();
    assert!(db.outbox_next().unwrap().is_none());
    let text = "a😀b😀";
    let parts = theobot::telegram::split_message(text, 3);
    assert_eq!(parts.concat(), text);
    assert!(parts.iter().all(|s| s.encode_utf16().count() <= 3));
}

#[test]
fn migration_preserves_existing_v1_queue_and_notice() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(include_str!("../migrations/001_initial.sql"))
        .unwrap();
    old.execute("INSERT INTO jobs(id,project,kind,source,state,created_at,updated_at) VALUES('legacy','homepage','update','manual','queued',1,1)",[]).unwrap();
    old.execute(
        "INSERT INTO outbox(payload,created_at) VALUES(?1,1)",
        [serde_json::to_string(&Notice::text("legacy message")).unwrap()],
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.claim().unwrap().unwrap().id, "legacy");
    let (_, msg, chunk) = db.outbox_cursor().unwrap().unwrap();
    assert_eq!(msg.text, "legacy message");
    assert_eq!(chunk, 0);
    let c = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[test]
fn delivered_chunk_checkpoint_survives_restart() {
    let d = tempdir().unwrap();
    let path = d.path().join("db");
    let db = Db::open(&path).unwrap();
    db.commit_message(5, Some(&Notice::text("a".repeat(7001))), &[])
        .unwrap();
    let (id, _, chunk) = db.outbox_cursor().unwrap().unwrap();
    assert_eq!(chunk, 0);
    db.advance_outbox(id, 0, false).unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    let (_, _, chunk) = db.outbox_cursor().unwrap().unwrap();
    assert_eq!(chunk, 1);
    assert!(db.advance_outbox(id, 0, false).is_err());
    db.advance_outbox(id, 1, false).unwrap();
    db.advance_outbox(id, 2, true).unwrap();
    assert!(db.outbox_next().unwrap().is_none());
}

#[test]
fn illegal_job_transitions_fail_closed() {
    let d = tempdir().unwrap();
    let cfg = common::config(d.path(), Mode::Live);
    let db = Db::open(&d.path().join("db")).unwrap();
    let c = Confirmation::new(Action::Update, "homepage", None, 600);
    db.commit_message(1, None, std::slice::from_ref(&c))
        .unwrap();
    db.callback(2, &c.token, &cfg.policies, Mode::Live, 600)
        .unwrap();
    let job = db.claim().unwrap().unwrap();
    assert!(db.transition(&job.id, "pulling", &["preparing"]).is_err());
    assert!(db.finish(&job, "success", "invalid", 600).is_err());
    assert!(db
        .begin_apply(&job.id, &std::collections::BTreeMap::new())
        .is_err());
    assert_eq!(db.job(&job.id).unwrap().unwrap().state, "preparing");
}

#[test]
fn diun_notice_buttons_outlive_the_short_confirmation_window() {
    // A 06:00 Diun alert must still be actionable hours later (field report:
    // the button pressed at 08:01 had expired after 10 minutes).
    let d = tempdir().unwrap();
    let cfg = common::config(d.path(), Mode::Live);
    let path = d.path().join("db");
    let db = Db::open(&path).unwrap();
    assert!(db.ingest_event("1", "homepage", "a", "digest", 0).unwrap());
    let week = 7 * 86400;
    assert_eq!(db.dispatch_due(&cfg.policies, Mode::Live, week).unwrap(), 1);
    let c = rusqlite::Connection::open(&path).unwrap();
    let (n, min_left): (i64, i64) = c
        .query_row(
            "SELECT COUNT(*), MIN(expires) - CAST(strftime('%s','now') AS INTEGER) FROM confirmations",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(n, 2);
    assert!(min_left > 6 * 86400, "{min_left}");
}
