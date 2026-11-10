//! Exercise the actual binary over MCP stdio, not direct calls to server methods.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient, ServiceExt,
    model::{CallToolRequestParams, CallToolResult, ClientConfig, ProtocolVersion},
    service::RunningService,
    transport::TokioChildProcess,
};
use serde_json::{Value, json};

type Client = RunningService<RoleClient, ClientConfig>;

async fn connect(database: &Path, discover: bool) -> Result<Client> {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_dictum-mcp"));
    command.env("DICTUM_DATABASE", database).current_dir(
        database
            .parent()
            .context("database needs a project directory")?,
    );
    let transport = TokioChildProcess::new(command)?;
    if discover {
        Ok(ClientConfig::default()
            .serve_with_lifecycle(
                transport,
                ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                },
            )
            .await?)
    } else {
        Ok(ClientConfig::default().serve(transport).await?)
    }
}

fn assert_workflow_instructions(client: &Client) -> Result<()> {
    let server = client
        .peer_info()
        .context("expected server handshake info")?;
    let instructions = server
        .instructions
        .as_deref()
        .context("expected embedded workflow instructions")?;
    assert_eq!(instructions, include_str!("../WORKFLOW.md"));
    assert!(!instructions.trim().is_empty());
    assert!(instructions.chars().count() <= 2_000);
    Ok(())
}

async fn raw(client: &Client, name: &str, input: Value) -> Result<CallToolResult> {
    Ok(client
        .call_tool(
            CallToolRequestParams::new(name.to_owned()).with_arguments(
                input
                    .as_object()
                    .context("tool input must be object")?
                    .clone(),
            ),
        )
        .await?)
}

async fn call(client: &Client, name: &str, input: Value) -> Result<Value> {
    let result = raw(client, name, input).await?;
    ensure!(
        result.is_error != Some(true),
        "{name} failed: {:?}",
        result.content
    );
    result
        .structured_content
        .context("expected structured output")
}

async fn scoped_raw(
    client: &Client,
    project_id: &str,
    name: &str,
    mut input: Value,
) -> Result<CallToolResult> {
    input["project_id"] = json!(project_id);
    raw(client, name, input).await
}

async fn scoped_call(
    client: &Client,
    project_id: &str,
    name: &str,
    mut input: Value,
) -> Result<Value> {
    input["project_id"] = json!(project_id);
    call(client, name, input).await
}

fn assert_uuid_id_schema(schema: &Value, path: &str, array: bool) {
    if let Some(alternatives) = schema.get("anyOf").and_then(Value::as_array) {
        let non_null = alternatives
            .iter()
            .filter(|alternative| alternative["type"] != "null")
            .collect::<Vec<_>>();
        assert_eq!(non_null.len(), 1, "ambiguous ID schema at {path}: {schema}");
        assert_uuid_id_schema(non_null[0], path, array);
        return;
    }
    let expected_type = if array { "array" } else { "string" };
    match &schema["type"] {
        Value::String(kind) => assert_eq!(kind, expected_type, "{path}"),
        Value::Array(kinds) => {
            assert!(kinds.contains(&json!(expected_type)), "{path}: {schema}");
            assert!(
                kinds
                    .iter()
                    .all(|kind| kind == expected_type || kind == "null"),
                "{path}: {schema}"
            );
        }
        _ => panic!("missing explicit ID type at {path}: {schema}"),
    }
    if array {
        assert_uuid_id_schema(&schema["items"], &format!("{path}[]"), false);
    } else {
        assert_eq!(schema["format"], "uuid", "{path}");
        assert_eq!(schema["minLength"], 36, "{path}");
        assert_eq!(schema["maxLength"], 36, "{path}");
        assert_eq!(
            schema["pattern"],
            "^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$",
            "{path}"
        );
    }
}

/// Inspect the schemas discovered from the real process, including nested result
/// definitions, so references and pagination cannot silently return to integers.
fn assert_all_schema_ids_are_uuidv7(schema: &Value, path: &str) -> usize {
    let mut count = 0;
    match schema {
        Value::Object(object) => {
            if let Some(properties) = object.get("properties").and_then(Value::as_object) {
                for (name, property) in properties {
                    if name == "id" || name.ends_with("_id") || name.ends_with("_ids") {
                        assert_uuid_id_schema(
                            property,
                            &format!("{path}.{name}"),
                            name.ends_with("_ids"),
                        );
                        count += 1;
                    }
                }
            }
            for (name, value) in object {
                count += assert_all_schema_ids_are_uuidv7(value, &format!("{path}.{name}"));
            }
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                count += assert_all_schema_ids_are_uuidv7(value, &format!("{path}[{index}]"));
            }
        }
        _ => {}
    }
    count
}

async fn workflow(discover: bool) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("project.sqlite3");
    let client = connect(&database, discover).await?;
    assert_workflow_instructions(&client)?;

    let tools = client.list_all_tools().await?;
    let mut names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "create_project",
            "create_source",
            "create_task",
            "get_context",
            "get_source",
            "get_task_comment",
            "list_decisions",
            "list_projects",
            "list_sources",
            "list_task_comments",
            "list_tasks",
            "record_decision",
            "record_task_comment",
            "update_project",
            "update_source",
            "update_task",
        ]
    );
    for tool in &tools {
        assert!(
            tool.output_schema.is_some(),
            "missing output schema: {}",
            tool.name
        );
        let input = serde_json::to_value(&tool.input_schema)?;
        let output = serde_json::to_value(&tool.output_schema)?;
        let input_ids = assert_all_schema_ids_are_uuidv7(&input, &format!("{}.input", tool.name));
        let output_ids =
            assert_all_schema_ids_are_uuidv7(&output, &format!("{}.output", tool.name));
        assert!(
            output_ids > 0,
            "missing output identity schemas: {}",
            tool.name
        );
        if !matches!(tool.name.as_ref(), "create_project" | "list_projects") {
            assert!(
                input_ids > 0,
                "missing input identity schemas: {}",
                tool.name
            );
        }
        let required = tool.input_schema.get("required").and_then(Value::as_array);
        if matches!(
            tool.name.as_ref(),
            "update_project" | "update_task" | "update_source"
        ) {
            let edits = &input["properties"]["text_edits"];
            assert!(!required.unwrap().contains(&json!("text_edits")));
            assert_eq!(edits["type"], "array");
            let item = edits["items"]
                .get("$ref")
                .and_then(Value::as_str)
                .map(|reference| input.pointer(reference.strip_prefix('#').unwrap()).unwrap())
                .unwrap_or(&edits["items"]);
            assert_eq!(item["additionalProperties"], false);
            for field in ["field", "old_text", "new_text"] {
                assert!(item["required"].as_array().unwrap().contains(&json!(field)));
            }
            for field in ["old_text", "new_text"] {
                assert_eq!(item["properties"][field]["type"], "string");
            }
            let description = tool.description.as_deref().unwrap();
            assert!(description.contains("prefer text_edits"));
            assert!(description.contains("match exactly once"));
        }
        if tool.name == "update_task" {
            assert!(
                !required
                    .unwrap()
                    .contains(&json!("acceptance_criteria_edits"))
            );
            assert_eq!(
                input["properties"]["acceptance_criteria_edits"]["type"],
                "array"
            );
        }
        if matches!(
            tool.name.as_ref(),
            "create_task" | "create_source" | "record_decision"
        ) {
            assert!(
                !required.unwrap().contains(&json!("topics")),
                "topics should be optional: {}",
                tool.name
            );
            assert_eq!(
                tool.input_schema["properties"]["topics"]["default"],
                json!([])
            );
        }
        if matches!(
            tool.name.as_ref(),
            "create_task" | "create_source" | "record_decision" | "update_task" | "update_source"
        ) {
            let topics = &tool.input_schema["properties"]["topics"];
            assert_eq!(topics["type"], "array");
            assert_eq!(topics["items"]["type"], "string");
            assert!(topics.get("minItems").is_none_or(|minimum| minimum == 0));
        }
        if matches!(
            tool.name.as_ref(),
            "list_tasks" | "list_sources" | "list_decisions"
        ) {
            assert!(tool.input_schema["properties"].get("topic").is_some());
        }
        if matches!(tool.name.as_ref(), "create_project" | "list_projects") {
            assert!(
                !tool.input_schema["properties"]
                    .as_object()
                    .unwrap()
                    .contains_key("project_id")
            );
        } else {
            assert!(
                required.unwrap().contains(&json!("project_id")),
                "missing required scope: {}",
                tool.name
            );
            assert_eq!(
                tool.input_schema["properties"]["project_id"]["type"],
                "string"
            );
        }
    }
    for name in ["get_source", "get_context"] {
        let tool = tools.iter().find(|tool| tool.name == name).unwrap();
        assert!(
            tool.description
                .as_deref()
                .unwrap()
                .contains("If a Source action fails, warn the user.")
        );
    }
    for tool in &tools {
        for schema in [
            serde_json::to_value(&tool.input_schema)?,
            serde_json::to_value(&tool.output_schema)?,
        ] {
            let serialized = schema.to_string();
            for removed in [
                "\"snapshot\"",
                "\"latest_attempt\"",
                "\"action_due\"",
                "\"next_action_at\"",
                "\"ActionTrigger\"",
                "\"trigger\"",
            ] {
                assert!(
                    !serialized.contains(removed),
                    "removed source schema {removed} in {}",
                    tool.name
                );
            }
        }
    }
    let context_tool = tools
        .iter()
        .find(|tool| tool.name == "get_context")
        .unwrap();
    let context_required = context_tool.input_schema["required"].as_array().unwrap();
    assert_eq!(context_required, &vec![json!("project_id")]);
    assert!(
        context_tool.input_schema["properties"]
            .get("task_id")
            .is_some()
    );
    let project_update = tools
        .iter()
        .find(|tool| tool.name == "update_project")
        .unwrap();
    let project_schema = &project_update.input_schema;
    let required = project_schema["required"].as_array().unwrap();
    for field in ["project_id", "expected_revision"] {
        assert!(required.contains(&json!(field)));
    }
    for field in ["description", "promoted_decision_ids"] {
        assert!(!required.contains(&json!(field)));
    }
    assert_eq!(project_schema["additionalProperties"], false);
    assert_eq!(
        project_schema["properties"]["description"]["type"],
        "string"
    );
    assert_eq!(
        project_schema["properties"]["promoted_decision_ids"]["type"],
        "array"
    );
    assert_eq!(
        project_schema["properties"]["expected_revision"]["type"],
        "integer"
    );
    let project_output = serde_json::to_value(&project_update.output_schema).unwrap();
    for field in [
        "id",
        "name",
        "description",
        "promoted_decision_ids",
        "revision",
        "created_at",
        "updated_at",
    ] {
        assert!(
            project_output["required"]
                .as_array()
                .unwrap()
                .contains(&json!(field))
        );
    }
    let decision_tool = tools
        .iter()
        .find(|tool| tool.name == "record_decision")
        .unwrap();
    let decision_schema = &decision_tool.input_schema;
    assert!(
        !decision_schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("alternatives_rejected"))
    );
    assert!(
        decision_schema["properties"]["alternatives_rejected"]
            .to_string()
            .contains("null")
    );
    let decision_output = serde_json::to_value(&decision_tool.output_schema).unwrap();
    assert!(
        decision_output["properties"]
            .get("alternatives_rejected")
            .is_some()
    );
    let update_schema = &tools
        .iter()
        .find(|tool| tool.name == "update_source")
        .unwrap()
        .input_schema;
    let required = update_schema["required"].as_array().unwrap();
    assert!(required.contains(&json!("source_id")));
    assert!(required.contains(&json!("expected_revision")));
    assert!(!required.contains(&json!("action")));
    assert!(
        update_schema["properties"]["action"]
            .to_string()
            .contains("null")
    );
    let create_task_schema = &tools
        .iter()
        .find(|tool| tool.name == "create_task")
        .unwrap()
        .input_schema;
    assert!(
        !create_task_schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("kind"))
    );
    assert!(create_task_schema["properties"].get("kind").is_some());
    assert!(
        !create_task_schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("priority"))
    );
    assert_eq!(
        create_task_schema["properties"]["priority"]["default"],
        "medium"
    );
    let priority_property = &create_task_schema["properties"]["priority"];
    let schema_value = serde_json::to_value(create_task_schema).unwrap();
    let priority_schema = priority_property
        .get("$ref")
        .and_then(Value::as_str)
        .map(|reference| {
            schema_value
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap()
        })
        .unwrap_or(priority_property);
    assert_eq!(priority_schema["enum"], json!(["low", "medium", "high"]));

    assert!(
        create_task_schema["properties"]
            .get("trigger_event")
            .is_some()
    );
    let task_update_schema = &tools
        .iter()
        .find(|tool| tool.name == "update_task")
        .unwrap()
        .input_schema;
    assert!(task_update_schema["properties"].get("kind").is_none());
    assert!(task_update_schema["properties"].get("priority").is_some());
    assert!(
        !task_update_schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("priority"))
    );
    let list_schema = &tools
        .iter()
        .find(|tool| tool.name == "list_tasks")
        .unwrap()
        .input_schema;
    assert!(list_schema["properties"].get("priority").is_some());
    assert!(
        !list_schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("priority"))
    );

    assert!(
        task_update_schema["properties"]["trigger_event"]
            .to_string()
            .contains("null")
    );
    let result_schema = &tools
        .iter()
        .find(|tool| tool.name == "record_task_comment")
        .unwrap()
        .input_schema;
    for field in ["project_id", "task_id", "task_revision", "body"] {
        assert!(
            result_schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!(field))
        );
    }
    for field in ["execution_result", "reply_to_comment_id"] {
        assert!(result_schema["properties"].get(field).is_some());
        assert!(
            !result_schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!(field))
        );
    }
    for field in [
        "id",
        "recorded_at",
        "expected_revision",
        "outcome",
        "evidence",
        "author",
        "disposition",
    ] {
        assert!(result_schema["properties"].get(field).is_none());
    }
    for schema in [create_task_schema, task_update_schema, list_schema] {
        assert!(
            schema["properties"]["parent_task_id"]
                .to_string()
                .contains("null")
        );
    }
    let comment_get_schema = &tools
        .iter()
        .find(|tool| tool.name == "get_task_comment")
        .unwrap()
        .input_schema;
    assert!(
        comment_get_schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("comment_id"))
    );
    let history_schema = &tools
        .iter()
        .find(|tool| tool.name == "list_task_comments")
        .unwrap()
        .input_schema;
    assert!(
        history_schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("task_id"))
    );
    for field in ["page_size", "before_id", "has_execution_result"] {
        assert!(history_schema["properties"].get(field).is_some());
        assert!(
            !history_schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!(field))
        );
    }

    assert_eq!(
        call(&client, "list_projects", json!({})).await?["projects"],
        json!([])
    );
    let project = call(
        &client,
        "create_project",
        json!({"name": "Workflow", "description": "A persisted project"}),
    )
    .await?;
    let project_id = project["id"].as_str().unwrap().to_owned();
    let connection = rusqlite::Connection::open(&database)?;
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    assert_eq!(version, 17);
    let tables = connection
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        tables,
        [
            "decision_topics",
            "decisions",
            "project_promoted_decisions",
            "projects",
            "source_topics",
            "sources",
            "task_comment_sources",
            "task_comments",
            "task_context_sources",
            "task_dependencies",
            "task_topics",
            "tasks",
            "topics",
        ]
    );
    let source_columns = connection
        .prepare("SELECT name FROM pragma_table_info('sources') ORDER BY cid")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        source_columns,
        [
            "id",
            "project_id",
            "name",
            "description",
            "content",
            "locator",
            "context_policy",
            "action",
            "revision",
            "created_at",
            "updated_at"
        ]
    );
    let result_columns = connection
        .prepare("SELECT name FROM pragma_table_info('task_comments') ORDER BY cid")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        result_columns,
        [
            "id",
            "project_id",
            "task_id",
            "task_revision",
            "body",
            "reply_to_comment_id",
            "outcome",
            "recorded_at",
        ]
    );
    let alternative_column: (String, i64) = connection.query_row(
        "SELECT type, \"notnull\" FROM pragma_table_info('decisions') WHERE name = 'alternatives_rejected'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(alternative_column, ("TEXT".to_owned(), 0));
    let priority_column: (String, i64, String) = connection.query_row(
        "SELECT type, \"notnull\", dflt_value FROM pragma_table_info('tasks') WHERE name = 'priority'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(
        priority_column,
        ("TEXT".to_owned(), 1, "'medium'".to_owned())
    );
    drop(connection);
    let full_content = format!(
        "# Project conventions\n{}\nEND",
        "完整 context\n".repeat(4000)
    );
    let inline = scoped_call(
        &client,
        &project_id,
        "create_source",
        json!({"topics": ["Project workflow"],
            "name": "Working conventions", "description": "Read for every task",
            "content": full_content, "context_policy": "always"
        }),
    )
    .await?;
    let external = scoped_call(
        &client,
        &project_id,
        "create_source",
        json!({"topics": ["Project workflow"],
            "name": "Team channel", "description": "Recent project decisions and blockers",
            "locator": "slack://workspace/project-channel",
            "action": {"instruction": "Read current project-relevant messages"}
        }),
    )
    .await?;
    assert_eq!(
        external["action"],
        json!({"instruction": "Read current project-relevant messages"})
    );
    for field in ["snapshot", "latest_attempt", "action_due", "next_action_at"] {
        assert!(external.get(field).is_none());
    }

    for (name, input) in [
        (
            "create_source",
            json!({"name": "Obsolete trigger", "description": "Must reject old action fields", "locator": "https://example.test/source", "action": {"instruction": "Read", "trigger": {"kind": "manual"}}}),
        ),
        (
            "update_source",
            json!({"source_id": external["id"], "expected_revision": external["revision"], "action": {"instruction": "Read", "trigger": {"kind": "interval", "every_minutes": 60}}}),
        ),
        ("list_sources", json!({"action_due": true})),
    ] {
        assert_eq!(
            scoped_raw(&client, &project_id, name, input)
                .await?
                .is_error,
            Some(true)
        );
    }
    let decision = scoped_call(
        &client,
        &project_id,
        "record_decision",
        json!({"topics": ["Project workflow"],
            "statement": "Explicit project IDs scope durable records",
            "rationale": "Share one local database safely",
            "alternatives_rejected": "- **Implicit selection**: concurrent clients could use the wrong project."
        }),
    )
    .await?;
    assert!(decision["created_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        decision["alternatives_rejected"],
        "- **Implicit selection**: concurrent clients could use the wrong project."
    );
    let decisions = scoped_call(&client, &project_id, "list_decisions", json!({})).await?;
    assert_eq!(decisions["decisions"], json!([decision]));

    let defaults_project = call(
        &client,
        "create_project",
        json!({"name": "Decision defaults", "description": "Nullable alternatives remain optional"}),
    )
    .await?;
    let defaults_id = defaults_project["id"].as_str().unwrap();
    for (index, alternatives) in [None, Some(Value::Null), Some(json!("")), Some(json!(" \n"))]
        .into_iter()
        .enumerate()
    {
        let expected = alternatives.clone().unwrap_or(Value::Null);
        let mut input = json!({"topics": ["Project workflow"],
            "statement": format!("Default variant {index}"),
            "rationale": "Do not invent rejected alternatives."
        });
        if let Some(value) = alternatives {
            input["alternatives_rejected"] = value;
        }
        let stored = scoped_call(&client, defaults_id, "record_decision", input).await?;
        assert!(stored.get("alternatives_rejected").is_some());
        assert_eq!(stored["alternatives_rejected"], expected);
        let listed = scoped_call(&client, defaults_id, "list_decisions", json!({})).await?;
        assert_eq!(
            listed["decisions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == stored["id"])
                .unwrap(),
            &stored
        );
    }

    let verification = scoped_call(
        &client,
        &project_id,
        "create_task",
        json!({"topics": ["Project workflow"],
            "title": "Verify implementation", "problem_or_goal": "Prove the feature works",
            "design": "Implement and run the end-to-end scenario against the final change",
            "acceptance_criteria": ["Record code revision, command, and outcome"]
        }),
    )
    .await?;
    let task = scoped_call(
        &client,
        &project_id,
        "create_task",
        json!({"topics": ["Project workflow"],
            "title": "Implement feature", "problem_or_goal": "Build a working feature",
            "design": "Use conventions and channel context; write a result document",
            "acceptance_criteria": ["Behavior matches the design", "Verification task done"],
            "context_source_ids": [external["id"]], "completion_task_ids": [verification["id"]]
        }),
    )
    .await?;
    assert_eq!(verification["priority"], "medium");
    assert_eq!(task["priority"], "medium");
    let tasks = scoped_call(
        &client,
        &project_id,
        "list_tasks",
        json!({"ready_to_start": true}),
    )
    .await?;
    assert_eq!(tasks["tasks"].as_array().unwrap().len(), 2);
    assert!(
        tasks["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|task| task["priority"] == "medium")
    );
    let context = scoped_call(
        &client,
        &project_id,
        "get_context",
        json!({"task_id": task["id"]}),
    )
    .await?;
    assert_eq!(context["task"]["priority"], "medium");
    assert_eq!(context["current_decisions"], json!([decision]));
    let sources = context["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    for source in sources {
        for removed in ["snapshot", "latest_attempt", "action_due", "next_action_at"] {
            assert!(source.get(removed).is_none());
        }
    }
    assert_eq!(
        sources
            .iter()
            .find(|source| source["id"] == inline["id"])
            .unwrap()["content"],
        full_content
    );
    assert_eq!(
        context["dependency_state"]["unmet_completion_task_ids"],
        json!([verification["id"]])
    );

    let running = scoped_call(
        &client,
        &project_id,
        "update_task",
        json!({
            "task_id": task["id"], "expected_revision": task["revision"], "status": "in_progress"
        }),
    )
    .await?;
    let rejected = scoped_raw(
        &client,
        &project_id,
        "update_task",
        json!({
            "task_id": task["id"], "expected_revision": running["revision"], "status": "done"
        }),
    )
    .await?;
    assert_eq!(rejected.is_error, Some(true));

    let edited = scoped_call(&client, &project_id, "update_source", json!({
        "source_id": external["id"], "expected_revision": external["revision"], "description": "Project team context"
    })).await?;
    assert_eq!(edited["action"], external["action"]);
    let expanded = scoped_call(
        &client,
        &project_id,
        "get_source",
        json!({"source_id": external["id"]}),
    )
    .await?;
    assert_eq!(expanded["revision"], edited["revision"]);
    let descriptors = scoped_call(
        &client,
        &project_id,
        "list_sources",
        json!({"task_id": task["id"]}),
    )
    .await?;
    assert_eq!(descriptors["sources"].as_array().unwrap().len(), 1);
    assert!(descriptors["sources"][0].get("content").is_none());

    let output = scoped_call(&client, &project_id, "create_source", json!({"topics": ["Project workflow"],
        "name": "Verification report", "description": "Result and evidence for implemented feature", "content": "Revision demo-123; command cargo test; all passed."
    })).await?;
    let verification_result = scoped_call(&client, &project_id, "record_task_comment", json!({"task_id": verification["id"], "task_revision": verification["revision"], "body": "Tested demo-123 with cargo test; all passed (test fixture evidence)", "execution_result": {"outcome": "success", "output_source_ids": [output["id"]]}})).await?;
    scoped_call(&client, &project_id, "update_task", json!({
        "task_id": verification["id"], "expected_revision": verification_result["task_revision"], "status": "done"
    })).await?;
    let feature_result = scoped_call(
        &client,
        &project_id,
        "record_task_comment",
        json!({"task_id": task["id"], "task_revision": running["revision"], "body": "Implemented and verified by the completed verification task", "execution_result": {"outcome": "success", "output_source_ids": [output["id"]]}}),
    )
    .await?;
    let completed = scoped_call(&client, &project_id, "update_task", json!({
        "task_id": task["id"], "expected_revision": feature_result["task_revision"], "status": "done"
    })).await?;
    assert_eq!(completed["status"], "done");
    let conflict = scoped_raw(&client, &project_id, "update_task", json!({
        "task_id": task["id"], "expected_revision": running["revision"], "progress": "stale write"
    })).await?;
    assert_eq!(conflict.is_error, Some(true));
    client.cancel().await?;

    // A new process discovers the same durable project ID.
    let restarted = connect(&database, discover).await?;
    assert_workflow_instructions(&restarted)?;
    let persisted = scoped_call(
        &restarted,
        &project_id,
        "get_context",
        json!({"task_id": task["id"]}),
    )
    .await?;
    assert_eq!(persisted["task"]["status"], "done");
    assert_eq!(persisted["task"]["priority"], "medium");
    assert_eq!(persisted["task"]["revision"], completed["revision"]);
    assert_eq!(
        persisted["latest_execution"]["execution_result"]["output_source_ids"],
        json!([output["id"]])
    );
    assert_eq!(persisted["sources"].as_array().unwrap().len(), 2);
    assert_eq!(persisted["current_decisions"], json!([decision]));
    restarted.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn mcp_stdio_discovery_lifecycle() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(45), workflow(true)).await?
}

#[tokio::test]
async fn mcp_stdio_initialize_lifecycle() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(45), workflow(false)).await?
}
