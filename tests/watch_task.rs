//! The watch-task CLI against real MCP writers and a shared SQLite database.
mod support;

use dictum_mcp::model::{TaskComment, TaskCommentList};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::Duration,
};
use support::{PROJECT_PLACEHOLDER, Project, dashboard::Dashboard};

struct Watch {
    child: Child,
    lines: Receiver<Result<Value, String>>,
}

impl Watch {
    fn spawn(database: &Path, project_id: &str, task_id: &str, after: Option<&str>) -> Self {
        let mut child = watch_command(database, project_id, task_id, after)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let parsed = line.map_err(|error| error.to_string()).and_then(|line| {
                    serde_json::from_str(&line).map_err(|error| format!("{error}: {line}"))
                });
                if sender.send(parsed).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    fn next(&self) -> Value {
        match self.lines.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(line)) => line,
            Ok(Err(error)) => panic!("invalid watch output: {error}"),
            Err(error) => panic!("timed out waiting for watch output: {error}"),
        }
    }

    fn quiet(&self, duration: Duration) {
        match self.lines.recv_timeout(duration) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(line) => panic!("expected a quiet watch, received {line:?}"),
            Err(error) => panic!("watch output channel closed: {error}"),
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn task(client: &Project, title: &str, parent: Option<&Value>) -> Value {
    let mut input = json!({
        "title": title,
        "problem_or_goal": "Watch one task without unrelated notices.",
        "design": "Poll scoped projections and emit compact JSON notices.",
        "acceptance_criteria": ["Notices stay scoped to the watched task."]
    });
    if let Some(parent) = parent {
        input["parent_task_id"] = json!(parent["id"]);
    }
    client.call("create_task", input).unwrap()
}

fn comment(client: &Project, task: &Value, body: &str) -> TaskComment {
    client
        .call(
            "record_task_comment",
            json!({
                "task_id": task["id"],
                "task_revision": task["revision"],
                "body": body
            }),
        )
        .unwrap()
}

fn watch_output(database: &Path, project_id: &str, task_id: &str, after: Option<&str>) -> Output {
    watch_command(database, project_id, task_id, after)
        .output()
        .unwrap()
}

fn watch_command(database: &Path, project_id: &str, task_id: &str, after: Option<&str>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dictum-mcp"));
    command
        .args(["watch-task", "--database"])
        .arg(database)
        .args(["--project-id", project_id, "--task-id", task_id]);
    if let Some(after) = after {
        command.args(["--after-comment-id", after]);
    }
    command
}

#[test]
fn watch_reports_comments_status_and_progress_and_resumes_with_a_bounded_notice() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("watch.sqlite3");
    let client = Project::open(&database).unwrap();
    let watched = task(&client, "Watched task", None);
    let other = task(&client, "Other task", None);
    let subtask = task(&client, "Watched subtask", Some(&watched));
    let first = comment(&client, &watched, "First watched comment.").id;
    comment(&client, &other, "Comment on another task.");
    comment(&client, &subtask, "Comment on the watched task's subtask.");

    let watcher = Watch::spawn(
        &database,
        &client.project_id,
        watched["id"].as_str().unwrap(),
        Some("start"),
    );
    let attach = watcher.next();
    assert_eq!(attach["event"].as_str(), Some("attach"));
    assert_eq!(
        attach["project_id"].as_str(),
        Some(client.project_id.as_str())
    );
    assert_eq!(attach["task_id"], watched["id"]);
    assert_eq!(attach["task_revision"].as_i64(), Some(1));
    assert_eq!(attach["status"].as_str(), Some("todo"));
    assert_eq!(attach["latest_comment_id"], json!(first));
    assert_eq!(attach["comment_head_changed"], true);

    let second = comment(&client, &watched, "Second watched comment.").id;
    let change = watcher.next();
    assert_eq!(change["event"].as_str(), Some("change"));
    assert_eq!(change["task_revision"].as_i64(), Some(1));
    assert_eq!(change["status"].as_str(), Some("todo"));
    assert_eq!(change["latest_comment_id"], json!(second));
    assert_eq!(change["comment_head_changed"].as_bool(), Some(true));
    assert_eq!(change["status_changed"].as_bool(), Some(false));
    assert_eq!(change["progress_changed"].as_bool(), Some(false));

    client
        .call::<Value>(
            "update_task",
            json!({
                "task_id": watched["id"],
                "expected_revision": 1,
                "status": "in_progress"
            }),
        )
        .unwrap();
    let change = watcher.next();
    assert_eq!(change["event"].as_str(), Some("change"));
    assert_eq!(change["task_revision"].as_i64(), Some(2));
    assert_eq!(change["status"].as_str(), Some("in_progress"));
    assert_eq!(change["latest_comment_id"], json!(second));
    assert_eq!(change["comment_head_changed"].as_bool(), Some(false));
    assert_eq!(change["status_changed"].as_bool(), Some(true));
    assert_eq!(change["progress_changed"].as_bool(), Some(false));

    client
        .call::<Value>(
            "update_task",
            json!({
                "task_id": watched["id"],
                "expected_revision": 2,
                "progress": "Progress text stays in Dictum."
            }),
        )
        .unwrap();
    let change = watcher.next();
    assert_eq!(change["task_revision"], 3);
    assert_eq!(change["latest_comment_id"], json!(second));
    assert_eq!(change["comment_head_changed"], false);
    assert_eq!(change["status_changed"], false);
    assert_eq!(change["progress_changed"], true);
    assert!(change.get("progress").is_none());

    comment(&client, &other, "Unrelated live comment.");
    comment(&client, &subtask, "Live comment on the subtask.");
    let updated = client
        .call::<Value>(
            "update_task",
            json!({"task_id": watched["id"], "expected_revision": 3, "priority": "high"}),
        )
        .unwrap();
    watcher.quiet(Duration::from_millis(2500));
    drop(watcher);

    let mut expected_ids: Vec<_> = (0..105)
        .map(|index| {
            comment(
                &client,
                &updated,
                &format!("Comment {index} recorded while the watcher was stopped."),
            )
            .id
        })
        .collect();
    let resumed = Watch::spawn(
        &database,
        &client.project_id,
        watched["id"].as_str().unwrap(),
        Some(&second.to_string()),
    );
    let attach = resumed.next();
    assert_eq!(attach["event"].as_str(), Some("attach"));
    assert_eq!(attach["task_revision"].as_i64(), Some(4));
    assert_eq!(attach["status"].as_str(), Some("in_progress"));
    assert_eq!(attach["latest_comment_id"], json!(expected_ids.last()));
    assert_eq!(attach["comment_head_changed"], true);
    assert!(attach.to_string().len() < 512, "{attach}");

    let head: TaskCommentList = client
        .call(
            "list_task_comments",
            json!({"task_id": watched["id"], "page_size": 100}),
        )
        .unwrap();
    let older: TaskCommentList = client
        .call(
            "list_task_comments",
            json!({"task_id": watched["id"], "before_id": head.next_before_id, "page_size": 100}),
        )
        .unwrap();
    let recovered_ids: Vec<_> = head
        .comments
        .into_iter()
        .chain(older.comments)
        .take_while(|comment| comment.id != second)
        .map(|comment| comment.id)
        .collect();
    expected_ids.reverse();
    assert_eq!(recovered_ids, expected_ids);
}

#[test]
fn dashboard_comments_reach_an_open_watch_without_a_revision_change() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("watch.sqlite3");
    let client = Project::open(&database).unwrap();
    let watched = task(&client, "Watched task", None);
    let task_id = watched["id"].as_str().unwrap();
    let dashboard = Dashboard::start(&database);
    let watcher = Watch::spawn(&database, &client.project_id, task_id, None);
    let attach = watcher.next();
    assert!(attach["latest_comment_id"].is_null());
    assert_eq!(attach["comment_head_changed"], false);

    let path = format!(
        "/api/projects/{}/tasks/{task_id}/comments",
        client.project_id
    );
    let (status, comment) = dashboard.post(
        &path,
        &dashboard.token(),
        json!({"task_revision": 1, "body": "Dashboard comment."}),
    );
    assert_eq!(status, 201);
    let change = watcher.next();
    assert_eq!(change["latest_comment_id"], comment["id"]);
    assert_eq!(change["task_revision"], 1);
    assert_eq!(change["comment_head_changed"], true);
    assert!(change.get("body").is_none());

    let at_head = Watch::spawn(
        &database,
        &client.project_id,
        task_id,
        comment["id"].as_str(),
    );
    let attach = at_head.next();
    assert_eq!(attach["latest_comment_id"], comment["id"]);
    assert_eq!(attach["comment_head_changed"], false);
}

#[test]
fn watch_rejects_missing_or_unsupported_databases_and_foreign_cursors() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing.sqlite3");
    let output = watch_output(&missing, PROJECT_PLACEHOLDER, PROJECT_PLACEHOLDER, None);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("never creates the database"), "{stderr}");
    assert!(!missing.exists());

    let unsupported = directory.path().join("unsupported.sqlite3");
    let connection = rusqlite::Connection::open(&unsupported).unwrap();
    connection
        .execute_batch("CREATE TABLE probe (id INTEGER)")
        .unwrap();
    drop(connection);
    let output = watch_output(&unsupported, PROJECT_PLACEHOLDER, PROJECT_PLACEHOLDER, None);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unsupported database schema"), "{stderr}");

    let database = directory.path().join("valid.sqlite3");
    let client = Project::open(&database).unwrap();
    let watched = task(&client, "Watched task", None);
    let other = task(&client, "Other task", None);
    let foreign = comment(&client, &other, "Comment on another task.").id;
    let output = watch_output(
        &database,
        &client.project_id,
        watched["id"].as_str().unwrap(),
        Some(&foreign.to_string()),
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("must name a comment on the watched task"),
        "{stderr}"
    );

    let output = watch_output(
        &database,
        &client.project_id,
        watched["id"].as_str().unwrap(),
        Some("not-an-id"),
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("expected a canonical lowercase UUIDv7 or start"),
        "{stderr}"
    );

    let foreign_project: Value = client
        .call(
            "create_project",
            json!({"name": "Other project", "description": "Separate watch scope."}),
        )
        .unwrap();
    let output = watch_output(
        &database,
        foreign_project["id"].as_str().unwrap(),
        watched["id"].as_str().unwrap(),
        None,
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("was not found in project"), "{stderr}");
}
