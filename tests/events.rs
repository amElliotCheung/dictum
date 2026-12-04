//! Consolidated writes, event replay and v17 baseline import through real processes.
mod support;

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::Path,
    process::{Child, ChildStderr, Command, Stdio},
    time::Duration,
};
use support::Project;

fn call(client: &Project, name: &str, input: Value) -> Value {
    client.call(name, input).unwrap()
}

fn database_state(database: &Path, sql: &str) -> Vec<String> {
    let connection = rusqlite::Connection::open(database).unwrap();
    let mut statement = connection.prepare(sql).unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn rebuild(database: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_dictum-mcp"))
        .arg("rebuild")
        .arg("--database")
        .arg(database)
        .output()
        .expect("run rebuild")
}

fn import_v17(source: &Path, destination: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dictum-mcp"));
    command
        .arg("import-v17")
        .arg("--source")
        .arg(source)
        .arg("--destination")
        .arg(destination);
    command
}

struct Dashboard {
    child: Child,
    _stderr: BufReader<ChildStderr>,
    port: u16,
}

impl Dashboard {
    fn start(database: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dictum-mcp"))
            .args(["dashboard", "--port", "0"])
            .env("DICTUM_DATABASE", database)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start dashboard");
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut port = None;
        while port.is_none() {
            let mut line = String::new();
            assert!(
                stderr.read_line(&mut line).unwrap() > 0,
                "dashboard exited before listening"
            );
            if let Some(value) = line
                .trim()
                .strip_prefix("dictum-mcp dashboard: listening on ")
            {
                port = Some(value.rsplit_once(':').unwrap().1.parse::<u16>().unwrap());
            }
        }
        Self {
            child,
            _stderr: stderr,
            port: port.unwrap(),
        }
    }

    fn get(&self, path: &str) -> Value {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            self.port
        )
        .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").expect("HTTP response");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        serde_json::from_str(body).unwrap()
    }
}

impl Drop for Dashboard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn task_input(project_id: &str, title: &str) -> Value {
    json!({"command": {"create": {
        "project_id": project_id,
        "title": title,
        "problem_or_goal": "Exercise consolidated writes and replay.",
        "design": "Append events and project them into readable state.",
        "acceptance_criteria": ["One passing verification condition."],
        "topics": ["workflow", "unused"]
    }}})
}

#[test]
fn consolidated_writes_append_one_event_and_rebuild_matches_mcp_and_http() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("events.sqlite3");
    let client = Project::open(&database).unwrap();
    let project_id = client.project_id.clone();

    let project = call(
        &client,
        "write_project",
        json!({"command": {"update": {
            "project_id": project_id,
            "expected_revision": 1,
            "changes": [{"field": "description", "old_text": "workspace", "new_text": "ledger"}]
        }}}),
    );
    assert_eq!(project["revision"], 2);

    let task = call(
        &client,
        "write_task",
        task_input(&project_id, "Original brief"),
    );
    let updated = call(
        &client,
        "write_task",
        json!({"command": {"update": {
            "project_id": project_id,
            "task_id": task["id"],
            "expected_revision": task["revision"],
            "changes": [
                {"field": "title", "old_text": "Original", "new_text": "Durable"},
                {"field": "priority", "old_value": "medium", "new_value": "high"},
                {"field": "acceptance_criteria", "index": 0,
                 "old_text": "passing", "new_text": "complete"},
                {"field": "progress", "new_value": "Verified locally."}
            ]
        }}}),
    );
    assert_eq!(updated["title"], "Durable brief");
    assert_eq!(updated["priority"], "high");
    assert_eq!(
        updated["acceptance_criteria"],
        json!(["One complete verification condition."])
    );
    assert_eq!(updated["progress"], "Verified locally.");
    assert_eq!(updated["revision"], 2);

    let source = call(
        &client,
        "write_source",
        json!({"command": {"create": {
            "project_id": project_id,
            "name": "Evidence",
            "description": "Long-lived verification artifact.",
            "content": "Replay evidence.",
            "context_policy": "always"
        }}}),
    );
    call(
        &client,
        "record_task_comment",
        json!({
            "project_id": project_id, "task_id": task["id"], "task_revision": 2,
            "body": "Combined update applied.",
            "execution_result": {"outcome": "success", "output_source_ids": [source["id"]]}
        }),
    );
    // Accepted no-op updates still append one event and advance the revision.
    let no_op = call(
        &client,
        "write_task",
        json!({"command": {"update": {
            "project_id": project_id, "task_id": task["id"],
            "expected_revision": updated["revision"], "changes": []
        }}}),
    );
    assert_eq!(no_op["revision"], 3);

    let event_ids = database_state(&database, "SELECT id FROM events ORDER BY id");
    assert_eq!(event_ids.len(), 7);
    assert_eq!(
        database_state(
            &database,
            "SELECT DISTINCT CAST(event_version AS TEXT) FROM events"
        ),
        ["2"]
    );
    assert!(
        database_state(&database, "SELECT payload FROM events ORDER BY id")
            .iter()
            .all(|payload| !payload.contains("completion_task_ids"))
    );
    let before_rejection = call(
        &client,
        "get_context",
        json!({"project_id": project_id, "task_id": task["id"]}),
    );
    let project_update =
        json!({"project_id": project_id, "expected_revision": project["revision"]});
    let task_update = json!({"project_id": project_id, "task_id": task["id"], "expected_revision": no_op["revision"]});
    let source_update = json!({"project_id": project_id, "source_id": source["id"], "expected_revision": source["revision"]});
    for (tool, update, bad_change) in [
        (
            "write_project",
            project_update,
            json!({"field": "description", "old_value": null, "new_value": "Must reject null guard."}),
        ),
        (
            "write_task",
            task_update,
            json!({"field": "priority", "old_value": null, "new_value": "low"}),
        ),
        (
            "write_source",
            source_update,
            json!({"field": "description", "old_text": "Long-lived", "new_text": "Temporary", "new_value": null}),
        ),
    ] {
        let mut update_with_null = update.clone();
        update_with_null["changes"] = json!([bad_change]);
        for invalid in [update, update_with_null] {
            assert!(
                client
                    .call::<Value>(tool, json!({"command": {"update": invalid}}))
                    .is_err()
            );
        }
    }
    assert!(
        client
            .call::<Value>(
                "write_task",
                json!({"command": {"update": {
                    "project_id": project_id, "task_id": task["id"],
                    "expected_revision": no_op["revision"],
                    "changes": [{"field": "priority", "old_value": "low", "new_value": "medium"}]
                }}})
            )
            .is_err()
    );
    assert!(
        client
            .call::<Value>(
                "write_task",
                json!({"command": {"update": {
                    "project_id": project_id, "task_id": task["id"],
                    "expected_revision": updated["revision"], "changes": []
                }}})
            )
            .is_err()
    );
    assert_eq!(
        database_state(&database, "SELECT id FROM events ORDER BY id"),
        event_ids
    );
    assert_eq!(
        call(
            &client,
            "get_context",
            json!({"project_id": project_id, "task_id": task["id"]})
        ),
        before_rejection
    );

    let dashboard = Dashboard::start(&database);
    let project_path = format!("/api/projects/{project_id}/context");
    let task_path = format!(
        "/api/projects/{project_id}/tasks/{}",
        task["id"].as_str().unwrap()
    );
    let http_project = dashboard.get(&project_path);
    let http_task = dashboard.get(&task_path);
    drop(client);

    assert!(rebuild(&database).status.success());
    assert_eq!(
        database_state(&database, "SELECT id FROM events ORDER BY id"),
        event_ids
    );
    let restarted = Project::open(&database).unwrap();
    assert_eq!(
        call(
            &restarted,
            "get_context",
            json!({"project_id": project_id, "task_id": task["id"]})
        ),
        before_rejection
    );
    assert_eq!(dashboard.get(&project_path), http_project);
    assert_eq!(dashboard.get(&task_path), http_task);
    drop(restarted);

    // A malformed event makes replay fail atomically; the active database stays usable.
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute(
            "INSERT INTO events (id, project_id, entity_type, entity_id, event_type, event_version, payload, recorded_at) VALUES ('fffffffe-ffff-7000-8000-000000000000', ?1, 'task', ?2, 'task_created', 2, '{}', '2026-11-28T00:00:00Z')",
            rusqlite::params![project_id, task["id"].as_str().unwrap()],
        )
        .unwrap();
    drop(connection);
    assert!(!rebuild(&database).status.success());
    let usable = Project::open(&database).unwrap();
    assert_eq!(
        call(
            &usable,
            "get_context",
            json!({"project_id": project_id, "task_id": task["id"]})
        ),
        before_rejection
    );
    let recovered = call(
        &usable,
        "write_task",
        json!({"command": {"update": {
            "project_id": project_id, "task_id": task["id"],
            "expected_revision": no_op["revision"],
            "changes": [{"field": "progress", "new_value": "Rebuild failed safely."}]
        }}}),
    );
    assert_eq!(recovered["revision"], 4);
}

fn downgrade_to_v17(database: &Path) {
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
             CREATE TABLE project_promoted_decisions_v17 (
                 project_id TEXT NOT NULL REFERENCES projects(id),
                 decision_id TEXT NOT NULL,
                 position INTEGER NOT NULL CHECK (position >= 0),
                 PRIMARY KEY (project_id, decision_id),
                 UNIQUE (project_id, position),
                 FOREIGN KEY (project_id, decision_id) REFERENCES decisions(project_id, id)
             );
             INSERT INTO project_promoted_decisions_v17 (project_id, decision_id, position)
                 SELECT project_id, decision_id, position FROM project_promoted_decisions;
             DROP TABLE project_promoted_decisions;
             ALTER TABLE project_promoted_decisions_v17 RENAME TO project_promoted_decisions;
             CREATE TABLE task_dependencies_v17 (
                 project_id TEXT NOT NULL REFERENCES projects(id),
                 task_id TEXT NOT NULL,
                 depends_on_task_id TEXT NOT NULL,
                 kind TEXT NOT NULL CHECK (kind IN ('before_start', 'before_done')),
                 FOREIGN KEY (project_id, task_id) REFERENCES tasks(project_id, id),
                 FOREIGN KEY (project_id, depends_on_task_id) REFERENCES tasks(project_id, id),
                 PRIMARY KEY (task_id, depends_on_task_id, kind),
                 CHECK (task_id != depends_on_task_id)
             );
             INSERT INTO task_dependencies_v17 (project_id, task_id, depends_on_task_id, kind)
                 SELECT project_id, task_id, depends_on_task_id, 'before_start' FROM task_dependencies;
             DROP TABLE task_dependencies;
             ALTER TABLE task_dependencies_v17 RENAME TO task_dependencies;
             DROP TABLE task_readiness;
             DROP TABLE events;
             PRAGMA user_version=17;",
        )
        .unwrap();
}

#[test]
fn v17_import_preserves_project_state_and_verifies_replay() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("v17.sqlite3");
    let client = Project::open(&source).unwrap();
    let project_id = client.project_id.clone();
    call(
        &client,
        "write_project",
        json!({"command": {"update": {
            "project_id": project_id, "expected_revision": 1,
            "changes": [{"field": "description", "new_value": "Imported project purpose."}]
        }}}),
    );
    let first = call(
        &client,
        "write_task",
        task_input(&project_id, "Imported first"),
    );
    call(
        &client,
        "write_task",
        json!({"command": {"update": {
            "project_id": project_id, "task_id": first["id"], "expected_revision": 1,
            "changes": [{"field": "topics", "new_value": ["workflow"]}]
        }}}),
    );
    let second = call(
        &client,
        "write_task",
        json!({"command": {"create": {
            "project_id": project_id, "title": "Imported second",
            "problem_or_goal": "Exercise dependency import.",
            "design": "Depend on the imported first task.",
            "acceptance_criteria": ["Dependency survives import."],
            "prerequisite_task_ids": [first["id"]]
        }}}),
    );
    let source_record = call(
        &client,
        "write_source",
        json!({"command": {"create": {
            "project_id": project_id, "name": "Imported context",
            "description": "Always context.", "content": "Preserve inline content.",
            "context_policy": "always"
        }}}),
    );
    call(
        &client,
        "write_task",
        json!({"command": {"update": {
            "project_id": project_id, "task_id": second["id"], "expected_revision": 1,
            "changes": [{"field": "context_source_ids", "new_value": [source_record["id"]]}]
        }}}),
    );
    let first_decision = call(
        &client,
        "record_decision",
        json!({"project_id": project_id, "statement": "Imported first choice",
               "rationale": "Preserve history.", "topics": ["history"]}),
    );
    let replacement = call(
        &client,
        "record_decision",
        json!({"project_id": project_id, "statement": "Imported replacement",
               "rationale": "Replacement rationale.", "supersedes_id": first_decision["id"]}),
    );
    call(
        &client,
        "write_project",
        json!({"command": {"update": {
            "project_id": project_id, "expected_revision": 2,
            "changes": [{"field": "promoted_decision_ids", "new_value": [first_decision["id"]]}]
        }}}),
    );
    call(
        &client,
        "record_task_comment",
        json!({"project_id": project_id, "task_id": first["id"], "task_revision": 2,
               "body": "Imported execution evidence.",
               "execution_result": {"outcome": "success", "output_source_ids": [source_record["id"]]}}),
    );

    let projects = call(&client, "list_projects", json!({}));
    let context = call(
        &client,
        "get_context",
        json!({"project_id": project_id, "task_id": first["id"]}),
    );
    let dependent_context = call(
        &client,
        "get_context",
        json!({"project_id": project_id, "task_id": second["id"]}),
    );
    assert_eq!(
        dependent_context["task"]["prerequisite_task_ids"],
        json!([first["id"]])
    );
    let history = call(
        &client,
        "list_task_comments",
        json!({"project_id": project_id, "task_id": first["id"]}),
    );
    let decisions = call(
        &client,
        "list_decisions",
        json!({"project_id": project_id, "include_superseded": true, "page_size": 100}),
    );
    let sources = call(
        &client,
        "list_sources",
        json!({"project_id": project_id, "page_size": 100}),
    );
    drop(client);

    downgrade_to_v17(&source);
    let original_bytes = std::fs::read(&source).unwrap();
    // Legacy completion gates must not disappear or silently become start gates.
    let gated_source = directory.path().join("v17-completion.sqlite3");
    std::fs::copy(&source, &gated_source).unwrap();
    for kind in ["before_done", "unknown"] {
        let connection = rusqlite::Connection::open(&gated_source).unwrap();
        connection
            .execute_batch("PRAGMA ignore_check_constraints=ON; DELETE FROM task_dependencies;")
            .unwrap();
        connection
            .execute(
                "INSERT INTO task_dependencies (project_id, task_id, depends_on_task_id, kind) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![project_id, second["id"].as_str().unwrap(), first["id"].as_str().unwrap(), kind],
            )
            .unwrap();
        drop(connection);
        let gated_bytes = std::fs::read(&gated_source).unwrap();
        let rejected_destination = directory.path().join(format!("rejected-{kind}.sqlite3"));
        let rejected = import_v17(&gated_source, &rejected_destination)
            .output()
            .unwrap();
        assert!(!rejected.status.success());
        let error = String::from_utf8_lossy(&rejected.stderr);
        assert!(
            error.contains("only start prerequisites are supported"),
            "{error}"
        );
        assert!(!rejected_destination.exists());
        assert_eq!(std::fs::read(&gated_source).unwrap(), gated_bytes);
    }
    let destination = directory.path().join("v19.sqlite3");
    let imported = import_v17(&source, &destination)
        .output()
        .expect("run import");
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    assert_eq!(std::fs::read(&source).unwrap(), original_bytes);

    let imported_client = Project::open(&destination).unwrap();
    assert_eq!(call(&imported_client, "list_projects", json!({})), projects);
    assert_eq!(
        call(
            &imported_client,
            "get_context",
            json!({"project_id": project_id, "task_id": second["id"]})
        ),
        dependent_context
    );
    assert_eq!(
        call(
            &imported_client,
            "get_context",
            json!({"project_id": project_id, "task_id": first["id"]})
        ),
        context
    );
    assert_eq!(
        call(
            &imported_client,
            "list_task_comments",
            json!({"project_id": project_id, "task_id": first["id"]})
        ),
        history
    );
    assert_eq!(
        call(
            &imported_client,
            "list_decisions",
            json!({"project_id": project_id, "include_superseded": true, "page_size": 100})
        ),
        decisions
    );
    assert_eq!(
        call(
            &imported_client,
            "list_sources",
            json!({"project_id": project_id, "page_size": 100})
        ),
        sources
    );
    assert_eq!(
        call(
            &imported_client,
            "get_context",
            json!({"project_id": project_id})
        )["project"]["promoted_decisions"][0]["id"],
        replacement["id"]
    );
    assert!(
        call(&imported_client, "list_projects", json!({}))["projects"][0]["topics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|topic| topic["name"] == "unused")
    );
    drop(imported_client);

    assert!(rebuild(&destination).status.success());
    let rebuilt = Project::open(&destination).unwrap();
    assert_eq!(
        call(
            &rebuilt,
            "get_context",
            json!({"project_id": project_id, "task_id": first["id"]})
        ),
        context
    );
}

#[test]
fn concurrent_imports_publish_only_one_verified_database() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("shared-v19.sqlite3");
    let imports = ["first", "second"].map(|name| {
        let source = directory.path().join(format!("{name}-v17.sqlite3"));
        let client = Project::open(&source).unwrap();
        let project_id = client.project_id.clone();
        drop(client);
        downgrade_to_v17(&source);
        (source, project_id)
    });
    let children = imports.each_ref().map(|(source, _)| {
        import_v17(source, &destination)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    });
    let outcomes = children.map(|child| child.wait_with_output().unwrap());
    assert_ne!(outcomes[0].status.success(), outcomes[1].status.success());
    let winner = usize::from(outcomes[1].status.success());
    let error = String::from_utf8_lossy(&outcomes[1 - winner].stderr);
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(
        database_state(&destination, "SELECT id FROM projects"),
        [imports[winner].1.clone()]
    );
    assert!(rebuild(&destination).status.success());
}
