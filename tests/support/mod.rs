//! A synchronous test facade over an actual child process and its MCP stdio transport.
//! No store calls or in-process server shortcuts: every operation crosses the wire.
// Each integration target uses a different subset of this shared facade.
#![allow(dead_code)]

pub mod dashboard;

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use dictum_mcp::model::*;
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient,
    model::{CallToolRequestParams, ClientConfig, ProtocolVersion},
    service::RunningService,
    transport::TokioChildProcess,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

/// Valid UUIDv7 placeholder used only while constructing typed scoped requests.
pub const PROJECT_PLACEHOLDER: &str = "00000000-0000-7000-8000-000000000000";

/// Translate the retired per-operation write shape used by tests into the current
/// consolidated `write_*` command. Tests that target the new shape pass `changes` or
/// `command` directly and are left unchanged.
pub fn translate_call(name: &str, input: Value) -> (String, Value) {
    match name {
        "create_project" => (
            "write_project".into(),
            json!({"command": {"create": input}}),
        ),
        "create_task" => ("write_task".into(), json!({"command": {"create": input}})),
        "create_source" => ("write_source".into(), json!({"command": {"create": input}})),
        "update_project" => (
            "write_project".into(),
            json!({"command": {"update": update_payload(input, &[])}}),
        ),
        "update_task" => (
            "write_task".into(),
            json!({"command": {"update": update_payload(
                input,
                &[
                    "title",
                    "problem_or_goal",
                    "design",
                    "acceptance_criteria",
                    "status",
                    "priority",
                    "context_source_ids",
                    "prerequisite_task_ids",
                    "completion_task_ids",
                ]
            )}}),
        ),
        "update_source" => (
            "write_source".into(),
            json!({"command": {"update": update_payload(
                input,
                &["name", "description", "context_policy"]
            )}}),
        ),
        "get_task_comment" => ("list_task_comments".into(), input),
        other => (other.into(), input),
    }
}

/// Non-nullable legacy fields treated null as omission; nullable fields keep the
/// explicit clear. List and required replacements reject null in the new contract.
fn update_payload(input: Value, null_omits: &[&str]) -> Value {
    let Value::Object(mut object) = input else {
        panic!("update input must be an object");
    };
    if object.contains_key("changes") {
        return Value::Object(object);
    }
    let mut changes = Vec::new();
    if let Some(edits) = object.remove("text_edits") {
        match edits {
            Value::Array(edits) => changes.extend(edits),
            other => changes.push(json!({"field": "text_edits", "new_value": other})),
        }
    }
    if let Some(edits) = object.remove("acceptance_criteria_edits") {
        match edits {
            Value::Array(edits) => {
                for edit in edits {
                    let Value::Object(mut edit) = edit else {
                        panic!("criterion edit must be an object");
                    };
                    if !edit.contains_key("field") {
                        edit.insert("field".into(), json!("acceptance_criteria"));
                    }
                    changes.push(Value::Object(edit));
                }
            }
            other => changes.push(json!({
                "field": "acceptance_criteria_edits",
                "new_value": other
            })),
        }
    }
    let mut common = serde_json::Map::new();
    for (key, value) in object {
        if matches!(
            key.as_str(),
            "project_id" | "task_id" | "source_id" | "expected_revision"
        ) {
            common.insert(key, value);
        } else if value.is_null() && null_omits.contains(&key.as_str()) {
            continue;
        } else {
            changes.push(json!({"field": key, "new_value": value}));
        }
    }
    common.insert("changes".into(), Value::Array(changes));
    Value::Object(common)
}

/// Task-selected response: the real MCP call must return non-null task and gates.
#[derive(Debug, Serialize, Deserialize)]
pub struct SelectedTaskContext {
    pub project: dictum_mcp::model::Project,
    pub task: Task,
    pub parent_task: Option<Task>,
    pub dependency_state: DependencyState,
    pub current_decisions: Vec<Decision>,
    pub sources: Vec<Source>,
    pub recent_comments: Vec<TaskComment>,
    pub latest_execution: Option<TaskComment>,
    pub latest_successful_execution: Option<TaskComment>,
}

pub struct Project {
    runtime: tokio::runtime::Runtime,
    client: Option<RunningService<RoleClient, ClientConfig>>,
    pub project_id: String,
}

impl Project {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_dictum-mcp"));
        command
            .env("DICTUM_DATABASE", path.as_ref())
            .env("TOKIO_WORKER_THREADS", "2");
        let client = runtime.block_on(async {
            let transport = TokioChildProcess::new(command)?;
            Ok::<_, anyhow::Error>(
                tokio::time::timeout(
                    Duration::from_secs(15),
                    ClientConfig::default().serve_with_lifecycle(
                        transport,
                        ClientLifecycleMode::Discover {
                            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                        },
                    ),
                )
                .await??,
            )
        })?;
        let mut project = Self {
            runtime,
            client: Some(client),
            project_id: String::new(),
        };
        let projects: ProjectList = project.raw_call("list_projects", json!({}))?;
        project.project_id = if let Some(existing) = projects.projects.first() {
            existing.id.to_string()
        } else {
            project
                .raw_call::<dictum_mcp::model::Project>(
                    "create_project",
                    json!({"name": "Test project", "description": "End-to-end test workspace"}),
                )?
                .id
                .to_string()
        };
        Ok(project)
    }

    pub fn call<T: DeserializeOwned>(&self, name: &str, input: impl Serialize) -> Result<T> {
        let mut input = serde_json::to_value(input)?;
        if !matches!(
            name,
            "create_project" | "list_projects" | "write_project" | "write_task" | "write_source"
        ) && input
            .get("project_id")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|id| id.is_empty() || id == PROJECT_PLACEHOLDER)
        {
            input["project_id"] = json!(self.project_id);
        }
        self.raw_call(name, input)
    }

    pub fn raw_call<T: DeserializeOwned>(&self, name: &str, input: impl Serialize) -> Result<T> {
        let input = serde_json::to_value(input)?;
        let (name, input) = translate_call(name, input);
        let request = CallToolRequestParams::new(name.clone()).with_arguments(
            input
                .as_object()
                .with_context(|| format!("{name} input must be an object"))?
                .clone(),
        );
        let client = self.client.as_ref().context("client already closed")?;
        let result = self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(15), client.call_tool(request)).await
        })??;
        ensure!(
            result.is_error != Some(true),
            "{name}: {:?}",
            result.content
        );
        Ok(serde_json::from_value(
            result
                .structured_content
                .context("missing structured result")?,
        )?)
    }

    pub fn create_task(&self, input: CreateTask) -> Result<Task> {
        self.call("create_task", input)
    }
    pub fn update_task(&self, input: impl Serialize) -> Result<Task> {
        self.call("update_task", input)
    }
    pub fn get_context(&self, task_id: impl Serialize) -> Result<SelectedTaskContext> {
        self.call("get_context", json!({"task_id": task_id}))
    }
    pub fn list_tasks(&self, input: ListTasks) -> Result<Vec<TaskSummary>> {
        Ok(self.call::<TaskList>("list_tasks", input)?.tasks)
    }
    pub fn create_source(&self, input: CreateSource) -> Result<Source> {
        self.call("create_source", input)
    }
    pub fn update_source(&self, input: impl Serialize) -> Result<Source> {
        self.call("update_source", input)
    }
    pub fn get_source(&self, source_id: impl Serialize) -> Result<Source> {
        self.call("get_source", json!({"source_id": source_id}))
    }
    pub fn list_sources(&self, input: ListSources) -> Result<Vec<SourceDescriptor>> {
        Ok(self.call::<SourceList>("list_sources", input)?.sources)
    }
    pub fn record_decision(&self, input: RecordDecision) -> Result<Decision> {
        self.call("record_decision", input)
    }
    pub fn list_decisions(&self, input: ListDecisions) -> Result<Vec<Decision>> {
        Ok(self
            .call::<DecisionList>("list_decisions", input)?
            .decisions)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = self.runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), client.cancel()).await
            });
        }
    }
}
