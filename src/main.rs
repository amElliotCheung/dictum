use std::{env, ffi::OsString, path::PathBuf};

use anyhow::{Context, Result, bail};
use dictum_mcp::{
    dashboard,
    id::Id,
    server::DictumServer,
    store::Store,
    watch::{self, Cursor},
};
use rmcp::{ServiceExt, transport::stdio};

const USAGE: &str = "Usage: dictum-mcp\n       dictum-mcp dashboard [--port PORT]\n       dictum-mcp rebuild [--database PATH]\n       dictum-mcp import-v17 --source PATH --destination PATH\n       dictum-mcp watch-task --database PATH --project-id ID --task-id ID [--after-comment-id ID|start]\n\nWith no arguments, serve MCP over stdio using DICTUM_DATABASE.\nDashboard serves the read-only localhost UI on 127.0.0.1 (default port 3000; 0 selects a free port) using the same database.\nRebuild replays the internal event log into empty projections atomically; a failure leaves the database usable.\nImport-v17 writes a versioned baseline into a new file, preserves the read-only source, and verifies rebuild equality.\nWatch-task opens an existing database read-only and streams flushed JSON notices for one task every two seconds; --after-comment-id surfaces comments after a cursor at attach, or use start for all comments.\nOnly the current schema is supported; other versions are rejected without modification.";

fn database_path() -> PathBuf {
    env::var_os("DICTUM_DATABASE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".dictum/dictum.sqlite3"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    if arguments.is_empty() {
        return run_mcp().await;
    }
    match arguments[0].to_str() {
        Some("dashboard") => run_dashboard(&arguments[1..]).await,
        Some("rebuild") => run_rebuild(&arguments[1..]),
        Some("import-v17") => run_import(&arguments[1..]),
        Some("watch-task") => run_watch(&arguments[1..]),
        Some("--help" | "-h") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => bail!("unknown command; {USAGE}"),
    }
}

fn path_option(flag: &str, value: Option<&OsString>) -> Result<PathBuf> {
    let value = value.with_context(|| format!("{flag} requires a path"))?;
    Ok(PathBuf::from(value))
}

fn id_option(flag: &str, value: Option<&OsString>) -> Result<Id> {
    let value = value.with_context(|| format!("{flag} requires an ID"))?;
    let value = value
        .to_str()
        .with_context(|| format!("{flag} must be UTF-8"))?;
    value
        .parse()
        .with_context(|| format!("invalid {flag} {value}: expected a canonical lowercase UUIDv7"))
}

fn run_watch(arguments: &[OsString]) -> Result<()> {
    let mut database = None;
    let mut project_id = None;
    let mut task_id = None;
    let mut cursor = None;
    let mut arguments = arguments.iter();
    while let Some(flag) = arguments.next() {
        match flag.to_str() {
            Some("--help" | "-h") => {
                println!("{USAGE}");
                return Ok(());
            }
            Some("--database") => {
                if database.is_some() {
                    bail!("watch-task --database was supplied more than once");
                }
                database = Some(path_option("watch-task --database", arguments.next())?);
            }
            Some("--project-id") => {
                if project_id.is_some() {
                    bail!("watch-task --project-id was supplied more than once");
                }
                project_id = Some(id_option("watch-task --project-id", arguments.next())?);
            }
            Some("--task-id") => {
                if task_id.is_some() {
                    bail!("watch-task --task-id was supplied more than once");
                }
                task_id = Some(id_option("watch-task --task-id", arguments.next())?);
            }
            Some("--after-comment-id") => {
                if cursor.is_some() {
                    bail!("watch-task --after-comment-id was supplied more than once");
                }
                let value = arguments
                    .next()
                    .with_context(
                        || "watch-task --after-comment-id requires a UUIDv7 comment ID or start",
                    )?
                    .to_str()
                    .context("watch-task --after-comment-id must be UTF-8")?;
                cursor = Some(if value == "start" {
                    Cursor::Start
                } else {
                    Cursor::After(value.parse().with_context(|| {
                        format!(
                            "invalid --after-comment-id {value}: expected a canonical lowercase UUIDv7 or start"
                        )
                    })?)
                });
            }
            _ => bail!(
                "unknown watch-task option {}; {USAGE}",
                flag.to_string_lossy()
            ),
        }
    }
    let database = database.context("watch-task requires --database")?;
    let project_id = project_id.context("watch-task requires --project-id")?;
    let task_id = task_id.context("watch-task requires --task-id")?;
    watch::run(&database, project_id, task_id, cursor)
        .with_context(|| format!("watch-task failed for {}", database.display()))
}

fn run_rebuild(arguments: &[OsString]) -> Result<()> {
    let mut database = None;
    let mut arguments = arguments.iter();
    while let Some(flag) = arguments.next() {
        if matches!(flag.to_str(), Some("--help" | "-h")) {
            println!("{USAGE}");
            return Ok(());
        }
        if flag.to_str() != Some("--database") {
            bail!("unknown rebuild option {}; {USAGE}", flag.to_string_lossy());
        }
        if database.is_some() {
            bail!("rebuild --database was supplied more than once");
        }
        database = Some(path_option("rebuild --database", arguments.next())?);
    }
    let database = database.unwrap_or_else(database_path);
    let store = Store::open(&database)
        .with_context(|| format!("failed to open database at {}", database.display()))?;
    store
        .rebuild()
        .with_context(|| format!("failed to rebuild {}", database.display()))?;
    eprintln!("dictum-mcp: rebuilt {}", database.display());
    Ok(())
}

fn run_import(arguments: &[OsString]) -> Result<()> {
    let mut source = None;
    let mut destination = None;
    let mut arguments = arguments.iter();
    while let Some(flag) = arguments.next() {
        match flag.to_str() {
            Some("--help" | "-h") => {
                println!("{USAGE}");
                return Ok(());
            }
            Some("--source") => {
                if source.is_some() {
                    bail!("import-v17 --source was supplied more than once");
                }
                source = Some(path_option("import-v17 --source", arguments.next())?);
            }
            Some("--destination") => {
                if destination.is_some() {
                    bail!("import-v17 --destination was supplied more than once");
                }
                destination = Some(path_option("import-v17 --destination", arguments.next())?);
            }
            _ => bail!(
                "unknown import-v17 option {}; {USAGE}",
                flag.to_string_lossy()
            ),
        }
    }
    let source = source.context("import-v17 requires --source")?;
    let destination = destination.context("import-v17 requires --destination")?;
    Store::import_v17(&source, &destination).with_context(|| {
        format!(
            "failed to import {} into {}",
            source.display(),
            destination.display()
        )
    })?;
    eprintln!(
        "dictum-mcp: imported {} into {}",
        source.display(),
        destination.display()
    );
    Ok(())
}

async fn run_mcp() -> Result<()> {
    let database_path = database_path();
    let store = Store::open(&database_path)
        .with_context(|| format!("failed to open database at {}", database_path.display()))?;

    eprintln!("dictum-mcp: using {}", database_path.display());

    let service = DictumServer::new(store)
        .serve(stdio())
        .await
        .context("failed to start MCP stdio service")?;

    service
        .waiting()
        .await
        .context("MCP stdio service stopped unexpectedly")?;

    Ok(())
}

async fn run_dashboard(arguments: &[OsString]) -> Result<()> {
    let mut port = None;
    let mut arguments = arguments.iter();
    while let Some(flag) = arguments.next() {
        if matches!(flag.to_str(), Some("--help" | "-h")) {
            println!("{USAGE}");
            return Ok(());
        }
        if flag.to_str() != Some("--port") {
            bail!(
                "unknown dashboard option {}; {USAGE}",
                flag.to_string_lossy()
            );
        }
        if port.is_some() {
            bail!("dashboard --port was supplied more than once");
        }
        let value = arguments
            .next()
            .context("dashboard --port requires a value")?;
        let value = value.to_str().context("dashboard port must be UTF-8")?;
        port = Some(match value.parse::<u32>() {
            Ok(port) if port <= u32::from(u16::MAX) => port as u16,
            _ => bail!("invalid --port {value}: expected an integer between 0 and 65535"),
        });
    }
    let port = port.unwrap_or(3000);
    let database_path = database_path();
    let store = Store::open(&database_path)
        .with_context(|| format!("failed to open database at {}", database_path.display()))?;
    dashboard::serve(store, port).await
}
