//! Transactional, project-scoped SQLite storage. The database holds reported work, not a scheduler.

use crate::{
    event::{
        AppliedCriterionEdit, AppliedTextEdit, CommentSnapshot, DecisionSnapshot, EVENT_VERSION,
        EventType, ProjectBaseline, ProjectPayload, ProjectSnapshot, SourcePayload, SourceSnapshot,
        TaskPayload, TaskSnapshot, TopicAllocation,
    },
    id::new_id,
    model::*,
};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, types::ValueRef};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) const SCHEMA_VERSION: i64 = 18;
const IMPORT_SCHEMA_VERSION: i64 = 17;
pub(crate) const APPLICATION_ID: i64 = 0x4449_4354; // DICT
const SCHEMA: &str = include_str!("schema.sql");

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("filesystem error: {0}")]
    Io(#[from] std::io::Error),
    #[error("stored data error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("project {0} was not found")]
    ProjectNotFound(Id),
    #[error("{entity} {id} was not found in this project")]
    NotFound { entity: &'static str, id: Id },
    #[error(
        "{entity} {id} revision conflict: expected {expected}, found {actual}; reread before retrying"
    )]
    RevisionConflict {
        entity: &'static str,
        id: Id,
        expected: i64,
        actual: i64,
    },
    #[error(
        "unsupported database schema (version {version}, application ID {application_id}); expected schema version {expected}; preserve the existing file"
    )]
    UnsupportedSchema {
        version: i64,
        application_id: i64,
        expected: i64,
    },
}
pub type StoreResult<T> = Result<T, StoreError>;

/// Connections are short lived; clones share the same on-disk database, not a connection.
#[derive(Debug, Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            return invalid("database path must identify an on-disk file");
        }
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let store = Self { path };
        store.initialize()?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn initialize(&self) -> StoreResult<()> {
        let mut connection = self.connect()?;
        // Inspect before persistent pragmas or DDL; serialize empty-file initialization too.
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = transaction.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let application_id: i64 =
            transaction.pragma_query_value(None, "application_id", |r| r.get(0))?;
        let objects: i64 = transaction.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
            [],
            |r| r.get(0),
        )?;
        if version == 0 && application_id == 0 && objects == 0 {
            transaction.execute_batch(SCHEMA)?;
            transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        } else if version != SCHEMA_VERSION || application_id != APPLICATION_ID {
            return Err(StoreError::UnsupportedSchema {
                version,
                application_id,
                expected: SCHEMA_VERSION,
            });
        }
        transaction.commit()?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        Ok(())
    }

    fn connect(&self) -> StoreResult<Connection> {
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        Ok(connection)
    }

    pub fn write_project(&self, input: WriteProject) -> StoreResult<Project> {
        match input.command {
            WriteProjectCommand::Create(input) => self.create_project(input),
            WriteProjectCommand::Update(input) => self.update_project(input),
        }
    }

    fn create_project(&self, input: CreateProject) -> StoreResult<Project> {
        required(&input.name, "name")?;
        required(&input.description, "description")?;
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = timestamp(Utc::now());
        let project = ProjectSnapshot {
            id: new_id(&transaction)?,
            name: input.name,
            description: input.description,
            promoted_decision_ids: vec![],
            revision: 1,
            created_at: now.clone(),
            updated_at: now,
        };
        let payload = ProjectPayload {
            project,
            text_edits: vec![],
        };
        apply_and_record(
            &transaction,
            payload.project.id,
            EventType::ProjectCreated,
            payload.project.id,
            &payload,
        )?;
        let result = project_by_id(&transaction, payload.project.id)?;
        transaction.commit()?;
        Ok(result)
    }

    pub fn list_projects(&self, input: ListProjects) -> StoreResult<Vec<Project>> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        let query = input.query.as_deref().map(str::to_lowercase);
        let projects = {
            let mut statement =
                transaction.prepare("SELECT * FROM projects ORDER BY created_at, id")?;
            statement
                .query_map([], map_project)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut projects: Vec<_> = projects
            .into_iter()
            .filter(|project| {
                query.as_ref().is_none_or(|query| {
                    project.name.to_lowercase().contains(query)
                        || project.description.to_lowercase().contains(query)
                })
            })
            .collect();
        for project in &mut projects {
            project.topics = project_topics(&transaction, &project.id)?;
            project.promoted_decision_ids =
                project_promoted_decision_ids(&transaction, &project.id)?;
        }
        transaction.commit()?;
        Ok(projects)
    }

    fn update_project(&self, input: UpdateProject) -> StoreResult<Project> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let project = project_by_id(&transaction, input.project_id)?;
        check_revision(
            "project",
            project.id,
            input.expected_revision,
            project.revision,
        )?;
        let mut description = project.description.clone();
        let mut promoted_decision_ids = project.promoted_decision_ids.clone();
        let mut text_edits = Vec::new();
        let mut seen = BTreeMap::new();
        for change in &input.changes {
            match change {
                ProjectChange::Description {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "description")?;
                    } else {
                        typed_change(&mut seen, "description")?;
                    }
                    apply_required_text(
                        &mut description,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_deref(),
                        new_value.as_deref(),
                        "description",
                        &mut text_edits,
                    )?;
                }
                ProjectChange::PromotedDecisionIds {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "promoted_decision_ids")?;
                    if old_value
                        .as_ref()
                        .is_some_and(|old| old != &promoted_decision_ids)
                    {
                        return invalid(
                            "promoted_decision_ids old_value does not match the current order",
                        );
                    }
                    promoted_decision_ids =
                        resolve_promoted_decisions(&transaction, &project.id, new_value)?;
                }
            }
        }
        required(&description, "description")?;
        let payload = ProjectPayload {
            project: ProjectSnapshot {
                id: project.id,
                name: project.name,
                description,
                promoted_decision_ids,
                revision: project.revision + 1,
                created_at: project.created_at,
                updated_at: timestamp(Utc::now()),
            },
            text_edits,
        };
        apply_and_record(
            &transaction,
            project.id,
            EventType::ProjectUpdated,
            project.id,
            &payload,
        )?;
        let result = project_by_id(&transaction, project.id)?;
        transaction.commit()?;
        Ok(result)
    }

    pub fn write_task(&self, input: WriteTask) -> StoreResult<Task> {
        match input.command {
            WriteTaskCommand::Create(input) => self.create_task(*input),
            WriteTaskCommand::Update(input) => self.update_task(input),
        }
    }

    fn create_task(&self, input: CreateTask) -> StoreResult<Task> {
        validate_brief(
            &input.title,
            &input.problem_or_goal,
            &input.design,
            &input.acceptance_criteria,
        )?;
        let status = match input.kind {
            TaskKind::OneTime => TaskStatus::Todo,
            TaskKind::Recurring => TaskStatus::Active,
        };
        validate_task_lifecycle(input.kind, status, input.trigger_event.as_deref())?;
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project(&transaction, &input.project_id)?;
        validate_parent(
            &transaction,
            &input.project_id,
            None,
            input.kind,
            input.parent_task_id,
        )?;
        for &source_id in &input.context_source_ids {
            ensure_exists(&transaction, &input.project_id, "source", source_id)?;
        }
        let now = timestamp(Utc::now());
        let id = new_id(&transaction)?;
        validate_dependency_ids(
            &transaction,
            &input.project_id,
            id,
            input
                .prerequisite_task_ids
                .iter()
                .chain(&input.completion_task_ids),
        )?;
        let payload = TaskPayload {
            task: TaskSnapshot {
                id,
                project_id: input.project_id,
                parent_task_id: input.parent_task_id,
                kind: input.kind,
                priority: input.priority,
                trigger_event: input.trigger_event,
                title: input.title,
                problem_or_goal: input.problem_or_goal,
                design: input.design,
                acceptance_criteria: input.acceptance_criteria,
                alternatives_rejected: input.alternatives_rejected,
                status,
                progress: None,
                revision: 1,
                created_at: now.clone(),
                updated_at: now,
                topics: resolve_topics(&transaction, &input.project_id, &input.topics)?,
                context_source_ids: sorted_ids(&input.context_source_ids),
                prerequisite_task_ids: sorted_ids(&input.prerequisite_task_ids),
                completion_task_ids: sorted_ids(&input.completion_task_ids),
            },
            text_edits: vec![],
            criterion_edits: vec![],
        };
        apply_and_record(
            &transaction,
            input.project_id,
            EventType::TaskCreated,
            id,
            &payload,
        )?;
        reject_cycle(&transaction, &input.project_id, id)?;
        let task = task_by_id(&transaction, &input.project_id, id)?;
        transaction.commit()?;
        Ok(task)
    }

    pub fn list_tasks(&self, input: ListTasks) -> StoreResult<Vec<TaskSummary>> {
        let topic = input.topic.as_deref().map(topic_key).transpose()?;
        if let Some(label) = &input.trigger_event {
            required(label, "trigger_event")?;
        }
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        ensure_project(&transaction, &input.project_id)?;
        if let Some(Some(parent_id)) = input.parent_task_id {
            ensure_exists(&transaction, &input.project_id, "task", parent_id)?;
        }
        let ids = {
            let mut statement = transaction.prepare(
                "SELECT id FROM tasks WHERE project_id=?1 AND (?2 IS NULL OR priority=?2) AND (?3 IS NULL OR EXISTS(SELECT 1 FROM task_topics link JOIN topics topic ON topic.id=link.topic_id AND topic.project_id=link.project_id WHERE link.task_id=tasks.id AND link.project_id=?1 AND topic.name_key=?3)) ORDER BY CASE priority WHEN 'high' THEN 0 WHEN 'medium' THEN 1 WHEN 'low' THEN 2 END, id",
            )?;
            statement
                .query_map(
                    params![input.project_id, input.priority.map(priority_name), topic],
                    |row| row.get(0),
                )?
                .collect::<rusqlite::Result<Vec<Id>>>()?
        };
        let query = input.query.as_deref().map(str::to_lowercase);
        let mut result = Vec::new();
        for id in ids {
            let task = task_by_id(&transaction, &input.project_id, id)?;
            if input
                .parent_task_id
                .is_some_and(|parent_id| task.parent_task_id != parent_id)
            {
                continue;
            }
            if input.kind.is_some_and(|kind| kind != task.kind)
                || input
                    .trigger_event
                    .as_ref()
                    .is_some_and(|label| task.trigger_event.as_ref() != Some(label))
            {
                continue;
            }
            if input.status.is_some_and(|status| status != task.status) {
                continue;
            }
            if query.as_ref().is_some_and(|query| {
                ![
                    task.title.as_str(),
                    task.problem_or_goal.as_str(),
                    task.design.as_str(),
                ]
                .iter()
                .any(|value| value.to_lowercase().contains(query))
                    && !task
                        .acceptance_criteria
                        .iter()
                        .any(|value| value.to_lowercase().contains(query))
            }) {
                continue;
            }
            let dependency_state = dependency_state(&transaction, &task)?;
            if input
                .ready_to_start
                .is_some_and(|ready| ready != dependency_state.ready_to_start)
            {
                continue;
            }
            result.push(TaskSummary {
                project_id: task.project_id,
                topics: task.topics,
                kind: task.kind,
                priority: task.priority,
                trigger_event: task.trigger_event,
                id: task.id,
                title: task.title,
                status: task.status,
                progress: task.progress,
                dependency_state,
                revision: task.revision,
                updated_at: task.updated_at,
            });
        }
        transaction.commit()?;
        Ok(result)
    }

    pub fn get_context(&self, project_id: &Id, task_id: Option<Id>) -> StoreResult<Context> {
        let mut connection = self.connect()?;
        // All components belong to the same read snapshot across concurrent writers.
        let transaction = connection.transaction()?;
        ensure_project(&transaction, project_id)?;
        let mut project = transaction.query_row(
            "SELECT * FROM projects WHERE id=?1",
            [project_id],
            map_project,
        )?;
        project.topics = project_topics(&transaction, project_id)?;
        project.promoted_decision_ids = project_promoted_decision_ids(&transaction, project_id)?;
        let task = task_id
            .map(|id| task_by_id(&transaction, project_id, id))
            .transpose()?;
        let dependency_state = task
            .as_ref()
            .map(|task| dependency_state(&transaction, task))
            .transpose()?;
        let source_ids = {
            let mut statement = transaction.prepare("SELECT id FROM sources WHERE project_id=?2 AND (context_policy = 'always' OR id IN (SELECT source_id FROM task_context_sources WHERE task_id = ?1 AND project_id=?2)) ORDER BY id")?;
            statement
                .query_map(params![task_id, project_id], |row| row.get::<_, Id>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let sources = source_ids
            .into_iter()
            .map(|id| source_by_id(&transaction, project_id, id))
            .collect::<StoreResult<Vec<_>>>()?;
        let current_decisions = current_decisions(&transaction, project_id)?;
        let promoted_decisions = promoted_decisions(&transaction, &project)?;
        let parent_task = task
            .as_ref()
            .and_then(|task| task.parent_task_id)
            .map(|id| task_by_id(&transaction, project_id, id))
            .transpose()?;
        let (recent_comments, latest_execution, latest_successful_execution) =
            if let Some(task_id) = task_id {
                (
                    task_comments(&transaction, project_id, task_id, None, None, 10)?,
                    latest_task_execution(&transaction, project_id, task_id, false)?,
                    latest_task_execution(&transaction, project_id, task_id, true)?,
                )
            } else {
                (Vec::new(), None, None)
            };
        let result = Context {
            project: ContextProject {
                project,
                promoted_decisions,
            },
            task,
            parent_task,
            dependency_state,
            current_decisions,
            sources,
            recent_comments,
            latest_execution,
            latest_successful_execution,
        };
        transaction.commit()?;
        Ok(result)
    }

    fn update_task(&self, input: UpdateTask) -> StoreResult<Task> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project(&transaction, &input.project_id)?;
        let task = task_by_id(&transaction, &input.project_id, input.task_id)?;
        check_revision("task", task.id, input.expected_revision, task.revision)?;
        let previous_status = task.status;
        let mut draft = task_snapshot(&task);
        let mut text_edits = Vec::new();
        let mut criterion_edits = Vec::new();
        let mut seen = BTreeMap::new();
        let mut criteria_replaced = false;
        let mut criterion_edited = false;
        for change in &input.changes {
            match change {
                TaskChange::Title {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "title")?;
                    } else {
                        typed_change(&mut seen, "title")?;
                    }
                    apply_required_text(
                        &mut draft.title,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_deref(),
                        new_value.as_deref(),
                        "title",
                        &mut text_edits,
                    )?;
                }
                TaskChange::ProblemOrGoal {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "problem_or_goal")?;
                    } else {
                        typed_change(&mut seen, "problem_or_goal")?;
                    }
                    apply_required_text(
                        &mut draft.problem_or_goal,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_deref(),
                        new_value.as_deref(),
                        "problem_or_goal",
                        &mut text_edits,
                    )?;
                }
                TaskChange::Design {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "design")?;
                    } else {
                        typed_change(&mut seen, "design")?;
                    }
                    apply_required_text(
                        &mut draft.design,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_deref(),
                        new_value.as_deref(),
                        "design",
                        &mut text_edits,
                    )?;
                }
                TaskChange::AlternativesRejected {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "alternatives_rejected")?;
                    } else {
                        typed_change(&mut seen, "alternatives_rejected")?;
                    }
                    apply_nullable_text(
                        &mut draft.alternatives_rejected,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_ref().map(|value| value.as_deref()),
                        new_value.as_ref().map(|value| value.as_deref()),
                        "alternatives_rejected",
                        &mut text_edits,
                    )?;
                }
                TaskChange::Progress {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "progress")?;
                    } else {
                        typed_change(&mut seen, "progress")?;
                    }
                    apply_nullable_text(
                        &mut draft.progress,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_ref().map(|value| value.as_deref()),
                        new_value.as_ref().map(|value| value.as_deref()),
                        "progress",
                        &mut text_edits,
                    )?;
                }
                TaskChange::TriggerEvent {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if draft.kind != TaskKind::Recurring {
                        return invalid("trigger_event is only supported for recurring tasks");
                    }
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "trigger_event")?;
                    } else {
                        typed_change(&mut seen, "trigger_event")?;
                    }
                    apply_nullable_text(
                        &mut draft.trigger_event,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_ref().map(|value| value.as_deref()),
                        new_value.as_ref().map(|value| value.as_deref()),
                        "trigger_event",
                        &mut text_edits,
                    )?;
                }
                TaskChange::AcceptanceCriteria {
                    index,
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if let Some(index) = index {
                        if criteria_replaced {
                            return invalid(
                                "cannot combine acceptance_criteria replacement with indexed edits",
                            );
                        }
                        if old_value.is_some() || new_value.is_some() {
                            return invalid(
                                "indexed acceptance_criteria edits cannot include old_value or new_value",
                            );
                        }
                        let criterion = draft.acceptance_criteria.get_mut(*index).ok_or_else(
                            || {
                                StoreError::Validation(format!(
                                    "acceptance_criteria index {index} does not identify an existing criterion"
                                ))
                            },
                        )?;
                        let edit = apply_snippet(
                            criterion,
                            required_text(old_text.as_deref(), "acceptance_criteria old_text")?,
                            required_text(new_text.as_deref(), "acceptance_criteria new_text")?,
                            &format!("acceptance_criteria[{index}]"),
                        )?;
                        criterion_edited = true;
                        criterion_edits.push(AppliedCriterionEdit {
                            index: *index,
                            start: edit.start,
                            end: edit.end,
                            old_text: edit.old_text,
                            new_text: edit.new_text,
                        });
                    } else {
                        if criterion_edited {
                            return invalid(
                                "cannot combine indexed acceptance_criteria edits with a replacement",
                            );
                        }
                        if criteria_replaced {
                            return invalid(
                                "changes may contain only one acceptance_criteria replacement",
                            );
                        }
                        if old_text.is_some() || new_text.is_some() {
                            return invalid(
                                "acceptance_criteria replacement cannot include old_text or new_text",
                            );
                        }
                        let new_value = new_value.as_ref().ok_or_else(|| {
                            StoreError::Validation(
                                "acceptance_criteria replacement requires new_value".into(),
                            )
                        })?;
                        if old_value
                            .as_ref()
                            .is_some_and(|old| old != &draft.acceptance_criteria)
                        {
                            return invalid(
                                "acceptance_criteria old_value does not match the current criteria",
                            );
                        }
                        draft.acceptance_criteria = new_value.clone();
                        criteria_replaced = true;
                    }
                }
                TaskChange::Status {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "status")?;
                    if old_value.is_some_and(|old| draft.status != old) {
                        return invalid("status old_value does not match the current status");
                    }
                    draft.status = *new_value;
                }
                TaskChange::Priority {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "priority")?;
                    if old_value.is_some_and(|old| draft.priority != old) {
                        return invalid("priority old_value does not match the current priority");
                    }
                    draft.priority = *new_value;
                }
                TaskChange::ParentTaskId {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "parent_task_id")?;
                    if old_value
                        .as_ref()
                        .is_some_and(|old| draft.parent_task_id != *old)
                    {
                        return invalid(
                            "parent_task_id old_value does not match the current parent",
                        );
                    }
                    draft.parent_task_id = *new_value.as_ref().ok_or_else(|| {
                        StoreError::Validation("parent_task_id new_value is required".into())
                    })?;
                }
                TaskChange::Topics {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "topics")?;
                    if old_value
                        .as_ref()
                        .is_some_and(|old| !same_topic_names(&draft.topics, old))
                    {
                        return invalid("topics old_value does not match the current membership");
                    }
                    draft.topics = resolve_topics(&transaction, &input.project_id, new_value)?;
                }
                TaskChange::ContextSourceIds {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "context_source_ids")?;
                    if old_value
                        .as_ref()
                        .is_some_and(|old| sorted_ids(old) != draft.context_source_ids)
                    {
                        return invalid(
                            "context_source_ids old_value does not match the current links",
                        );
                    }
                    for &id in new_value {
                        ensure_exists(&transaction, &input.project_id, "source", id)?;
                    }
                    draft.context_source_ids = sorted_ids(new_value);
                }
                TaskChange::PrerequisiteTaskIds {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "prerequisite_task_ids")?;
                    if old_value
                        .as_ref()
                        .is_some_and(|old| sorted_ids(old) != draft.prerequisite_task_ids)
                    {
                        return invalid(
                            "prerequisite_task_ids old_value does not match the current links",
                        );
                    }
                    validate_dependency_ids(
                        &transaction,
                        &input.project_id,
                        task.id,
                        new_value.iter(),
                    )?;
                    draft.prerequisite_task_ids = sorted_ids(new_value);
                }
                TaskChange::CompletionTaskIds {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "completion_task_ids")?;
                    if old_value
                        .as_ref()
                        .is_some_and(|old| sorted_ids(old) != draft.completion_task_ids)
                    {
                        return invalid(
                            "completion_task_ids old_value does not match the current links",
                        );
                    }
                    validate_dependency_ids(
                        &transaction,
                        &input.project_id,
                        task.id,
                        new_value.iter(),
                    )?;
                    draft.completion_task_ids = sorted_ids(new_value);
                }
            }
        }
        validate_parent(
            &transaction,
            &input.project_id,
            Some(task.id),
            task.kind,
            draft.parent_task_id,
        )?;
        validate_brief(
            &draft.title,
            &draft.problem_or_goal,
            &draft.design,
            &draft.acceptance_criteria,
        )?;
        validate_task_lifecycle(draft.kind, draft.status, draft.trigger_event.as_deref())?;
        draft.revision = task.revision + 1;
        draft.updated_at = timestamp(Utc::now());
        let payload = TaskPayload {
            task: draft,
            text_edits,
            criterion_edits,
        };
        apply_and_record(
            &transaction,
            input.project_id,
            EventType::TaskUpdated,
            task.id,
            &payload,
        )?;
        reject_cycle(&transaction, &input.project_id, task.id)?;
        let projected = task_by_id(&transaction, &input.project_id, task.id)?;
        let state = dependency_state(&transaction, &projected)?;
        if projected.status == TaskStatus::InProgress
            && previous_status != TaskStatus::InProgress
            && !state.unmet_prerequisite_task_ids.is_empty()
        {
            return invalid(format!(
                "cannot start task while prerequisite tasks are unfinished: {:?}",
                state.unmet_prerequisite_task_ids
            ));
        }
        if projected.status == TaskStatus::Done {
            let has_success: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_comments WHERE project_id=?1 AND task_id=?2 AND outcome IN ('success', 'no_change'))",
                params![input.project_id, projected.id],
                |row| row.get(0),
            )?;
            if !has_success {
                return invalid(
                    "cannot finish task without a successful execution result; append success or no_change with record_task_comment",
                );
            }
            if !state.unmet_prerequisite_task_ids.is_empty()
                || !state.unmet_completion_task_ids.is_empty()
            {
                return invalid(format!(
                    "cannot finish task; unmet start dependencies: {:?}; unmet completion dependencies: {:?}",
                    state.unmet_prerequisite_task_ids, state.unmet_completion_task_ids
                ));
            }
        }
        transaction.commit()?;
        Ok(projected)
    }

    pub fn record_task_comment(&self, input: RecordTaskComment) -> StoreResult<TaskComment> {
        required(&input.body, "body")?;
        if input.body.chars().count() > 4_000 {
            return invalid(
                "comment body must not exceed 4,000 characters; use output Sources for documents",
            );
        }
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project(&transaction, &input.project_id)?;
        let task = task_by_id(&transaction, &input.project_id, input.task_id)?;
        if input.task_revision < 1 || input.task_revision > task.revision {
            return invalid(format!(
                "task_revision must target an existing task version between 1 and {}",
                task.revision
            ));
        }
        if let Some(id) = input.reply_to_comment_id {
            task_comment_by_id(&transaction, &input.project_id, task.id, id)?;
        }
        if let Some(result) = &input.execution_result {
            for &id in &result.output_source_ids {
                ensure_exists(&transaction, &input.project_id, "source", id)?;
            }
            if result.outcome != ActionOutcome::Failure {
                let state = dependency_state(&transaction, &task)?;
                if !state.unmet_prerequisite_task_ids.is_empty()
                    || !state.unmet_completion_task_ids.is_empty()
                {
                    return invalid(format!(
                        "cannot record successful execution; unmet start dependencies: {:?}; unmet completion dependencies: {:?}",
                        state.unmet_prerequisite_task_ids, state.unmet_completion_task_ids
                    ));
                }
            }
        }
        let outcome = input.execution_result.as_ref().map(|result| result.outcome);
        let output_source_ids = input
            .execution_result
            .as_ref()
            .map(|result| sorted_ids(&result.output_source_ids))
            .unwrap_or_default();
        let id = new_id(&transaction)?;
        let payload = CommentSnapshot {
            id,
            project_id: input.project_id,
            task_id: task.id,
            task_revision: input.task_revision,
            body: input.body,
            reply_to_comment_id: input.reply_to_comment_id,
            outcome,
            recorded_at: timestamp(Utc::now()),
            output_source_ids,
        };
        apply_and_record(
            &transaction,
            input.project_id,
            EventType::CommentRecorded,
            id,
            &payload,
        )?;
        let comment = task_comment_by_id(&transaction, &input.project_id, task.id, id)?;
        transaction.commit()?;
        Ok(comment)
    }

    pub fn list_task_comments(&self, input: ListTaskComments) -> StoreResult<TaskCommentList> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        ensure_project(&transaction, &input.project_id)?;
        ensure_exists(&transaction, &input.project_id, "task", input.task_id)?;
        if let Some(comment_id) = input.comment_id {
            if input.page_size.is_some()
                || input.before_id.is_some()
                || input.has_execution_result.is_some()
            {
                return invalid(
                    "comment_id cannot be combined with page_size, before_id or has_execution_result",
                );
            }
            let comment =
                task_comment_by_id(&transaction, &input.project_id, input.task_id, comment_id)?;
            transaction.commit()?;
            return Ok(TaskCommentList {
                comments: vec![comment],
                next_before_id: None,
            });
        }
        let page_size = input.page_size.unwrap_or(20);
        if !(1..=100).contains(&page_size) {
            return invalid("page_size must be between 1 and 100");
        }
        if let Some(id) = input.before_id {
            task_comment_by_id(&transaction, &input.project_id, input.task_id, id)?;
        }
        let mut comments = task_comments(
            &transaction,
            &input.project_id,
            input.task_id,
            input.before_id,
            input.has_execution_result,
            page_size + 1,
        )?;
        let has_more = comments.len() > page_size as usize;
        comments.truncate(page_size as usize);
        let next_before_id = has_more.then(|| comments.last().expect("nonempty page").id);
        transaction.commit()?;
        Ok(TaskCommentList {
            comments,
            next_before_id,
        })
    }

    pub fn get_task_comment(
        &self,
        project_id: &Id,
        task_id: Id,
        comment_id: Id,
    ) -> StoreResult<TaskComment> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        ensure_project(&transaction, project_id)?;
        ensure_exists(&transaction, project_id, "task", task_id)?;
        let comment = task_comment_by_id(&transaction, project_id, task_id, comment_id)?;
        transaction.commit()?;
        Ok(comment)
    }

    pub fn write_source(&self, input: WriteSource) -> StoreResult<Source> {
        match input.command {
            WriteSourceCommand::Create(input) => self.create_source(*input),
            WriteSourceCommand::Update(input) => self.update_source(input),
        }
    }

    fn create_source(&self, input: CreateSource) -> StoreResult<Source> {
        validate_source(
            &input.name,
            &input.description,
            &input.content,
            &input.locator,
            &input.action,
        )?;
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project(&transaction, &input.project_id)?;
        let now = timestamp(Utc::now());
        let id = new_id(&transaction)?;
        let payload = SourcePayload {
            source: SourceSnapshot {
                id,
                project_id: input.project_id,
                name: input.name,
                description: input.description,
                content: input.content,
                locator: input.locator,
                context_policy: input.context_policy,
                action: input.action,
                revision: 1,
                created_at: now.clone(),
                updated_at: now,
                topics: resolve_topics(&transaction, &input.project_id, &input.topics)?,
            },
            text_edits: vec![],
        };
        apply_and_record(
            &transaction,
            input.project_id,
            EventType::SourceCreated,
            id,
            &payload,
        )?;
        let result = source_by_id(&transaction, &input.project_id, id)?;
        transaction.commit()?;
        Ok(result)
    }

    pub fn list_sources(&self, input: ListSources) -> StoreResult<SourceList> {
        let topic = input.topic.as_deref().map(topic_key).transpose()?;
        let page_size = input.page_size.unwrap_or(20);
        if !(1..=100).contains(&page_size) {
            return invalid("page_size must be between 1 and 100");
        }
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        ensure_project(&transaction, &input.project_id)?;
        if let Some(id) = input.before_id {
            ensure_exists(&transaction, &input.project_id, "source", id)?;
        }
        let linked = if let Some(task_id) = input.task_id {
            ensure_exists(&transaction, &input.project_id, "task", task_id)?;
            let mut statement = transaction.prepare(
                "SELECT DISTINCT source_id FROM task_context_sources WHERE task_id=?1 AND project_id=?2",
            )?;
            Some(
                statement
                    .query_map(params![task_id, input.project_id], |row| {
                        row.get::<_, Id>(0)
                    })?
                    .collect::<rusqlite::Result<BTreeSet<_>>>()?,
            )
        } else {
            None
        };
        let query = input.query.as_deref().map(str::to_lowercase);
        let mut result = Vec::new();
        {
            let mut statement = transaction.prepare(
                "SELECT id FROM sources WHERE project_id=?1 AND (?2 IS NULL OR id<?2) AND (?3 IS NULL OR EXISTS(SELECT 1 FROM source_topics link JOIN topics topic ON topic.id=link.topic_id AND topic.project_id=link.project_id WHERE link.source_id=sources.id AND link.project_id=?1 AND topic.name_key=?3)) ORDER BY id DESC",
            )?;
            let ids = statement
                .query_map(params![input.project_id, input.before_id, topic], |row| {
                    row.get::<_, Id>(0)
                })?;
            for id in ids {
                let id = id?;
                if linked.as_ref().is_some_and(|ids| !ids.contains(&id)) {
                    continue;
                }
                let source = source_by_id(&transaction, &input.project_id, id)?;
                let item = descriptor(&source);
                if input
                    .representation
                    .is_some_and(|representation| representation != item.representation)
                    || query.as_ref().is_some_and(|query| {
                        ![
                            source.name.as_str(),
                            source.description.as_str(),
                            source.locator.as_deref().unwrap_or_default(),
                        ]
                        .iter()
                        .any(|value| value.to_lowercase().contains(query))
                    })
                {
                    continue;
                }
                result.push(item);
                if result.len() > page_size as usize {
                    break;
                }
            }
        }
        let has_more = result.len() > page_size as usize;
        result.truncate(page_size as usize);
        let next_before_id = has_more.then(|| result.last().expect("nonempty page").id);
        transaction.commit()?;
        Ok(SourceList {
            sources: result,
            next_before_id,
        })
    }

    pub fn get_source(&self, project_id: &Id, source_id: Id) -> StoreResult<Source> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        ensure_project(&transaction, project_id)?;
        let source = source_by_id(&transaction, project_id, source_id)?;
        transaction.commit()?;
        Ok(source)
    }

    fn update_source(&self, input: UpdateSource) -> StoreResult<Source> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project(&transaction, &input.project_id)?;
        let source = source_by_id(&transaction, &input.project_id, input.source_id)?;
        check_revision(
            "source",
            source.id,
            input.expected_revision,
            source.revision,
        )?;
        let mut draft = source_snapshot(&source);
        let mut text_edits = Vec::new();
        let mut seen = BTreeMap::new();
        for change in &input.changes {
            match change {
                SourceChange::Name {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "name")?;
                    } else {
                        typed_change(&mut seen, "name")?;
                    }
                    apply_required_text(
                        &mut draft.name,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_deref(),
                        new_value.as_deref(),
                        "name",
                        &mut text_edits,
                    )?;
                }
                SourceChange::Description {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "description")?;
                    } else {
                        typed_change(&mut seen, "description")?;
                    }
                    apply_required_text(
                        &mut draft.description,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_deref(),
                        new_value.as_deref(),
                        "description",
                        &mut text_edits,
                    )?;
                }
                SourceChange::Content {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "content")?;
                    } else {
                        typed_change(&mut seen, "content")?;
                    }
                    apply_nullable_text(
                        &mut draft.content,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_ref().map(|value| value.as_deref()),
                        new_value.as_ref().map(|value| value.as_deref()),
                        "content",
                        &mut text_edits,
                    )?;
                }
                SourceChange::Locator {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "locator")?;
                    } else {
                        typed_change(&mut seen, "locator")?;
                    }
                    apply_nullable_text(
                        &mut draft.locator,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_ref().map(|value| value.as_deref()),
                        new_value.as_ref().map(|value| value.as_deref()),
                        "locator",
                        &mut text_edits,
                    )?;
                }
                SourceChange::ContextPolicy {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "context_policy")?;
                    if old_value.is_some_and(|old| draft.context_policy != old) {
                        return invalid(
                            "context_policy old_value does not match the current policy",
                        );
                    }
                    draft.context_policy = *new_value;
                }
                SourceChange::ActionInstruction {
                    old_text,
                    new_text,
                    old_value,
                    new_value,
                } => {
                    if old_text.is_some() || new_text.is_some() {
                        snippet_change(&mut seen, "action_instruction")?;
                    } else {
                        typed_change(&mut seen, "action_instruction")?;
                    }
                    if seen.contains_key("action") {
                        return invalid(
                            "cannot combine an action replacement with action_instruction",
                        );
                    }
                    let action = draft.action.as_mut().ok_or_else(|| {
                        StoreError::Validation(
                            "action_instruction requires an existing action".into(),
                        )
                    })?;
                    apply_required_text(
                        &mut action.instruction,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_deref(),
                        new_value.as_deref(),
                        "action_instruction",
                        &mut text_edits,
                    )?;
                }
                SourceChange::Action {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "action")?;
                    if seen.contains_key("action_instruction") {
                        return invalid(
                            "cannot combine an action replacement with action_instruction",
                        );
                    }
                    if old_value.as_ref().is_some_and(|old| draft.action != *old) {
                        return invalid("action old_value does not match the current action");
                    }
                    draft.action = new_value
                        .as_ref()
                        .ok_or_else(|| {
                            StoreError::Validation("action new_value is required".into())
                        })?
                        .clone();
                }
                SourceChange::Topics {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "topics")?;
                    if old_value
                        .as_ref()
                        .is_some_and(|old| !same_topic_names(&draft.topics, old))
                    {
                        return invalid("topics old_value does not match the current membership");
                    }
                    draft.topics = resolve_topics(&transaction, &input.project_id, new_value)?;
                }
            }
        }
        validate_source(
            &draft.name,
            &draft.description,
            &draft.content,
            &draft.locator,
            &draft.action,
        )?;
        draft.revision = source.revision + 1;
        draft.updated_at = timestamp(Utc::now());
        let payload = SourcePayload {
            source: draft,
            text_edits,
        };
        apply_and_record(
            &transaction,
            input.project_id,
            EventType::SourceUpdated,
            source.id,
            &payload,
        )?;
        let result = source_by_id(&transaction, &input.project_id, source.id)?;
        transaction.commit()?;
        Ok(result)
    }

    pub fn record_decision(&self, input: RecordDecision) -> StoreResult<Decision> {
        required(&input.statement, "statement")?;
        required(&input.rationale, "rationale")?;
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_project(&transaction, &input.project_id)?;
        if let Some(id) = input.supersedes_id {
            ensure_exists(&transaction, &input.project_id, "decision", id)?;
            let current_id = current_decision_id(&transaction, &input.project_id, id)?;
            if current_id != id {
                return invalid(format!(
                    "decision {id} is already superseded; current_decision_id={current_id}; reread that decision before replacing it"
                ));
            }
        }
        let id = new_id(&transaction)?;
        let payload = DecisionSnapshot {
            id,
            project_id: input.project_id,
            statement: input.statement,
            rationale: input.rationale,
            alternatives_rejected: input.alternatives_rejected,
            supersedes_id: input.supersedes_id,
            created_at: timestamp(Utc::now()),
            topics: resolve_topics(&transaction, &input.project_id, &input.topics)?,
        };
        apply_and_record(
            &transaction,
            input.project_id,
            EventType::DecisionRecorded,
            id,
            &payload,
        )?;
        let mut result = transaction.query_row("SELECT id, project_id, statement, rationale, alternatives_rejected, supersedes_id, created_at, 1 AS is_current, id AS current_decision_id FROM decisions WHERE id=?1 AND project_id=?2", params![id, input.project_id], map_decision)?;
        result.topics = record_topics(&transaction, &input.project_id, "decision", id)?;
        transaction.commit()?;
        Ok(result)
    }

    pub fn list_decisions(&self, input: ListDecisions) -> StoreResult<DecisionList> {
        let topic = input.topic.as_deref().map(topic_key).transpose()?;
        let page_size = input.page_size.unwrap_or(20);
        if !(1..=100).contains(&page_size) {
            return invalid("page_size must be between 1 and 100");
        }
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        ensure_project(&transaction, &input.project_id)?;
        if let Some(id) = input.before_id {
            ensure_exists(&transaction, &input.project_id, "decision", id)?;
        }
        let mut result = {
            let mut statement = transaction.prepare("SELECT d.id, d.project_id, d.statement, d.rationale, d.alternatives_rejected, d.supersedes_id, d.created_at, NOT EXISTS(SELECT 1 FROM decisions successor WHERE successor.supersedes_id=d.id) AS is_current, d.id AS current_decision_id FROM decisions d WHERE d.project_id=?1 AND (?2 IS NULL OR d.id<?2) AND (?3 OR NOT EXISTS(SELECT 1 FROM decisions successor WHERE successor.supersedes_id=d.id)) AND (?5 IS NULL OR EXISTS(SELECT 1 FROM decision_topics link JOIN topics topic ON topic.id=link.topic_id AND topic.project_id=link.project_id WHERE link.decision_id=d.id AND link.project_id=?1 AND topic.name_key=?5)) ORDER BY d.id DESC LIMIT ?4")?;
            statement
                .query_map(
                    params![
                        input.project_id,
                        input.before_id,
                        input.include_superseded,
                        page_size + 1,
                        topic,
                    ],
                    map_decision,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let has_more = result.len() > page_size as usize;
        result.truncate(page_size as usize);
        let next_before_id = has_more.then(|| result.last().expect("nonempty page").id);
        // Resolve only returned historical records, using the same read snapshot as the page.
        // The current decision may be newer than the cursor and outside this page.
        for decision in &mut result {
            decision.topics =
                record_topics(&transaction, &input.project_id, "decision", decision.id)?;
            if !decision.is_current {
                decision.current_decision_id =
                    current_decision_id(&transaction, &input.project_id, decision.id)?;
            }
        }
        transaction.commit()?;
        Ok(DecisionList {
            decisions: result,
            next_before_id,
        })
    }

    /// Rebuild projections from the internal event log inside one transaction.
    /// A failure rolls back and leaves the active database usable.
    pub fn rebuild(&self) -> StoreResult<()> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let events = read_events(&transaction)?;
        transaction.execute("DELETE FROM events", [])?;
        transaction.execute_batch(
            "DELETE FROM task_comment_sources;
             DELETE FROM task_comments;
             DELETE FROM task_dependencies;
             DELETE FROM task_context_sources;
             DELETE FROM task_topics;
             DELETE FROM source_topics;
             DELETE FROM decision_topics;
             DELETE FROM project_promoted_decisions;
             DELETE FROM task_readiness;
             DELETE FROM tasks;
             DELETE FROM sources;
             DELETE FROM decisions;
             DELETE FROM topics;
             DELETE FROM projects;",
        )?;
        for event in &events {
            project_event(&transaction, event.event_type, &event.payload)?;
            insert_event(
                &transaction,
                event.id,
                event.project_id,
                event.event_type,
                event.entity_id,
                &event.payload,
                &event.recorded_at,
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Rebuild into a fresh file and compare every projection with this database.
    pub fn verify_rebuild(&self) -> StoreResult<()> {
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("dictum");
        let temp = self.path.with_file_name(format!(
            "{file_name}.rebuild-{}.sqlite3",
            uuid::Uuid::now_v7()
        ));
        let events = {
            let connection = self.connect()?;
            read_events(&connection)?
        };
        {
            let rebuilt = Store::open(&temp)?;
            let mut connection = rebuilt.connect()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for event in &events {
                project_event(&transaction, event.event_type, &event.payload)?;
                insert_event(
                    &transaction,
                    event.id,
                    event.project_id,
                    event.event_type,
                    event.entity_id,
                    &event.payload,
                    &event.recorded_at,
                )?;
            }
            transaction.commit()?;
            if rebuilt.state()? != self.state()? {
                drop(connection);
                let _ = std::fs::remove_file(&temp);
                return invalid("rebuilt projections do not match the active database");
            }
        }
        std::fs::remove_file(&temp)?;
        Ok(())
    }

    /// Canonical, ordered projection state for rebuild and import comparisons.
    pub fn state(&self) -> StoreResult<Value> {
        let connection = self.connect()?;
        dump_state(&connection)
    }

    /// Import a populated v17 database into a new v18 file as per-project baseline
    /// events, then verify that replay reproduces every projection. The source is
    /// opened read-only and never modified; an existing destination is rejected.
    pub fn import_v17(source: &Path, destination: &Path) -> StoreResult<()> {
        if destination.as_os_str().is_empty() || destination == Path::new(":memory:") {
            return invalid("destination path must identify an on-disk file");
        }
        let baselines = {
            let mut connection =
                Connection::open_with_flags(source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            connection.busy_timeout(Duration::from_secs(5))?;
            let transaction = connection.transaction()?;
            let version = transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
            let application_id =
                transaction.pragma_query_value(None, "application_id", |row| row.get(0))?;
            if version != IMPORT_SCHEMA_VERSION || application_id != APPLICATION_ID {
                return Err(StoreError::UnsupportedSchema {
                    version,
                    application_id,
                    expected: IMPORT_SCHEMA_VERSION,
                });
            }
            let baselines = read_v17(&transaction)?;
            transaction.commit()?;
            baselines
        };

        // Verify in a private directory on the destination filesystem, then publish once.
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let work_dir = tempfile::Builder::new()
            .prefix(".dictum-import-")
            .tempdir_in(parent)?;
        let database = tempfile::NamedTempFile::new_in(work_dir.path())?;
        let store = Store::open(database.path())?;
        {
            let mut connection = store.connect()?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for baseline in &baselines {
                apply_and_record(
                    &transaction,
                    baseline.project.id,
                    EventType::Baseline,
                    baseline.project.id,
                    baseline,
                )?;
            }
            transaction.commit()?;
        }
        store.verify_rebuild()?;
        // A file published under a new name must contain all committed pages itself.
        let mode: String =
            store
                .connect()?
                .pragma_update_and_check(None, "journal_mode", "DELETE", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return invalid("could not finalize the imported database before publishing it");
        }
        database.persist_noclobber(destination).map_err(|error| {
            if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                StoreError::Validation(format!(
                    "destination {} already exists; preserve it and choose a new path",
                    destination.display()
                ))
            } else {
                StoreError::Io(error.error)
            }
        })?;
        Ok(())
    }
}

struct EventRecord {
    id: Id,
    project_id: Id,
    event_type: EventType,
    entity_id: Id,
    payload: String,
    recorded_at: String,
}

fn read_events(connection: &Connection) -> StoreResult<Vec<EventRecord>> {
    let raw = {
        let mut statement = connection.prepare(
            "SELECT id, project_id, event_type, event_version, entity_id, payload, recorded_at FROM events ORDER BY id",
        )?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, Id>(0)?,
                    row.get::<_, Id>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Id>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    raw.into_iter()
        .map(
            |(id, project_id, event_type, version, entity_id, payload, recorded_at)| {
                if version != EVENT_VERSION {
                    return invalid(format!(
                        "event {id} uses unsupported version {version}; expected {EVENT_VERSION}"
                    ));
                }
                let event_type = EventType::parse(&event_type)
                    .ok_or_else(|| StoreError::Validation(format!("unknown event {id} type")))?;
                Ok(EventRecord {
                    id,
                    project_id,
                    event_type,
                    entity_id,
                    payload,
                    recorded_at,
                })
            },
        )
        .collect()
}

fn apply_and_record(
    connection: &Connection,
    project_id: Id,
    event_type: EventType,
    entity_id: Id,
    payload: &impl Serialize,
) -> StoreResult<()> {
    let encoded = encode(payload)?;
    project_event(connection, event_type, &encoded)?;
    record_event(connection, project_id, event_type, entity_id, &encoded)
}

fn record_event(
    connection: &Connection,
    project_id: Id,
    event_type: EventType,
    entity_id: Id,
    payload: &str,
) -> StoreResult<()> {
    let id = new_id(connection)?;
    insert_event(
        connection,
        id,
        project_id,
        event_type,
        entity_id,
        payload,
        &timestamp(Utc::now()),
    )
}

fn insert_event(
    connection: &Connection,
    id: Id,
    project_id: Id,
    event_type: EventType,
    entity_id: Id,
    payload: &str,
    recorded_at: &str,
) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO events (id, project_id, entity_type, entity_id, event_type, event_version, payload, recorded_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            id,
            project_id,
            event_type.entity_type(),
            entity_id,
            event_type.as_str(),
            EVENT_VERSION,
            payload,
            recorded_at
        ],
    )?;
    Ok(())
}

/// The single projector used by accepted writes and by replay.
fn project_event(connection: &Connection, event_type: EventType, payload: &str) -> StoreResult<()> {
    match event_type {
        EventType::ProjectCreated | EventType::ProjectUpdated => {
            let payload: ProjectPayload = serde_json::from_str(payload)?;
            upsert_project(connection, &payload.project)?;
            replace_promoted_projection(
                connection,
                &payload.project.id,
                &payload.project.promoted_decision_ids,
            )?;
        }
        EventType::TaskCreated | EventType::TaskUpdated => {
            let payload: TaskPayload = serde_json::from_str(payload)?;
            upsert_task(connection, &payload.task)?;
            let affected = readiness_scope(connection, &payload.task.project_id, payload.task.id)?;
            refresh_readiness(connection, &payload.task.project_id, &affected)?;
        }
        EventType::SourceCreated | EventType::SourceUpdated => {
            let payload: SourcePayload = serde_json::from_str(payload)?;
            upsert_source(connection, &payload.source)?;
        }
        EventType::DecisionRecorded => {
            let decision: DecisionSnapshot = serde_json::from_str(payload)?;
            insert_decision(connection, &decision)?;
        }
        EventType::CommentRecorded => {
            let comment: CommentSnapshot = serde_json::from_str(payload)?;
            insert_comment(connection, &comment)?;
        }
        EventType::Baseline => {
            let baseline: ProjectBaseline = serde_json::from_str(payload)?;
            apply_baseline(connection, &baseline)?;
        }
    }
    Ok(())
}

fn upsert_project(connection: &Connection, project: &ProjectSnapshot) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO projects (id, name, description, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(id) DO UPDATE SET description=excluded.description, revision=excluded.revision, updated_at=excluded.updated_at",
        params![
            project.id,
            project.name,
            project.description,
            project.revision,
            project.created_at,
            project.updated_at
        ],
    )?;
    Ok(())
}

fn upsert_task(connection: &Connection, task: &TaskSnapshot) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO tasks (id, project_id, parent_task_id, kind, priority, trigger_event, title, problem_or_goal, design, acceptance_criteria, alternatives_rejected, status, progress, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) ON CONFLICT(id) DO UPDATE SET parent_task_id=excluded.parent_task_id, kind=excluded.kind, priority=excluded.priority, trigger_event=excluded.trigger_event, title=excluded.title, problem_or_goal=excluded.problem_or_goal, design=excluded.design, acceptance_criteria=excluded.acceptance_criteria, alternatives_rejected=excluded.alternatives_rejected, status=excluded.status, progress=excluded.progress, revision=excluded.revision, updated_at=excluded.updated_at",
        params![
            task.id,
            task.project_id,
            task.parent_task_id,
            kind_name(task.kind),
            priority_name(task.priority),
            task.trigger_event,
            task.title,
            task.problem_or_goal,
            task.design,
            encode(&task.acceptance_criteria)?,
            task.alternatives_rejected,
            status_name(task.status),
            task.progress,
            task.revision,
            task.created_at,
            task.updated_at
        ],
    )?;
    upsert_topic_allocations(connection, &task.project_id, &task.topics)?;
    replace_topic_memberships(connection, &task.project_id, "task", task.id, &task.topics)?;
    write_context_links(
        connection,
        &task.project_id,
        task.id,
        &task.context_source_ids,
    )?;
    write_dependency_links(
        connection,
        &task.project_id,
        task.id,
        "before_start",
        &task.prerequisite_task_ids,
    )?;
    write_dependency_links(
        connection,
        &task.project_id,
        task.id,
        "before_done",
        &task.completion_task_ids,
    )?;
    Ok(())
}

fn upsert_source(connection: &Connection, source: &SourceSnapshot) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO sources (id, project_id, name, description, content, locator, context_policy, action, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) ON CONFLICT(id) DO UPDATE SET name=excluded.name, description=excluded.description, content=excluded.content, locator=excluded.locator, context_policy=excluded.context_policy, action=excluded.action, revision=excluded.revision, updated_at=excluded.updated_at",
        params![
            source.id,
            source.project_id,
            source.name,
            source.description,
            source.content,
            source.locator,
            policy_name(source.context_policy),
            encode_optional(&source.action)?,
            source.revision,
            source.created_at,
            source.updated_at
        ],
    )?;
    upsert_topic_allocations(connection, &source.project_id, &source.topics)?;
    replace_topic_memberships(
        connection,
        &source.project_id,
        "source",
        source.id,
        &source.topics,
    )?;
    Ok(())
}

fn insert_decision(connection: &Connection, decision: &DecisionSnapshot) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO decisions (id, project_id, statement, rationale, alternatives_rejected, supersedes_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            decision.id,
            decision.project_id,
            decision.statement,
            decision.rationale,
            decision.alternatives_rejected,
            decision.supersedes_id,
            decision.created_at
        ],
    )?;
    upsert_topic_allocations(connection, &decision.project_id, &decision.topics)?;
    replace_topic_memberships(
        connection,
        &decision.project_id,
        "decision",
        decision.id,
        &decision.topics,
    )?;
    if let Some(superseded) = decision.supersedes_id {
        connection.execute(
            "UPDATE project_promoted_decisions SET current_decision_id=?1 WHERE project_id=?2 AND current_decision_id=?3",
            params![decision.id, decision.project_id, superseded],
        )?;
    }
    Ok(())
}

fn insert_comment(connection: &Connection, comment: &CommentSnapshot) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO task_comments (id, project_id, task_id, task_revision, body, reply_to_comment_id, outcome, recorded_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            comment.id,
            comment.project_id,
            comment.task_id,
            comment.task_revision,
            comment.body,
            comment.reply_to_comment_id,
            comment.outcome.map(outcome_name),
            comment.recorded_at
        ],
    )?;
    for &source_id in &comment.output_source_ids {
        connection.execute(
            "INSERT INTO task_comment_sources (project_id, comment_id, source_id) VALUES (?1, ?2, ?3)",
            params![comment.project_id, comment.id, source_id],
        )?;
    }
    Ok(())
}

fn apply_baseline(connection: &Connection, baseline: &ProjectBaseline) -> StoreResult<()> {
    // A reparented child may have a lower ID than its current parent. Defer foreign
    // keys until commit so import order follows event order rather than hierarchy.
    connection.pragma_update(None, "defer_foreign_keys", true)?;
    upsert_project(connection, &baseline.project)?;
    upsert_topic_allocations(connection, &baseline.project.id, &baseline.topics)?;
    for source in &baseline.sources {
        upsert_source(connection, source)?;
    }
    for task in &baseline.tasks {
        upsert_task(connection, task)?;
    }
    for decision in &baseline.decisions {
        insert_decision(connection, decision)?;
    }
    for comment in &baseline.comments {
        insert_comment(connection, comment)?;
    }
    replace_promoted_projection(
        connection,
        &baseline.project.id,
        &baseline.project.promoted_decision_ids,
    )?;
    refresh_all_readiness(connection, &baseline.project.id)?;
    Ok(())
}

fn readiness_scope(connection: &Connection, project_id: &Id, task_id: Id) -> StoreResult<Vec<Id>> {
    let mut ids = vec![task_id];
    let mut statement = connection.prepare(
        "SELECT task_id FROM task_dependencies WHERE project_id=?1 AND depends_on_task_id=?2 ORDER BY task_id",
    )?;
    ids.extend(
        statement
            .query_map(params![project_id, task_id], |row| row.get::<_, Id>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    );
    Ok(ids)
}

fn refresh_readiness(connection: &Connection, project_id: &Id, task_ids: &[Id]) -> StoreResult<()> {
    for &task_id in task_ids {
        let ready: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks t WHERE t.id=?1 AND t.project_id=?2 AND t.kind='one_time' AND t.status='todo' AND NOT EXISTS(SELECT 1 FROM task_dependencies d JOIN tasks dependency ON dependency.id=d.depends_on_task_id AND dependency.project_id=d.project_id WHERE d.task_id=t.id AND d.project_id=t.project_id AND d.kind='before_start' AND dependency.status!='done'))",
            params![task_id, project_id],
            |row| row.get(0),
        )?;
        connection.execute(
            "INSERT INTO task_readiness (project_id, task_id, ready_to_start) VALUES (?1, ?2, ?3) ON CONFLICT(project_id, task_id) DO UPDATE SET ready_to_start=excluded.ready_to_start",
            params![project_id, task_id, ready],
        )?;
    }
    Ok(())
}

fn refresh_all_readiness(connection: &Connection, project_id: &Id) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO task_readiness (project_id, task_id, ready_to_start) SELECT t.project_id, t.id, CASE WHEN t.kind='one_time' AND t.status='todo' AND NOT EXISTS(SELECT 1 FROM task_dependencies d JOIN tasks dependency ON dependency.id=d.depends_on_task_id AND dependency.project_id=d.project_id WHERE d.task_id=t.id AND d.project_id=t.project_id AND d.kind='before_start' AND dependency.status!='done') THEN 1 ELSE 0 END FROM tasks t WHERE t.project_id=?1 ON CONFLICT(project_id, task_id) DO UPDATE SET ready_to_start=excluded.ready_to_start",
        [project_id],
    )?;
    Ok(())
}

fn read_v17(connection: &Connection) -> StoreResult<Vec<ProjectBaseline>> {
    let projects = {
        let mut statement = connection.prepare("SELECT * FROM projects ORDER BY id")?;
        statement
            .query_map([], map_project)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut baselines = Vec::new();
    for project in projects {
        let topics = project_topics(connection, &project.id)?
            .into_iter()
            .map(|topic| TopicAllocation {
                id: topic.id,
                name: topic.name,
            })
            .collect();
        let tasks = {
            let mut statement =
                connection.prepare("SELECT id FROM tasks WHERE project_id=?1 ORDER BY id")?;
            let ids = statement
                .query_map([&project.id], |row| row.get::<_, Id>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.into_iter()
                .map(|id| task_by_id(connection, &project.id, id).map(|task| task_snapshot(&task)))
                .collect::<StoreResult<Vec<_>>>()?
        };
        let sources = {
            let mut statement =
                connection.prepare("SELECT id FROM sources WHERE project_id=?1 ORDER BY id")?;
            let ids = statement
                .query_map([&project.id], |row| row.get::<_, Id>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ids.into_iter()
                .map(|id| {
                    source_by_id(connection, &project.id, id).map(|source| source_snapshot(&source))
                })
                .collect::<StoreResult<Vec<_>>>()?
        };
        let mut decisions = {
            let mut statement = connection.prepare(
                "SELECT id, project_id, statement, rationale, alternatives_rejected, supersedes_id, created_at FROM decisions WHERE project_id=?1 ORDER BY id",
            )?;
            statement
                .query_map([&project.id], |row| {
                    Ok(DecisionSnapshot {
                        id: row.get(0)?,
                        project_id: row.get(1)?,
                        statement: row.get(2)?,
                        rationale: row.get(3)?,
                        alternatives_rejected: row.get(4)?,
                        supersedes_id: row.get(5)?,
                        created_at: row.get(6)?,
                        topics: vec![],
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for decision in &mut decisions {
            decision.topics = record_topics(connection, &project.id, "decision", decision.id)?
                .into_iter()
                .map(|topic| TopicAllocation {
                    id: topic.id,
                    name: topic.name,
                })
                .collect();
        }
        let comments = {
            let mut statement = connection
                .prepare("SELECT id, task_id FROM task_comments WHERE project_id=?1 ORDER BY id")?;
            let rows = statement
                .query_map([&project.id], |row| {
                    Ok((row.get::<_, Id>(0)?, row.get::<_, Id>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .map(|(id, task_id)| {
                    let comment = task_comment_by_id(connection, &project.id, task_id, id)?;
                    Ok(CommentSnapshot {
                        id: comment.id,
                        project_id: comment.project_id,
                        task_id: comment.task_id,
                        task_revision: comment.task_revision,
                        body: comment.body,
                        reply_to_comment_id: comment.reply_to_comment_id,
                        outcome: comment
                            .execution_result
                            .as_ref()
                            .map(|result| result.outcome),
                        recorded_at: comment.recorded_at,
                        output_source_ids: comment
                            .execution_result
                            .map(|result| result.output_source_ids)
                            .unwrap_or_default(),
                    })
                })
                .collect::<StoreResult<Vec<_>>>()?
        };
        baselines.push(ProjectBaseline {
            project: ProjectSnapshot {
                id: project.id,
                name: project.name,
                description: project.description,
                promoted_decision_ids: project_promoted_decision_ids(connection, &project.id)?,
                revision: project.revision,
                created_at: project.created_at,
                updated_at: project.updated_at,
            },
            topics,
            tasks,
            sources,
            decisions,
            comments,
        });
    }
    Ok(baselines)
}

fn dump_state(connection: &Connection) -> StoreResult<Value> {
    let tables = [
        (
            "projects",
            "SELECT id, name, description, revision, created_at, updated_at FROM projects ORDER BY id",
        ),
        (
            "topics",
            "SELECT id, project_id, name, name_key FROM topics ORDER BY id",
        ),
        (
            "tasks",
            "SELECT id, project_id, parent_task_id, kind, priority, trigger_event, title, problem_or_goal, design, acceptance_criteria, alternatives_rejected, status, progress, revision, created_at, updated_at FROM tasks ORDER BY id",
        ),
        (
            "sources",
            "SELECT id, project_id, name, description, content, locator, context_policy, action, revision, created_at, updated_at FROM sources ORDER BY id",
        ),
        (
            "decisions",
            "SELECT id, project_id, statement, rationale, alternatives_rejected, supersedes_id, created_at FROM decisions ORDER BY id",
        ),
        (
            "project_promoted_decisions",
            "SELECT project_id, decision_id, current_decision_id, position FROM project_promoted_decisions ORDER BY project_id, position",
        ),
        (
            "task_topics",
            "SELECT project_id, task_id, topic_id FROM task_topics ORDER BY task_id, topic_id",
        ),
        (
            "source_topics",
            "SELECT project_id, source_id, topic_id FROM source_topics ORDER BY source_id, topic_id",
        ),
        (
            "decision_topics",
            "SELECT project_id, decision_id, topic_id FROM decision_topics ORDER BY decision_id, topic_id",
        ),
        (
            "task_context_sources",
            "SELECT project_id, task_id, source_id FROM task_context_sources ORDER BY task_id, source_id",
        ),
        (
            "task_dependencies",
            "SELECT project_id, task_id, depends_on_task_id, kind FROM task_dependencies ORDER BY task_id, kind, depends_on_task_id",
        ),
        (
            "task_comments",
            "SELECT id, project_id, task_id, task_revision, body, reply_to_comment_id, outcome, recorded_at FROM task_comments ORDER BY id",
        ),
        (
            "task_comment_sources",
            "SELECT project_id, comment_id, source_id FROM task_comment_sources ORDER BY comment_id, source_id",
        ),
        (
            "task_readiness",
            "SELECT project_id, task_id, ready_to_start FROM task_readiness ORDER BY task_id",
        ),
    ];
    let mut state = serde_json::Map::new();
    for (name, sql) in tables {
        state.insert(name.to_owned(), dump_table(connection, sql)?);
    }
    Ok(Value::Object(state))
}

fn dump_table(connection: &Connection, sql: &str) -> StoreResult<Value> {
    let mut statement = connection.prepare(sql)?;
    let columns = statement
        .column_names()
        .iter()
        .map(|column| column.to_string())
        .collect::<Vec<_>>();
    let rows = statement.query_map([], |row| {
        let mut values = serde_json::Map::new();
        for (index, column) in columns.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => json!(value),
                ValueRef::Text(value) => json!(String::from_utf8_lossy(value)),
                ValueRef::Blob(value) => json!(value),
            };
            values.insert(column.clone(), value);
        }
        Ok(Value::Object(values))
    })?;
    Ok(Value::Array(rows.collect::<rusqlite::Result<Vec<_>>>()?))
}

fn invalid<T>(message: impl Into<String>) -> StoreResult<T> {
    Err(StoreError::Validation(message.into()))
}

fn required(value: &str, field: &str) -> StoreResult<()> {
    if value.trim().is_empty() {
        invalid(format!("{field} must not be blank"))
    } else {
        Ok(())
    }
}

/// Snippets may repeat on one text field and apply in order; a typed replacement
/// cannot mix with snippets, and non-text fields accept one change.
fn snippet_change(seen: &mut BTreeMap<&'static str, bool>, field: &'static str) -> StoreResult<()> {
    match seen.get(field) {
        Some(false) => invalid(format!(
            "{field} cannot combine a typed replacement with later snippets"
        )),
        _ => {
            seen.insert(field, true);
            Ok(())
        }
    }
}

fn typed_change(seen: &mut BTreeMap<&'static str, bool>, field: &'static str) -> StoreResult<()> {
    if seen.contains_key(field) {
        invalid(format!("changes may contain only one {field} change"))
    } else {
        seen.insert(field, false);
        Ok(())
    }
}

fn required_text<'a>(value: Option<&'a str>, field: &str) -> StoreResult<&'a str> {
    value.ok_or_else(|| StoreError::Validation(format!("{field} is required")))
}

/// Snippet mode requires old_text and new_text. Typed mode replaces the whole field;
/// `old_value` is an optional guard and `new_value` must be present (non-null for required text).
fn apply_required_text(
    value: &mut String,
    old_text: Option<&str>,
    new_text: Option<&str>,
    old_value: Option<&str>,
    new_value: Option<&str>,
    field: &str,
    edits: &mut Vec<AppliedTextEdit>,
) -> StoreResult<()> {
    if old_text.is_some() || new_text.is_some() {
        if old_value.is_some() || new_value.is_some() {
            return invalid(format!(
                "{field} snippet mode cannot include old_value or new_value"
            ));
        }
        edits.push(apply_snippet(
            value,
            required_text(old_text, &format!("{field} old_text"))?,
            required_text(new_text, &format!("{field} new_text"))?,
            field,
        )?);
        return Ok(());
    }
    let new_value = new_value
        .ok_or_else(|| StoreError::Validation(format!("{field} replacement requires new_value")))?;
    if old_value.is_some_and(|old| old != value) {
        return invalid(format!("{field} old_value does not match the current text"));
    }
    *value = new_value.to_owned();
    Ok(())
}

/// Nullable variant: typed `new_value: null` clears the field; snippet mode requires text.
fn apply_nullable_text(
    value: &mut Option<String>,
    old_text: Option<&str>,
    new_text: Option<&str>,
    old_value: Option<Option<&str>>,
    new_value: Option<Option<&str>>,
    field: &str,
    edits: &mut Vec<AppliedTextEdit>,
) -> StoreResult<()> {
    if old_text.is_some() || new_text.is_some() {
        if old_value.is_some() || new_value.is_some() {
            return invalid(format!(
                "{field} snippet mode cannot include old_value or new_value"
            ));
        }
        let current = value.as_mut().ok_or_else(|| {
            StoreError::Validation(format!(
                "{field} snippet edit requires existing text; use a typed replacement"
            ))
        })?;
        edits.push(apply_snippet(
            current,
            required_text(old_text, &format!("{field} old_text"))?,
            required_text(new_text, &format!("{field} new_text"))?,
            field,
        )?);
        return Ok(());
    }
    let new_value = new_value
        .ok_or_else(|| StoreError::Validation(format!("{field} replacement requires new_value")))?;
    if old_value.is_some_and(|old| old != value.as_deref()) {
        return invalid(format!("{field} old_value does not match the current text"));
    }
    *value = new_value.map(str::to_owned);
    Ok(())
}

fn apply_snippet(
    value: &mut String,
    old_text: &str,
    new_text: &str,
    field: &str,
) -> StoreResult<AppliedTextEdit> {
    if old_text.is_empty() {
        return invalid(format!("{field} edit old_text must not be empty"));
    }
    let start = value.find(old_text).ok_or_else(|| {
        StoreError::Validation(format!(
            "{field} edit old_text did not match; reread before retrying"
        ))
    })?;
    // Comparing the first and last positions catches overlapping occurrences too.
    if value.rfind(old_text) != Some(start) {
        return invalid(format!(
            "{field} edit old_text matches more than once; include more context"
        ));
    }
    let edit = AppliedTextEdit {
        field: field.to_owned(),
        start,
        end: start + old_text.len(),
        old_text: old_text.to_owned(),
        new_text: new_text.to_owned(),
    };
    value.replace_range(edit.start..edit.end, new_text);
    Ok(edit)
}

fn sorted_ids(ids: &[Id]) -> Vec<Id> {
    ids.iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn same_topic_names(topics: &[TopicAllocation], names: &[String]) -> bool {
    let current = topics
        .iter()
        .map(|topic| topic.name.to_lowercase())
        .collect::<BTreeSet<_>>();
    let mut supplied = BTreeSet::new();
    for name in names {
        let normalized = name.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.is_empty() {
            return false;
        }
        supplied.insert(normalized.to_lowercase());
    }
    current == supplied
}

fn validate_brief(title: &str, goal: &str, design: &str, criteria: &[String]) -> StoreResult<()> {
    required(title, "title")?;
    required(goal, "problem_or_goal")?;
    required(design, "design")?;
    if criteria.is_empty() {
        return invalid("acceptance_criteria must contain at least one condition");
    }
    for criterion in criteria {
        required(criterion, "acceptance criterion")?;
    }
    Ok(())
}

fn validate_task_lifecycle(
    kind: TaskKind,
    status: TaskStatus,
    trigger: Option<&str>,
) -> StoreResult<()> {
    let valid = match kind {
        TaskKind::OneTime => matches!(
            status,
            TaskStatus::Todo | TaskStatus::InProgress | TaskStatus::Blocked | TaskStatus::Done
        ),
        TaskKind::Recurring => matches!(status, TaskStatus::Active | TaskStatus::Paused),
    };
    if !valid {
        return invalid(
            "one_time tasks use todo/in_progress/blocked/done; recurring tasks use active/paused",
        );
    }
    if let Some(label) = trigger {
        if kind != TaskKind::Recurring {
            return invalid("trigger_event is only supported for recurring tasks");
        }
        required(label, "trigger_event")?;
    }
    Ok(())
}

fn validate_source(
    name: &str,
    description: &str,
    content: &Option<String>,
    locator: &Option<String>,
    action: &Option<SourceAction>,
) -> StoreResult<()> {
    required(name, "name")?;
    required(description, "description")?;
    match (content, locator) {
        (Some(_), None) => {} // Empty inline content is still a complete document.
        (None, Some(locator)) => required(locator, "locator")?,
        _ => return invalid("source requires exactly one of content or locator"),
    }
    if let Some(action) = action {
        required(&action.instruction, "action instruction")?;
    }
    Ok(())
}

fn check_revision(entity: &'static str, id: Id, expected: i64, actual: i64) -> StoreResult<()> {
    if expected != actual {
        Err(StoreError::RevisionConflict {
            entity,
            id,
            expected,
            actual,
        })
    } else {
        Ok(())
    }
}

fn ensure_project(connection: &Connection, project_id: &Id) -> StoreResult<()> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?1)",
        [project_id],
        |row| row.get(0),
    )?;
    if exists {
        Ok(())
    } else {
        Err(StoreError::ProjectNotFound(*project_id))
    }
}

fn map_project(row: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: row.get("id")?,
        name: row.get("name")?,
        description: row.get("description")?,
        promoted_decision_ids: vec![],
        topics: vec![],
        revision: row.get("revision")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn project_by_id(connection: &Connection, id: Id) -> StoreResult<Project> {
    let mut project = connection
        .query_row("SELECT * FROM projects WHERE id=?1", [id], map_project)
        .optional()?
        .ok_or(StoreError::ProjectNotFound(id))?;
    project.topics = project_topics(connection, &id)?;
    project.promoted_decision_ids = project_promoted_decision_ids(connection, &id)?;
    Ok(project)
}

fn topic_name(value: &str) -> StoreResult<String> {
    let name = value.split_whitespace().collect::<Vec<_>>().join(" ");
    required(&name, "topic")?;
    Ok(name)
}

fn topic_key(value: &str) -> StoreResult<String> {
    Ok(topic_name(value)?.to_lowercase())
}

fn map_topic(row: &Row<'_>) -> rusqlite::Result<Topic> {
    Ok(Topic {
        id: row.get("id")?,
        project_id: row.get("project_id")?,
        name: row.get("name")?,
    })
}

fn project_topics(connection: &Connection, project_id: &Id) -> StoreResult<Vec<Topic>> {
    let mut statement = connection
        .prepare("SELECT id, project_id, name FROM topics WHERE project_id=?1 ORDER BY id")?;
    Ok(statement
        .query_map([project_id], map_topic)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn project_promoted_decision_ids(connection: &Connection, project_id: &Id) -> StoreResult<Vec<Id>> {
    let mut statement = connection.prepare(
        "SELECT decision_id FROM project_promoted_decisions WHERE project_id=?1 ORDER BY position",
    )?;
    Ok(statement
        .query_map([project_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Validate and deduplicate whole chains inside the project's immediate write transaction.
/// Keep the first supplied anchor, including historical IDs.
fn resolve_promoted_decisions(
    connection: &Connection,
    project_id: &Id,
    ids: &[Id],
) -> StoreResult<Vec<Id>> {
    let mut seen = BTreeSet::new();
    let mut anchors = Vec::new();
    for &id in ids {
        ensure_exists(connection, project_id, "decision", id)?;
        if seen.insert(current_decision_id(connection, project_id, id)?) {
            anchors.push(id);
        }
    }
    Ok(anchors)
}

/// Materialize the ordered promotion anchors and each chain's current end.
fn replace_promoted_projection(
    connection: &Connection,
    project_id: &Id,
    anchors: &[Id],
) -> StoreResult<()> {
    connection.execute(
        "DELETE FROM project_promoted_decisions WHERE project_id=?1",
        [project_id],
    )?;
    for (position, &anchor) in anchors.iter().enumerate() {
        let current = current_decision_id(connection, project_id, anchor)?;
        connection.execute(
            "INSERT INTO project_promoted_decisions (project_id, decision_id, current_decision_id, position) VALUES (?1, ?2, ?3, ?4)",
            params![project_id, anchor, current, position as i64],
        )?;
    }
    Ok(())
}

fn promoted_decisions(
    connection: &Connection,
    project: &Project,
) -> StoreResult<Vec<PromotedDecision>> {
    let mut statement = connection.prepare(
        "SELECT reference.decision_id, reference.current_decision_id, decision.statement FROM project_promoted_decisions reference JOIN decisions decision ON decision.id=reference.current_decision_id AND decision.project_id=reference.project_id WHERE reference.project_id=?1 ORDER BY reference.position",
    )?;
    Ok(statement
        .query_map([&project.id], |row| {
            Ok(PromotedDecision {
                reference_id: row.get(0)?,
                id: row.get(1)?,
                statement: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

// Both identifiers come only from this internal whitelist, never from tool input.
fn topic_relation(entity: &str) -> (&'static str, &'static str) {
    match entity {
        "task" => ("task_topics", "task_id"),
        "source" => ("source_topics", "source_id"),
        "decision" => ("decision_topics", "decision_id"),
        _ => unreachable!("internal topic entity name"),
    }
}

fn record_topics(
    connection: &Connection,
    project_id: &Id,
    entity: &str,
    id: Id,
) -> StoreResult<Vec<Topic>> {
    let (table, column) = topic_relation(entity);
    let mut statement = connection.prepare(&format!("SELECT topic.id, topic.project_id, topic.name FROM topics topic JOIN {table} link ON link.topic_id=topic.id AND link.project_id=topic.project_id WHERE link.project_id=?1 AND link.{column}=?2 ORDER BY topic.id"))?;
    Ok(statement
        .query_map(params![project_id, id], map_topic)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Resolve names to stable allocations without mutating projections. Missing topics
/// receive a new identity here; the projector inserts them with the same event.
fn resolve_topics(
    connection: &Connection,
    project_id: &Id,
    names: &[String],
) -> StoreResult<Vec<TopicAllocation>> {
    let mut seen = BTreeSet::new();
    let mut allocations = Vec::new();
    for name in names {
        let name = topic_name(name)?;
        let key = name.to_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        let existing: Option<Id> = connection
            .query_row(
                "SELECT id FROM topics WHERE project_id=?1 AND name_key=?2",
                params![project_id, key],
                |row| row.get(0),
            )
            .optional()?;
        let id = match existing {
            Some(id) => id,
            None => new_id(connection)?,
        };
        allocations.push(TopicAllocation { id, name });
    }
    Ok(allocations)
}

fn upsert_topic_allocations(
    connection: &Connection,
    project_id: &Id,
    allocations: &[TopicAllocation],
) -> StoreResult<()> {
    for allocation in allocations {
        let key = topic_name(&allocation.name)?.to_lowercase();
        connection.execute(
            "INSERT INTO topics (id, project_id, name, name_key) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(project_id, name_key) DO NOTHING",
            params![allocation.id, project_id, allocation.name, key],
        )?;
    }
    Ok(())
}

fn replace_topic_memberships(
    connection: &Connection,
    project_id: &Id,
    entity: &str,
    id: Id,
    allocations: &[TopicAllocation],
) -> StoreResult<()> {
    let (table, column) = topic_relation(entity);
    connection.execute(
        &format!("DELETE FROM {table} WHERE project_id=?1 AND {column}=?2"),
        params![project_id, id],
    )?;
    for allocation in allocations {
        connection.execute(
            &format!("INSERT INTO {table} (project_id, {column}, topic_id) VALUES (?1, ?2, ?3)"),
            params![project_id, id, allocation.id],
        )?;
    }
    Ok(())
}

fn ensure_exists(
    connection: &Connection,
    project_id: &Id,
    entity: &'static str,
    id: Id,
) -> StoreResult<()> {
    let sql = match entity {
        "task" => "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND project_id=?2)",
        "source" => "SELECT EXISTS(SELECT 1 FROM sources WHERE id=?1 AND project_id=?2)",
        "decision" => "SELECT EXISTS(SELECT 1 FROM decisions WHERE id=?1 AND project_id=?2)",
        _ => unreachable!("internal entity name"),
    };
    let exists: bool = connection.query_row(sql, params![id, project_id], |row| row.get(0))?;
    if exists {
        Ok(())
    } else {
        Err(StoreError::NotFound { entity, id })
    }
}

fn validate_parent(
    connection: &Connection,
    project_id: &Id,
    task_id: Option<Id>,
    kind: TaskKind,
    parent_task_id: Option<Id>,
) -> StoreResult<()> {
    let Some(parent_id) = parent_task_id else {
        return Ok(());
    };
    if task_id == Some(parent_id) {
        return invalid("task cannot be its own parent");
    }
    let parent = task_by_id(connection, project_id, parent_id)?;
    if parent.kind != kind {
        return invalid("parent and child tasks must have the same kind");
    }
    if parent.parent_task_id.is_some() {
        return invalid("parent must be a root task; subtasks cannot have children");
    }
    if let Some(id) = task_id {
        let has_children: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE project_id=?1 AND parent_task_id=?2)",
            params![project_id, id],
            |row| row.get(0),
        )?;
        if has_children {
            return invalid(
                "a task with children cannot become a subtask; detach its children first",
            );
        }
    }
    Ok(())
}

fn write_context_links(
    connection: &Connection,
    project_id: &Id,
    task_id: Id,
    ids: &[Id],
) -> StoreResult<()> {
    connection.execute(
        "DELETE FROM task_context_sources WHERE task_id=?1 AND project_id=?2",
        params![task_id, project_id],
    )?;
    for &id in ids {
        connection.execute(
            "INSERT INTO task_context_sources (task_id, source_id, project_id) VALUES (?1, ?2, ?3)",
            params![task_id, id, project_id],
        )?;
    }
    Ok(())
}

fn validate_dependency_ids<'a>(
    connection: &Connection,
    project_id: &Id,
    task_id: Id,
    ids: impl Iterator<Item = &'a Id>,
) -> StoreResult<()> {
    for &id in ids {
        if id == task_id {
            return invalid("task cannot depend on itself");
        }
        ensure_exists(connection, project_id, "task", id)?;
        let kind: String = connection.query_row(
            "SELECT kind FROM tasks WHERE id=?1 AND project_id=?2",
            params![id, project_id],
            |row| row.get(0),
        )?;
        if kind != "one_time" {
            return invalid(
                "recurring tasks cannot be dependency targets because they never reach done",
            );
        }
    }
    Ok(())
}

fn write_dependency_links(
    connection: &Connection,
    project_id: &Id,
    task_id: Id,
    kind: &str,
    ids: &[Id],
) -> StoreResult<()> {
    connection.execute(
        "DELETE FROM task_dependencies WHERE task_id=?1 AND kind=?2 AND project_id=?3",
        params![task_id, kind, project_id],
    )?;
    for &id in ids {
        connection.execute(
            "INSERT INTO task_dependencies (task_id, depends_on_task_id, kind, project_id) VALUES (?1, ?2, ?3, ?4)",
            params![task_id, id, kind, project_id],
        )?;
    }
    Ok(())
}

fn reject_cycle(connection: &Connection, project_id: &Id, task_id: Id) -> StoreResult<()> {
    let cycle: bool = connection.query_row(
        "WITH RECURSIVE reachable(id) AS (SELECT depends_on_task_id FROM task_dependencies WHERE task_id=?1 AND project_id=?2 UNION SELECT d.depends_on_task_id FROM task_dependencies d JOIN reachable r ON d.task_id=r.id WHERE d.project_id=?2) SELECT EXISTS(SELECT 1 FROM reachable WHERE id=?1)",
        params![task_id, project_id], |row| row.get(0),
    )?;
    if cycle {
        invalid("task dependency would create a cycle across before_start/before_done links")
    } else {
        Ok(())
    }
}

fn linked_ids(
    connection: &Connection,
    project_id: &Id,
    sql: &str,
    task_id: Id,
    kind: &str,
) -> StoreResult<Vec<Id>> {
    let mut statement = connection.prepare(sql)?;
    Ok(statement
        .query_map(params![task_id, kind, project_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn task_by_id(connection: &Connection, project_id: &Id, id: Id) -> StoreResult<Task> {
    let mut task = connection
        .query_row(
            "SELECT * FROM tasks WHERE id=?1 AND project_id=?2",
            params![id, project_id],
            |row| {
                Ok(Task {
                    project_id: row.get("project_id")?,
                    topics: vec![],
                    parent_task_id: row.get("parent_task_id")?,
                    kind: enum_column(row, "kind")?,
                    priority: enum_column(row, "priority")?,
                    trigger_event: row.get("trigger_event")?,
                    id: row.get("id")?,
                    title: row.get("title")?,
                    problem_or_goal: row.get("problem_or_goal")?,
                    design: row.get("design")?,
                    acceptance_criteria: json_column(row, "acceptance_criteria")?,
                    alternatives_rejected: row.get("alternatives_rejected")?,
                    status: enum_column(row, "status")?,
                    progress: row.get("progress")?,
                    context_source_ids: vec![],
                    prerequisite_task_ids: vec![],
                    completion_task_ids: vec![],
                    revision: row.get("revision")?,
                    created_at: row.get("created_at")?,
                    updated_at: row.get("updated_at")?,
                })
            },
        )
        .optional()?
        .ok_or(StoreError::NotFound { entity: "task", id })?;
    task.topics = record_topics(connection, project_id, "task", id)?;
    let mut statement = connection.prepare(
        "SELECT source_id FROM task_context_sources WHERE task_id=?1 AND project_id=?2 ORDER BY source_id",
    )?;
    task.context_source_ids = statement
        .query_map(params![id, project_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let dependency_sql = "SELECT depends_on_task_id FROM task_dependencies WHERE task_id=?1 AND kind=?2 AND project_id=?3 ORDER BY depends_on_task_id";
    task.prerequisite_task_ids =
        linked_ids(connection, project_id, dependency_sql, id, "before_start")?;
    task.completion_task_ids =
        linked_ids(connection, project_id, dependency_sql, id, "before_done")?;
    Ok(task)
}

fn task_snapshot(task: &Task) -> TaskSnapshot {
    TaskSnapshot {
        id: task.id,
        project_id: task.project_id,
        parent_task_id: task.parent_task_id,
        kind: task.kind,
        priority: task.priority,
        trigger_event: task.trigger_event.clone(),
        title: task.title.clone(),
        problem_or_goal: task.problem_or_goal.clone(),
        design: task.design.clone(),
        acceptance_criteria: task.acceptance_criteria.clone(),
        alternatives_rejected: task.alternatives_rejected.clone(),
        status: task.status,
        progress: task.progress.clone(),
        revision: task.revision,
        created_at: task.created_at.clone(),
        updated_at: task.updated_at.clone(),
        topics: task
            .topics
            .iter()
            .map(|topic| TopicAllocation {
                id: topic.id,
                name: topic.name.clone(),
            })
            .collect(),
        context_source_ids: task.context_source_ids.clone(),
        prerequisite_task_ids: task.prerequisite_task_ids.clone(),
        completion_task_ids: task.completion_task_ids.clone(),
    }
}

fn source_snapshot(source: &Source) -> SourceSnapshot {
    SourceSnapshot {
        id: source.id,
        project_id: source.project_id,
        name: source.name.clone(),
        description: source.description.clone(),
        content: source.content.clone(),
        locator: source.locator.clone(),
        context_policy: source.context_policy,
        action: source.action.clone(),
        revision: source.revision,
        created_at: source.created_at.clone(),
        updated_at: source.updated_at.clone(),
        topics: source
            .topics
            .iter()
            .map(|topic| TopicAllocation {
                id: topic.id,
                name: topic.name.clone(),
            })
            .collect(),
    }
}

fn dependency_state(connection: &Connection, task: &Task) -> StoreResult<DependencyState> {
    let sql = "SELECT d.depends_on_task_id FROM task_dependencies d JOIN tasks t ON d.depends_on_task_id=t.id WHERE d.task_id=?1 AND d.kind=?2 AND d.project_id=?3 AND t.project_id=?3 AND t.status!='done' ORDER BY d.depends_on_task_id";
    let unmet_prerequisite_task_ids =
        linked_ids(connection, &task.project_id, sql, task.id, "before_start")?;
    let unmet_completion_task_ids =
        linked_ids(connection, &task.project_id, sql, task.id, "before_done")?;
    // Read the materialized projection; compute only if an older write predates it.
    let ready_to_start = connection
        .query_row(
            "SELECT ready_to_start FROM task_readiness WHERE project_id=?1 AND task_id=?2",
            params![task.project_id, task.id],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .map(|ready| ready != 0)
        .unwrap_or_else(|| {
            task.kind == TaskKind::OneTime
                && task.status == TaskStatus::Todo
                && unmet_prerequisite_task_ids.is_empty()
        });
    Ok(DependencyState {
        ready_to_start,
        unmet_prerequisite_task_ids,
        unmet_completion_task_ids,
    })
}

fn task_comment_by_id(
    connection: &Connection,
    project_id: &Id,
    task_id: Id,
    id: Id,
) -> StoreResult<TaskComment> {
    let mut comment = connection
        .query_row(
            "SELECT * FROM task_comments WHERE id=?1 AND project_id=?2 AND task_id=?3",
            params![id, project_id, task_id],
            |row| {
                let execution_result = if row.get::<_, Option<String>>("outcome")?.is_some() {
                    Some(ExecutionResult {
                        outcome: enum_column(row, "outcome")?,
                        output_source_ids: vec![],
                    })
                } else {
                    None
                };
                Ok(TaskComment {
                    id: row.get("id")?,
                    project_id: row.get("project_id")?,
                    task_id: row.get("task_id")?,
                    task_revision: row.get("task_revision")?,
                    body: row.get("body")?,
                    reply_to_comment_id: row.get("reply_to_comment_id")?,
                    recorded_at: row.get("recorded_at")?,
                    execution_result,
                })
            },
        )
        .optional()?
        .ok_or(StoreError::NotFound {
            entity: "task comment",
            id,
        })?;
    if let Some(result) = &mut comment.execution_result {
        let mut statement = connection.prepare(
            "SELECT source_id FROM task_comment_sources WHERE comment_id=?1 AND project_id=?2 ORDER BY source_id",
        )?;
        result.output_source_ids = statement
            .query_map(params![id, project_id], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    Ok(comment)
}

fn task_comments(
    connection: &Connection,
    project_id: &Id,
    task_id: Id,
    before_id: Option<Id>,
    has_execution_result: Option<bool>,
    limit: i64,
) -> StoreResult<Vec<TaskComment>> {
    let mut statement = connection.prepare(
        "SELECT id FROM task_comments WHERE project_id=?1 AND task_id=?2 AND (?3 IS NULL OR id < ?3) AND (?4 IS NULL OR (outcome IS NOT NULL)=?4) ORDER BY id DESC LIMIT ?5",
    )?;
    let ids = statement
        .query_map(
            params![project_id, task_id, before_id, has_execution_result, limit],
            |row| row.get::<_, Id>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.into_iter()
        .map(|id| task_comment_by_id(connection, project_id, task_id, id))
        .collect()
}

fn latest_task_execution(
    connection: &Connection,
    project_id: &Id,
    task_id: Id,
    successful: bool,
) -> StoreResult<Option<TaskComment>> {
    let sql = if successful {
        "SELECT id FROM task_comments WHERE project_id=?1 AND task_id=?2 AND outcome IN ('success', 'no_change') ORDER BY id DESC LIMIT 1"
    } else {
        "SELECT id FROM task_comments WHERE project_id=?1 AND task_id=?2 AND outcome IS NOT NULL ORDER BY id DESC LIMIT 1"
    };
    let id = connection
        .query_row(sql, params![project_id, task_id], |row| row.get::<_, Id>(0))
        .optional()?;
    id.map(|id| task_comment_by_id(connection, project_id, task_id, id))
        .transpose()
}

fn source_by_id(connection: &Connection, project_id: &Id, id: Id) -> StoreResult<Source> {
    let mut source = connection
        .query_row(
            "SELECT * FROM sources WHERE id=?1 AND project_id=?2",
            params![id, project_id],
            |row| {
                Ok(Source {
                    project_id: row.get("project_id")?,
                    topics: vec![],
                    id: row.get("id")?,
                    name: row.get("name")?,
                    description: row.get("description")?,
                    content: row.get("content")?,
                    locator: row.get("locator")?,
                    context_policy: enum_column(row, "context_policy")?,
                    action: optional_json_column(row, "action")?,
                    revision: row.get("revision")?,
                    created_at: row.get("created_at")?,
                    updated_at: row.get("updated_at")?,
                })
            },
        )
        .optional()?
        .ok_or(StoreError::NotFound {
            entity: "source",
            id,
        })?;
    source.topics = record_topics(connection, project_id, "source", id)?;
    Ok(source)
}

fn descriptor(source: &Source) -> SourceDescriptor {
    SourceDescriptor {
        project_id: source.project_id,
        topics: source.topics.clone(),
        id: source.id,
        name: source.name.clone(),
        description: source.description.clone(),
        representation: if source.content.is_some() {
            Representation::Inline
        } else {
            Representation::External
        },
        context_policy: source.context_policy,
        has_action: source.action.is_some(),
        revision: source.revision,
    }
}

fn current_decisions(connection: &Connection, project_id: &Id) -> StoreResult<Vec<Decision>> {
    let mut statement = connection.prepare("SELECT d.id, d.project_id, d.statement, d.rationale, d.alternatives_rejected, d.supersedes_id, d.created_at, 1 AS is_current, d.id AS current_decision_id FROM decisions d WHERE d.project_id=?1 AND NOT EXISTS(SELECT 1 FROM decisions successor WHERE successor.supersedes_id=d.id) ORDER BY d.id")?;
    let mut decisions = statement
        .query_map([project_id], map_decision)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for decision in &mut decisions {
        decision.topics = record_topics(connection, project_id, "decision", decision.id)?;
    }
    Ok(decisions)
}

fn current_decision_id(
    connection: &Connection,
    project_id: &Id,
    decision_id: Id,
) -> StoreResult<Id> {
    Ok(connection.query_row(
        "WITH RECURSIVE chain(id) AS (
            SELECT id FROM decisions WHERE id=?1 AND project_id=?2
            UNION ALL
            SELECT successor.id FROM decisions successor
            JOIN chain ON successor.supersedes_id=chain.id
            WHERE successor.project_id=?2
        )
        SELECT chain.id FROM chain
        WHERE NOT EXISTS (
            SELECT 1 FROM decisions successor
            WHERE successor.supersedes_id=chain.id AND successor.project_id=?2
        )",
        params![decision_id, project_id],
        |row| row.get(0),
    )?)
}

fn map_decision(row: &Row<'_>) -> rusqlite::Result<Decision> {
    Ok(Decision {
        project_id: row.get("project_id")?,
        topics: vec![],
        id: row.get("id")?,
        statement: row.get("statement")?,
        rationale: row.get("rationale")?,
        alternatives_rejected: row.get("alternatives_rejected")?,
        supersedes_id: row.get("supersedes_id")?,
        created_at: row.get("created_at")?,
        is_current: row.get("is_current")?,
        current_decision_id: row.get("current_decision_id")?,
    })
}

fn timestamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn status_name(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Todo => "todo",
        TaskStatus::InProgress => "in_progress",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Done => "done",
        TaskStatus::Active => "active",
        TaskStatus::Paused => "paused",
    }
}

fn kind_name(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::OneTime => "one_time",
        TaskKind::Recurring => "recurring",
    }
}

fn priority_name(priority: TaskPriority) -> &'static str {
    match priority {
        TaskPriority::Low => "low",
        TaskPriority::Medium => "medium",
        TaskPriority::High => "high",
    }
}

fn outcome_name(outcome: ActionOutcome) -> &'static str {
    match outcome {
        ActionOutcome::Success => "success",
        ActionOutcome::NoChange => "no_change",
        ActionOutcome::Failure => "failure",
    }
}

fn policy_name(policy: ContextPolicy) -> &'static str {
    match policy {
        ContextPolicy::Always => "always",
        ContextPolicy::WhenRelevant => "when_relevant",
    }
}

fn encode(value: &impl Serialize) -> StoreResult<String> {
    Ok(serde_json::to_string(value)?)
}

fn encode_optional<T: Serialize>(value: &Option<T>) -> StoreResult<Option<String>> {
    value.as_ref().map(encode).transpose()
}

fn decode_column<T: DeserializeOwned>(
    row: &Row<'_>,
    column: &str,
    value: &str,
) -> rusqlite::Result<T> {
    serde_json::from_str(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            row.as_ref().column_index(column).unwrap_or(0),
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn json_column<T: DeserializeOwned>(row: &Row<'_>, column: &str) -> rusqlite::Result<T> {
    decode_column(row, column, &row.get::<_, String>(column)?)
}

fn optional_json_column<T: DeserializeOwned>(
    row: &Row<'_>,
    column: &str,
) -> rusqlite::Result<Option<T>> {
    row.get::<_, Option<String>>(column)?
        .map(|value| decode_column(row, column, &value))
        .transpose()
}

fn enum_column<T: DeserializeOwned>(row: &Row<'_>, column: &str) -> rusqlite::Result<T> {
    let value: String = row.get(column)?;
    decode_column(row, column, &serde_json::Value::String(value).to_string())
}
