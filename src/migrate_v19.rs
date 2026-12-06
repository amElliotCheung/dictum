//! Copy the current records and available task revisions from a v19 database.

use std::{fmt::Write, io, path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use dictum_mcp::{
    id::Id,
    model::{Task, Topic},
    store::Store,
};
use rusqlite::{Connection, params};
use serde_json::Value;

pub(super) fn run(source: &Path, destination: &Path) -> Result<()> {
    if destination.as_os_str().is_empty() || destination == Path::new(":memory:") {
        bail!("destination path must identify an on-disk file");
    }
    let source = std::path::absolute(source)?;
    let mut source_uri = String::from("file:");
    for byte in source.as_os_str().as_encoded_bytes() {
        write!(source_uri, "%{byte:02X}")?;
    }
    source_uri.push_str("?mode=ro");

    // Work next to the destination so publication never needs to copy a partial file.
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let work_dir = tempfile::Builder::new()
        .prefix(".dictum-migrate-")
        .tempdir_in(parent)?;
    let database = tempfile::NamedTempFile::new_in(work_dir.path())?;
    Store::open(database.path())?;
    {
        let mut connection = Connection::open(database.path())?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", true)?;
        let mode: String =
            connection.pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            bail!("could not put the destination into rollback journal mode");
        }

        connection.execute("ATTACH DATABASE ?1 AS legacy", [source_uri])?;
        let transaction = connection.transaction()?;
        let version: i64 =
            transaction.pragma_query_value(Some("legacy"), "user_version", |row| row.get(0))?;
        let legacy_id: i64 =
            transaction.pragma_query_value(Some("legacy"), "application_id", |row| row.get(0))?;
        let application_id: i64 =
            transaction.pragma_query_value(None, "application_id", |row| row.get(0))?;
        if version != 19 || legacy_id != application_id {
            bail!(
                "unsupported source database schema (version {version}, application ID {legacy_id}); expected a Dictum v19 database"
            );
        }

        // Parent and successor relations need not follow row order in the copied data.
        transaction.pragma_update(None, "defer_foreign_keys", true)?;
        transaction.execute_batch(
            "INSERT INTO projects SELECT * FROM legacy.projects;
             INSERT INTO tasks SELECT * FROM legacy.tasks;
             INSERT INTO topics SELECT * FROM legacy.topics;
             INSERT INTO sources SELECT * FROM legacy.sources;
             INSERT INTO decisions SELECT * FROM legacy.decisions;
             INSERT INTO project_promoted_decisions (project_id, decision_id, position)
                 SELECT project_id, decision_id, position FROM legacy.project_promoted_decisions;
             INSERT INTO task_context_sources SELECT * FROM legacy.task_context_sources;
             INSERT INTO task_topics SELECT * FROM legacy.task_topics;
             INSERT INTO source_topics SELECT * FROM legacy.source_topics;
             INSERT INTO decision_topics SELECT * FROM legacy.decision_topics;
             INSERT INTO task_dependencies SELECT * FROM legacy.task_dependencies;
             INSERT INTO task_comments SELECT * FROM legacy.task_comments;
             INSERT INTO task_comment_sources SELECT * FROM legacy.task_comment_sources;",
        )?;
        copy_task_revisions(&transaction)?;
        transaction.commit()?;
    }

    database.persist_noclobber(destination).map_err(|error| {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            anyhow::anyhow!("destination {} already exists", destination.display())
        } else {
            error.error.into()
        }
    })?;
    Ok(())
}

fn copy_task_revisions(connection: &Connection) -> Result<()> {
    // v19 retained the full task in each accepted write and in each imported baseline.
    let mut snapshots = connection.prepare(
        "SELECT project_id, entity_id, event_version, json_extract(payload, '$.task')
           FROM legacy.events WHERE event_type IN ('task_created', 'task_updated')
         UNION ALL
         SELECT project_id, json_extract(task.value, '$.id'), event_version, task.value
           FROM legacy.events, json_each(payload, '$.tasks') AS task
          WHERE event_type = 'baseline'",
    )?;
    let mut insert = connection.prepare(
        "INSERT INTO task_revisions (project_id, task_id, revision, snapshot) VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut topic_name =
        connection.prepare("SELECT name FROM topics WHERE project_id = ?1 AND id = ?2")?;
    let mut rows = snapshots.query([])?;
    while let Some(row) = rows.next()? {
        let project_id: Id = row.get(0)?;
        let task_id: Id = row.get(1)?;
        let version: i64 = row.get(2)?;
        if version != 2 {
            bail!("unsupported v19 snapshot format {version} for task {task_id}");
        }
        let raw: String = row.get(3)?;
        let mut snapshot: Value = serde_json::from_str(&raw)?;
        let topics = snapshot["topics"]
            .as_array()
            .with_context(|| format!("v19 task {task_id} snapshot has invalid topics"))?;
        // Legacy writes could use a different spelling or order for existing topics.
        // Recover the immutable names and order that the task response used.
        let mut canonical_topics = Vec::with_capacity(topics.len());
        for topic in topics {
            let id: Id = serde_json::from_value(topic["id"].clone())
                .with_context(|| format!("v19 task {task_id} snapshot has an invalid topic ID"))?;
            let name = topic_name.query_row(params![project_id, id], |row| row.get(0))?;
            canonical_topics.push(Topic {
                id,
                project_id,
                name,
            });
        }
        canonical_topics.sort_unstable_by_key(|topic| topic.id);
        snapshot["topics"] = serde_json::to_value(canonical_topics)?;
        let task: Task = serde_json::from_value(snapshot)
            .with_context(|| format!("invalid v19 revision snapshot for task {task_id}"))?;
        insert.execute(params![
            project_id,
            task_id,
            task.revision,
            serde_json::to_string(&task)?,
        ])?;
    }

    let incomplete: bool = connection.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM tasks t LEFT JOIN (
                SELECT project_id, task_id, min(revision) AS first, max(revision) AS last, count(*) AS versions
                  FROM task_revisions GROUP BY project_id, task_id
            ) h ON h.project_id = t.project_id AND h.task_id = t.id
            WHERE h.last IS NOT t.revision OR h.versions != h.last - h.first + 1
         )",
        [],
        |row| row.get(0),
    )?;
    if incomplete {
        bail!("v19 task revisions do not match the current task versions");
    }
    Ok(())
}
