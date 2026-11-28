//! Read-only task notifications for Claude Code Monitor.

use std::{
    io::{self, Write},
    path::Path,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;

use crate::{
    id::Id,
    store::{APPLICATION_ID, SCHEMA_VERSION, StoreError},
};

const INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
pub enum Cursor {
    Start,
    After(Id),
}

/// Watch one existing task without modifying the database.
pub fn run(database: &Path, project_id: Id, task_id: Id, cursor: Option<Cursor>) -> Result<()> {
    let mut connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| {
            format!(
                "failed to open {} read-only; watch-task never creates the database",
                database.display()
            )
        })?;
    connection.busy_timeout(Duration::from_secs(5))?;

    let mut observed = {
        let transaction = connection.transaction()?;
        validate_schema(&transaction)?;
        let snapshot = read_snapshot(&transaction, project_id, task_id)?;
        if let Some(Cursor::After(comment_id)) = cursor {
            validate_cursor(&transaction, project_id, task_id, comment_id)?;
        }
        transaction.commit()?;
        snapshot
    };
    let comment_head_changed = match cursor {
        None => false,
        Some(Cursor::Start) => observed.latest_comment_id.is_some(),
        Some(Cursor::After(comment_id)) => observed.latest_comment_id > Some(comment_id),
    };

    let stdout = io::stdout();
    let mut output = stdout.lock();
    emit(
        &mut output,
        &Notice {
            event: "attach",
            project_id,
            task_id,
            snapshot: &observed,
            comment_head_changed,
            status_changed: false,
            progress_changed: false,
        },
    )?;

    loop {
        thread::sleep(INTERVAL);
        let snapshot = read_snapshot(&connection, project_id, task_id)?;
        let comment_head_changed = snapshot.latest_comment_id != observed.latest_comment_id;
        let status_changed = snapshot.status != observed.status;
        let progress_changed = snapshot.progress != observed.progress;
        if comment_head_changed || status_changed || progress_changed {
            emit(
                &mut output,
                &Notice {
                    event: "change",
                    project_id,
                    task_id,
                    snapshot: &snapshot,
                    comment_head_changed,
                    status_changed,
                    progress_changed,
                },
            )?;
        }
        observed = snapshot;
    }
}

fn validate_schema(connection: &Connection) -> Result<()> {
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let application_id: i64 =
        connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
    if version != SCHEMA_VERSION || application_id != APPLICATION_ID {
        return Err(StoreError::UnsupportedSchema {
            version,
            application_id,
            expected: SCHEMA_VERSION,
        }
        .into());
    }
    Ok(())
}

fn validate_cursor(
    connection: &Connection,
    project_id: Id,
    task_id: Id,
    comment_id: Id,
) -> Result<()> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_comments
         WHERE project_id = ?1 AND task_id = ?2 AND id = ?3)",
        params![project_id, task_id, comment_id],
        |row| row.get(0),
    )?;
    ensure!(
        exists,
        "comment {comment_id} was not found on task {task_id}; --after-comment-id must name a comment on the watched task"
    );
    Ok(())
}

#[derive(Serialize)]
struct Snapshot {
    task_revision: i64,
    status: String,
    #[serde(skip)]
    progress: Option<String>,
    latest_comment_id: Option<Id>,
}

fn read_snapshot(connection: &Connection, project_id: Id, task_id: Id) -> Result<Snapshot> {
    connection
        .query_row(
            "SELECT revision, status, progress,
                    (SELECT id FROM task_comments
                     WHERE project_id = ?1 AND task_id = ?2 ORDER BY id DESC LIMIT 1)
             FROM tasks WHERE project_id = ?1 AND id = ?2",
            params![project_id, task_id],
            |row| {
                Ok(Snapshot {
                    task_revision: row.get(0)?,
                    status: row.get(1)?,
                    progress: row.get(2)?,
                    latest_comment_id: row.get(3)?,
                })
            },
        )
        .optional()?
        .with_context(|| format!("task {task_id} was not found in project {project_id}"))
}

fn emit(output: &mut impl Write, notice: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *output, notice)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

#[derive(Serialize)]
struct Notice<'a> {
    event: &'static str,
    project_id: Id,
    task_id: Id,
    #[serde(flatten)]
    snapshot: &'a Snapshot,
    comment_head_changed: bool,
    status_changed: bool,
    progress_changed: bool,
}
