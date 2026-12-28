//! WA-13: a rebuild that fails, is killed, or races other servers must never
//! leave a partial board.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use wardwell::kanban::events::{self, KanbanEvent};
use wardwell::kanban::store::KanbanStore;

const PROJECTS: [&str; 4] = ["alpha", "bravo", "charlie", "delta"];
const PER_PROJECT: usize = 15;
const FULL: (i64, i64, i64) = (4, 60, 60);

fn vault(dir: &Path) -> PathBuf { dir.join("vault") }
fn db(dir: &Path) -> PathBuf { dir.join("kanban.db") }
fn open(dir: &Path) -> KanbanStore { KanbanStore::open(&db(dir), vault(dir)).unwrap() }

/// Journals for 4 projects of 15 tickets, one note each. No database yet.
fn seed() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for project in PROJECTS {
        let prefix = project[..2].to_uppercase();
        for n in 1..=PER_PROJECT {
            append(dir.path(), project, serde_json::json!({"event": "create", "ticket_id": format!("{prefix}-{n}"),
                "title": format!("{project} {n}"), "project": project, "timestamp": "2026-01-01T00:00:00Z"}));
            append(dir.path(), project, serde_json::json!({"event": "note", "ticket_id": format!("{prefix}-{n}"),
                "text": "a note", "timestamp": "2026-01-01T00:00:00Z"}));
        }
    }
    dir
}

fn append(dir: &Path, project: &str, event: serde_json::Value) {
    let event: KanbanEvent = serde_json::from_value(event).unwrap();
    events::append_event(&vault(dir), "work", project, &event).unwrap();
}

/// (projects, items, notes) as another process would see them.
fn counts(dir: &Path) -> (i64, i64, i64) {
    let count = |table: &str| Connection::open(db(dir)).unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap();
    (count("kanban_projects"), count("kanban_items"), count("kanban_notes"))
}

fn title(dir: &Path, ticket: &str) -> String {
    Connection::open(db(dir)).unwrap()
        .query_row("SELECT title FROM kanban_items WHERE ticket_id=?1", [ticket], |r| r.get(0)).unwrap()
}

fn spawn_child(name: &str, dir: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("WA13_DIR", dir)
        .stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().unwrap()
}

fn child_dir() -> Option<PathBuf> { std::env::var_os("WA13_DIR").map(PathBuf::from) }

#[test]
fn failed_rebuild_keeps_the_previous_board() {
    let dir = seed();
    let store = open(dir.path());
    store.conn().unwrap().execute_batch(
        "CREATE TEMP TRIGGER fail AFTER INSERT ON main.kanban_items WHEN NEW.ticket_id='CH-7'
         BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();

    let err = store.rebuild_from_jsonl().unwrap_err();
    assert!(err.to_string().contains("injected"), "{err}");
    assert_eq!(counts(dir.path()), FULL);
    assert_eq!(store.list(None, None, None, None, None, None, true, None).unwrap().len(), 60);
}

#[test]
fn killed_rebuild_keeps_the_previous_board() {
    let dir = seed();
    let store = open(dir.path());
    let out = spawn_child("child_dies_mid_rebuild", dir.path()).wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("dying mid-rebuild"), "{out:?}");
    assert!(!out.status.success());

    assert_eq!(counts(dir.path()), FULL);
    assert_eq!(store.list(None, None, None, None, None, None, true, None).unwrap().len(), 60);
    store.rebuild_from_jsonl().unwrap();
    assert_eq!(counts(dir.path()), FULL);
}

/// Helper process, does nothing in a normal run.
#[test]
fn child_dies_mid_rebuild() {
    let Some(dir) = child_dir() else { return };
    let store = open(&dir);
    {
        let conn = store.conn().unwrap();
        conn.create_scalar_function("die", 0, rusqlite::functions::FunctionFlags::SQLITE_UTF8,
            |_| -> rusqlite::Result<i64> { eprintln!("dying mid-rebuild"); std::process::abort() }).unwrap();
        conn.execute_batch(
            "CREATE TEMP TRIGGER die AFTER INSERT ON main.kanban_items WHEN NEW.ticket_id='CH-7'
             BEGIN SELECT die(); END;").unwrap();
    }
    store.rebuild_from_jsonl().unwrap();
}

#[test]
fn servers_starting_at_once_all_see_the_full_board() {
    for existing_board in [false, true] {
        let dir = seed();
        if existing_board {
            drop(open(dir.path()));
            append(dir.path(), "alpha", serde_json::json!({"event": "move", "ticket_id": "AL-1", "to": "todo", "timestamp": "2026-01-02T00:00:00Z"}));
        }
        // The move above adds a status note.
        let expected = (FULL.0, FULL.1, FULL.2 + i64::from(existing_board));
        let children: Vec<Child> = (0..12).map(|_| spawn_child("child_opens_the_board", dir.path())).collect();
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(dir.path().join("go"), "").unwrap();
        for child in children {
            let out = child.wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{out:?}");
            assert!(stderr.contains(&format!("saw {expected:?}")), "{stderr}");
            assert!(!stderr.contains("ERROR"), "{stderr}");
        }
        assert_eq!(counts(dir.path()), expected);
    }
}

/// Helper process, does nothing in a normal run.
#[test]
fn child_opens_the_board() {
    let Some(dir) = child_dir() else { return };
    let deadline = Instant::now() + Duration::from_secs(20);
    while !dir.join("go").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let _store = open(&dir);
    eprintln!("saw {:?}", counts(&dir));
}

#[test]
fn unreadable_journal_keeps_its_rows_and_refuses_new_tickets() {
    let dir = seed();
    drop(open(dir.path()));
    let journal = events::jsonl_path(&vault(dir.path()), "work", "bravo");
    let good = std::fs::read(&journal).unwrap();
    append(dir.path(), "alpha", serde_json::json!({"event": "update", "ticket_id": "AL-1", "fields": {"title": "renamed"}, "timestamp": "2026-01-02T00:00:00Z"}));

    // Invalid UTF-8 fails to read for every user, unlike file permissions.
    for broken in [&b"\xff\xfe"[..], b""] {
        std::fs::write(&journal, broken).unwrap();
        let store = open(dir.path());
        assert_eq!(counts(dir.path()), FULL);
        assert_eq!(title(dir.path(), "AL-1"), "renamed", "other projects still refresh");
        if !broken.is_empty() {
            let created = store.create_item("New", "bravo", "work", None, None, None, None, None, None, None, None, None, &HashMap::new());
            assert!(created.is_err(), "would have reused BR-1");
        }
    }

    std::fs::write(&journal, good).unwrap();
    append(dir.path(), "bravo", serde_json::json!({"event": "update", "ticket_id": "BR-1", "fields": {"title": "back"}, "timestamp": "2026-01-03T00:00:00Z"}));
    drop(open(dir.path()));
    assert_eq!(title(dir.path(), "BR-1"), "back");
    assert_eq!(counts(dir.path()), FULL);
}

#[test]
fn missing_vault_keeps_the_board() {
    let dir = seed();
    drop(open(dir.path()));
    std::fs::rename(vault(dir.path()), dir.path().join("elsewhere")).unwrap();
    drop(open(dir.path()));
    assert_eq!(counts(dir.path()), FULL);
}

#[test]
fn open_skips_the_rebuild_only_when_journals_and_rows_are_unchanged() {
    let dir = seed();
    drop(open(dir.path()));
    let raw = Connection::open(db(dir.path())).unwrap();

    raw.execute("UPDATE kanban_items SET title='marker' WHERE ticket_id='AL-1'", []).unwrap();
    drop(open(dir.path()));
    assert_eq!(title(dir.path(), "AL-1"), "marker", "nothing changed, so no rebuild");

    raw.execute("DELETE FROM kanban_items WHERE project='delta'", []).unwrap();
    drop(open(dir.path()));
    assert_eq!(counts(dir.path()), FULL, "a damaged board is repaired");
    assert_eq!(title(dir.path(), "AL-1"), "alpha 1");

    raw.execute("UPDATE kanban_items SET title='marker' WHERE ticket_id='AL-1'", []).unwrap();
    append(dir.path(), "delta", serde_json::json!({"event": "update", "ticket_id": "DE-1", "fields": {"title": "changed"}, "timestamp": "2026-01-02T00:00:00Z"}));
    drop(open(dir.path()));
    assert_eq!(title(dir.path(), "DE-1"), "changed");
    assert_eq!(title(dir.path(), "AL-1"), "alpha 1");
}

#[test]
fn removed_journal_removes_its_rows() {
    let dir = seed();
    drop(open(dir.path()));
    std::fs::remove_dir_all(vault(dir.path()).join("work/delta")).unwrap();
    drop(open(dir.path()));
    assert_eq!(counts(dir.path()), (3, 45, 45));
}

#[test]
fn old_schema_is_replaced_in_place_and_a_locked_database_is_never_deleted() {
    let dir = seed();
    drop(open(dir.path()));
    let other = Connection::open(db(dir.path())).unwrap();
    other.execute_batch("UPDATE kanban_schema_version SET version=7; BEGIN IMMEDIATE;").unwrap();
    assert!(KanbanStore::open(&db(dir.path()), vault(dir.path())).is_err(), "no usable board to fall back to");
    assert_eq!(counts(dir.path()), FULL);

    other.execute_batch("COMMIT;").unwrap();
    drop(open(dir.path()));
    let version: i64 = other.query_row("SELECT version FROM kanban_schema_version", [], |r| r.get(0)).unwrap();
    assert_eq!(version, 8, "the other server's connection sees the new board");
    assert_eq!(counts(dir.path()), FULL);
}

#[test]
fn corrupt_database_is_recreated() {
    let dir = seed();
    std::fs::write(db(dir.path()), "this is not a sqlite database, not even close".repeat(100)).unwrap();
    drop(open(dir.path()));
    assert_eq!(counts(dir.path()), FULL);
}
