//! The audit log is signed, so that later changes are noticed (FR-6.6).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_store::{Database, StoreError};
use rusqlite::Connection;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

fn log_of(entries: i64) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rizy.db");
    let db = Database::open(&path).unwrap();
    for number in 0..entries {
        db.audit("agent", "command", &json!({ "number": number }))
            .unwrap();
    }
    (dir, path)
}

/// Does what someone with the file can do: the triggers do not stop them.
fn tamper(path: &Path, sql: &str) {
    let raw = Connection::open(path).unwrap();
    raw.execute_batch("DROP TRIGGER IF EXISTS audit_stays; DROP TRIGGER IF EXISTS audit_keeps;")
        .unwrap();
    raw.execute_batch(sql).unwrap();
}

#[test]
fn an_untouched_log_is_confirmed() {
    let (_dir, path) = log_of(3);
    let state = Database::open(&path).unwrap().verify_audit().unwrap();
    assert_eq!((state.signed, state.unsigned), (3, 0));
    let (_dir, path) = log_of(0);
    let state = Database::open(&path).unwrap().verify_audit().unwrap();
    assert_eq!((state.signed, state.unsigned), (0, 0));
}

#[test]
fn every_later_change_is_noticed() {
    let copy = "INSERT INTO audit (at_ms, actor, action, detail, signature)
                SELECT at_ms, actor, action, detail, signature FROM audit WHERE id = 2";
    for change in [
        "UPDATE audit SET at_ms = at_ms + 1 WHERE id = 2",
        "UPDATE audit SET actor = 'someone' WHERE id = 2",
        "UPDATE audit SET action = 'comman', detail = 'd' || detail WHERE id = 2",
        "UPDATE audit SET detail = '{\"number\":7}' WHERE id = 4",
        "DELETE FROM audit WHERE id = 1",
        "DELETE FROM audit WHERE id = 2",
        "UPDATE audit SET id = 9 WHERE id = 4",
        "UPDATE audit SET id = 9 WHERE id = 2; UPDATE audit SET id = 2 WHERE id = 3;
         UPDATE audit SET id = 3 WHERE id = 9",
        copy,
        "INSERT INTO audit (at_ms, actor, action, detail) VALUES (1, 'a', 'b', '{}')",
        "UPDATE audit SET signature = NULL WHERE id = 2",
        "UPDATE audit SET signature = NULL",
    ] {
        let (_dir, path) = log_of(4);
        tamper(&path, change);
        let found = Database::open(&path).unwrap().verify_audit();
        let is_noticed = matches!(found, Err(StoreError::AuditChanged { .. }));
        assert!(is_noticed, "{change}: {found:?}");
    }
}

#[test]
fn a_missing_end_is_noticed_now_and_after_more_was_written() {
    for cut in ["DELETE FROM audit WHERE id = 3", "DELETE FROM audit"] {
        let (_dir, path) = log_of(3);
        tamper(&path, cut);
        let db = Database::open(&path).unwrap();
        for writes in 0..2 {
            let found = db.verify_audit();
            let is_noticed = matches!(found, Err(StoreError::AuditChanged { .. }));
            assert!(is_noticed, "{cut}, then {writes} more: {found:?}");
            db.audit("agent", "command", &json!({})).unwrap();
        }
    }
}

/// Someone who also resets the database's counter leaves no trace in the log itself.
#[test]
fn the_newest_signature_shows_whether_the_end_is_missing() {
    let (_dir, path) = log_of(3);
    let before = Database::open(&path).unwrap().verify_audit().unwrap();
    let cut = "DELETE FROM audit WHERE id = 3; UPDATE sqlite_sequence SET seq = 2";
    tamper(&path, cut);
    let after = Database::open(&path).unwrap().verify_audit().unwrap();
    assert_ne!(before.newest, after.newest);
}

#[test]
fn a_signature_by_another_key_does_not_count() {
    let ((one, path), (other, _)) = (log_of(2), log_of(2));
    let key = "audit.key";
    fs::copy(other.path().join(key), one.path().join(key)).unwrap();
    let found = Database::open(&path).unwrap().verify_audit();
    assert!(matches!(found, Err(StoreError::AuditChanged { .. })));
}

/// A new key would make the old entries look forged, or hide that they were.
#[test]
fn a_lost_key_is_never_replaced() {
    let (dir, path) = log_of(2);
    let key = dir.path().join("audit.key");
    fs::remove_file(&key).unwrap();
    let opened = Database::open(&path);
    assert!(matches!(opened, Err(StoreError::AuditKey { .. })));
    assert!(!key.exists());
    fs::write(&key, "{").unwrap();
    let opened = Database::open(&path);
    assert!(matches!(opened, Err(StoreError::AuditKey { .. })));
}

#[cfg(unix)]
#[test]
fn only_the_user_can_read_the_key() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, _) = log_of(0);
    let about = fs::metadata(dir.path().join("audit.key")).unwrap();
    assert_eq!(about.permissions().mode() & 0o777, 0o600);
}

#[test]
fn entries_from_before_are_covered_too() {
    let old = |rows: &str| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rizy.db");
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(include_str!("../src/schema.sql"))
            .unwrap();
        raw.execute_batch(include_str!("../src/trace_index.sql"))
            .unwrap();
        raw.execute_batch(rows).unwrap();
        raw.pragma_update(None, "user_version", 2).unwrap();
        drop(raw);
        let db = Database::open(&path).unwrap();
        (dir, path, db)
    };
    let rows = "INSERT INTO audit (at_ms, actor, action, detail)
                VALUES (1, 'a', 'b', '{}'), (2, 'a', 'c', '{}')";
    let (_dir, path, db) = old(rows);
    db.audit("agent", "command", &json!({})).unwrap();
    db.audit("agent", "command", &json!({})).unwrap();
    let state = db.verify_audit().unwrap();
    assert_eq!((state.signed, state.unsigned), (2, 2));
    drop(db);
    tamper(&path, "UPDATE audit SET action = 'x' WHERE id = 1");
    let found = Database::open(&path).unwrap().verify_audit();
    assert!(matches!(found, Err(StoreError::AuditChanged { .. })));
}

#[test]
fn several_writers_make_one_chain() {
    let (_dir, path) = log_of(0);
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let path = &path;
            // Each has its own connection, as separate processes do.
            scope.spawn(move || {
                let db = Database::open(path).unwrap();
                for number in 0..25 {
                    db.audit("agent", "command", &json!([writer, number]))
                        .unwrap();
                }
            });
        }
    });
    let state = Database::open(&path).unwrap().verify_audit().unwrap();
    assert_eq!((state.signed, state.unsigned), (100, 0));
}
