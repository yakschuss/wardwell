//! Rebuilds the SQLite board from the JSONL journals.
//!
//! Many `wardwell serve` processes share one database, so the whole rebuild is
//! a single IMMEDIATE transaction: other processes read the previous board
//! until the commit, a failure or kill rolls back to it, and two rebuilds
//! cannot interleave.

use crate::kanban::events::{self, JournalScan};
use crate::kanban::store::{KanbanError, upsert_project};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;

pub(super) const SCHEMA_VERSION: i64 = 8;

const DROP_TABLES: &str = "
    DROP TABLE IF EXISTS kanban_attachments;
    DROP TABLE IF EXISTS kanban_notes;
    DROP TABLE IF EXISTS kanban_items;
    DROP TABLE IF EXISTS kanban_projects;";

const CREATE_TABLES: &str = "
    CREATE TABLE IF NOT EXISTS kanban_projects (
        project     TEXT PRIMARY KEY,
        prefix      TEXT UNIQUE NOT NULL,
        domain      TEXT NOT NULL,
        next_id     INTEGER NOT NULL DEFAULT 1
    );
    CREATE TABLE IF NOT EXISTS kanban_items (
        ticket_id    TEXT PRIMARY KEY,
        project      TEXT NOT NULL,
        title        TEXT NOT NULL,
        description  TEXT,
        status       TEXT NOT NULL DEFAULT 'backlog',
        priority     TEXT NOT NULL DEFAULT 'medium',
        assignee     TEXT,
        deadline     TEXT,
        source       TEXT,
        epic         TEXT,
        parent       TEXT,
        position     INTEGER,
        tags         TEXT DEFAULT '[]',
        stage           TEXT,
        waiting_on      TEXT,
        waiting_summary TEXT,
        waiting_since   TEXT,
        created_at   TEXT NOT NULL,
        updated_at   TEXT NOT NULL,
        completed_at TEXT
    );
    CREATE TABLE IF NOT EXISTS kanban_notes (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        ticket_id  TEXT NOT NULL,
        text       TEXT NOT NULL,
        author     TEXT,
        created_at TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS kanban_attachments (
        attachment_id TEXT PRIMARY KEY,
        ticket_id    TEXT NOT NULL,
        filename     TEXT NOT NULL,
        mime_type    TEXT NOT NULL,
        size         INTEGER NOT NULL,
        storage_path TEXT NOT NULL,
        created_at   TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS kanban_schema_version (version INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS kanban_rebuild_state (
        id         INTEGER PRIMARY KEY CHECK (id = 1),
        journals   TEXT NOT NULL,
        row_counts TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_kanban_items_project ON kanban_items(project);
    CREATE INDEX IF NOT EXISTS idx_kanban_items_status ON kanban_items(status);
    CREATE INDEX IF NOT EXISTS idx_kanban_notes_ticket ON kanban_notes(ticket_id);
    CREATE INDEX IF NOT EXISTS idx_kanban_attachments_ticket ON kanban_attachments(ticket_id);";

/// Whether the database holds a board this version can serve.
pub(super) fn board_exists(conn: &Connection) -> Result<bool, KanbanError> {
    let tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN
         ('kanban_projects','kanban_items','kanban_notes','kanban_attachments','kanban_schema_version')",
        [], |r| r.get(0),
    )?;
    if tables != 5 { return Ok(false); }
    let version: Option<i64> = conn
        .query_row("SELECT version FROM kanban_schema_version", [], |r| r.get(0))
        .optional()?;
    Ok(version == Some(SCHEMA_VERSION))
}

/// Replace the board with a replay of the journals, or leave it untouched and
/// return an error. Without `force`, does nothing when the board already
/// matches the journals. A project whose journal cannot be read keeps its rows.
pub(super) fn rebuild(conn: &mut Connection, vault_root: &Path, force: bool) -> Result<(), KanbanError> {
    if !force && is_current(conn, &fingerprint(vault_root, &scan(conn, vault_root, None)?)) {
        return Ok(());
    }

    // Read the journals before taking the write lock, since a file evicted to
    // iCloud can take seconds to download.
    let mut warm = scan(conn, vault_root, None)?;
    warm.load();

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    // Scan again under the lock, re-reading only what changed. A ticket written
    // since the first read would otherwise be missing from the new board.
    let mut journals = scan(&tx, vault_root, Some(warm))?;
    let journals_seen = fingerprint(vault_root, &journals);
    if !force && is_current(&tx, &journals_seen) {
        return Ok(()); // another process rebuilt while this one waited
    }
    journals.load();

    if !board_exists(&tx)? {
        tx.execute_batch(DROP_TABLES)?;
    }
    tx.execute_batch(CREATE_TABLES)?;
    tx.execute("DELETE FROM kanban_schema_version", [])?;
    tx.execute("INSERT INTO kanban_schema_version (version) VALUES (?1)", [SCHEMA_VERSION])?;

    let kept = projects_to_keep(&tx, &journals)?;
    delete_all_except(&tx, &kept)?;
    for (domain, _project, evts) in journals.readable() {
        for item in events::materialize(domain, evts) {
            if !kept.contains(&item.project) {
                insert_item(&tx, &item)?;
            }
        }
    }

    tx.execute("DELETE FROM kanban_rebuild_state", [])?;
    // An incomplete read is not recorded, so the next start tries again.
    if journals.is_complete() {
        tx.execute(
            "INSERT INTO kanban_rebuild_state (id, journals, row_counts) VALUES (1, ?1, ?2)",
            params![journals_seen, row_counts(&tx)?],
        )?;
    }
    tx.commit()?;

    for problem in journals.problems() {
        eprintln!("wardwell: ERROR: kanban journal unreadable, its existing tickets were kept: {problem}");
    }
    Ok(())
}

/// A vault that is missing entirely means "no journals" only while there is no
/// board to lose.
fn scan(conn: &Connection, vault_root: &Path, previous: Option<JournalScan>) -> Result<JournalScan, KanbanError> {
    match JournalScan::new(vault_root, previous) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !has_items(conn)? => Ok(JournalScan::default()),
        other => Ok(other?),
    }
}

fn has_items(conn: &Connection) -> Result<bool, KanbanError> {
    if !board_exists(conn)? { return Ok(false); }
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM kanban_items)", [], |r| r.get(0))?)
}

/// The app version is part of the fingerprint because a new release may replay
/// the same journals differently.
fn fingerprint(vault_root: &Path, scan: &JournalScan) -> String {
    let mut hash = Sha256::new();
    hash.update(format!("{}\n{}\n", env!("CARGO_PKG_VERSION"), vault_root.display()));
    for line in scan.stamps() {
        hash.update(line);
        hash.update("\n");
    }
    format!("{:x}", hash.finalize())
}

/// Row counts are compared as well as the journals, so a board damaged by an
/// older version's rebuild is repaired even though no journal changed.
fn is_current(conn: &Connection, journals: &str) -> bool {
    let check = || -> Result<bool, KanbanError> {
        if !board_exists(conn)? { return Ok(false); }
        let recorded: Option<(String, String)> = conn
            .query_row("SELECT journals, row_counts FROM kanban_rebuild_state", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(recorded == Some((journals.to_string(), row_counts(conn)?)))
    };
    check().unwrap_or(false)
}

fn row_counts(conn: &Connection) -> Result<String, KanbanError> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM kanban_projects) || '/' || (SELECT COUNT(*) FROM kanban_items) || '/' ||
                (SELECT COUNT(*) FROM kanban_notes) || '/' || (SELECT COUNT(*) FROM kanban_attachments)",
        [], |r| r.get(0),
    )?)
}

/// Projects that have rows now and whose journal could not be read.
fn projects_to_keep(conn: &Connection, journals: &JournalScan) -> Result<HashSet<String>, KanbanError> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT i.project, p.domain FROM kanban_items i LEFT JOIN kanban_projects p ON p.project = i.project",
    )?;
    let rows: Vec<(String, Option<String>)> =
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
    Ok(rows.into_iter()
        .filter(|(project, domain)| journals.is_unreadable(domain.as_deref(), project))
        .map(|(project, _)| project)
        .collect())
}

fn delete_all_except(conn: &Connection, kept: &HashSet<String>) -> Result<(), KanbanError> {
    let kept = serde_json::to_string(kept).map_err(std::io::Error::other)?;
    for sql in [
        "DELETE FROM kanban_notes WHERE ticket_id NOT IN
         (SELECT ticket_id FROM kanban_items WHERE project IN (SELECT value FROM json_each(?1)))",
        "DELETE FROM kanban_attachments WHERE ticket_id NOT IN
         (SELECT ticket_id FROM kanban_items WHERE project IN (SELECT value FROM json_each(?1)))",
        "DELETE FROM kanban_items WHERE project NOT IN (SELECT value FROM json_each(?1))",
        "DELETE FROM kanban_projects WHERE project NOT IN (SELECT value FROM json_each(?1))",
    ] {
        conn.execute(sql, [&kept])?;
    }
    Ok(())
}

fn insert_item(conn: &Connection, item: &events::MaterializedItem) -> Result<(), KanbanError> {
    if let Some((prefix, number)) = item.ticket_id.split_once('-') {
        let number: i64 = number.parse().unwrap_or(1);
        upsert_project(conn, &item.project, prefix, &item.domain, number + 1)?;
    }

    let tags_json = serde_json::to_string(&item.tags).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT OR REPLACE INTO kanban_items (ticket_id, project, title, description, status, priority, assignee, deadline, source, epic, parent, position, tags, stage, waiting_on, waiting_summary, waiting_since, created_at, updated_at, completed_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
        params![item.ticket_id, item.project, item.title, item.description, item.status, item.priority, item.assignee, item.deadline, item.source, item.epic, item.parent, item.position, tags_json, item.stage, item.waiting_on, item.waiting_summary, item.waiting_since, item.created_at, item.updated_at, item.completed_at],
    )?;
    for note in &item.notes {
        conn.execute(
            "INSERT INTO kanban_notes (ticket_id, text, author, created_at) VALUES (?1,?2,?3,?4)",
            params![item.ticket_id, note.text, note.author, note.created_at],
        )?;
    }
    for att in &item.attachments {
        conn.execute(
            "INSERT OR REPLACE INTO kanban_attachments (attachment_id, ticket_id, filename, mime_type, size, storage_path, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![att.attachment_id, item.ticket_id, att.filename, att.mime_type, att.size, att.storage_path, att.created_at],
        )?;
    }
    Ok(())
}
