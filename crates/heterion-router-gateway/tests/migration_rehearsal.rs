//! Explicit-only rehearsal of gateway migrations against a copy of a live DB.
//! Never touches the default data dir: requires `HETERION_REHEARSAL_DB` and
//! performs write checks inside a transaction that is always rolled back.

use std::path::PathBuf;

use heterion_router_db::Db;

#[test]
#[ignore = "explicit rehearsal on a backup copy (set HETERION_REHEARSAL_DB)"]
fn live_copy_migrates_and_accepts_legacy_inserts() {
    let path =
        PathBuf::from(std::env::var("HETERION_REHEARSAL_DB").expect("HETERION_REHEARSAL_DB"));
    let db = Db::open(&path).expect("open rehearsal copy");
    let (before_logs, before_conns): (i64, i64) = {
        let conn = db.connection();
        (
            conn.query_row("SELECT count(*) FROM call_logs", [], |r| r.get(0))
                .unwrap(),
            conn.query_row("SELECT count(*) FROM provider_connections", [], |r| {
                r.get(0)
            })
            .unwrap(),
        )
    };
    let applied_first = db.migrate().expect("first migrate");
    let applied_second = db.migrate().expect("second migrate (idempotent)");
    assert!(
        applied_second.is_empty(),
        "second run must apply nothing: {applied_second:?}"
    );
    let conn = db.connection();
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let has_request_id: bool = {
        let mut stmt = conn.prepare("PRAGMA table_info(call_logs)").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .map(|c| c.unwrap())
            .any(|name| name == "request_id")
    };
    assert!(
        has_request_id,
        "call_logs.request_id must exist after migrate"
    );
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let rehearsal = (|| -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO call_logs (id, timestamp, status, provider, model) VALUES ('rehearsal-1', datetime('now'), 200, 'rehearsal', 'rehearsal')",
            [],
        )?;
        // Legacy routing_decisions (INTEGER PK) assigns its own id when NULL is bound.
        conn.execute(
            "INSERT INTO routing_decisions(id, request_id, task_type, provider_selected, model_selected, source) VALUES (NULL, 'rehearsal-req', 'edit', 'rehearsal', 'rehearsal', 'auto')",
            [],
        )?;
        Ok(())
    })();
    conn.execute_batch("ROLLBACK").unwrap();
    rehearsal.expect("legacy inserts inside transaction");
    let (after_logs, after_conns): (i64, i64) = (
        conn.query_row("SELECT count(*) FROM call_logs", [], |r| r.get(0))
            .unwrap(),
        conn.query_row("SELECT count(*) FROM provider_connections", [], |r| {
            r.get(0)
        })
        .unwrap(),
    );
    assert_eq!((before_logs, before_conns), (after_logs, after_conns));
    println!(
        "rehearsal ok: first run applied {} migration(s); counts unchanged",
        applied_first.len()
    );
}
