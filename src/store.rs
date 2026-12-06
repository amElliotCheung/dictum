//! Transactional, project-scoped SQLite storage. The database holds reported work, not a scheduler.

use crate::{id::new_id, model::*};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) const SCHEMA_VERSION: i64 = 20;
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
    #[error("task {task_id} revision {revision} was not found")]
    TaskRevisionNotFound { task_id: Id, revision: i64 },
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
        let project = Project {
            id: new_id(&transaction)?,
            name: input.name,
            description: input.description,
            promoted_decision_ids: vec![],
            topics: vec![],
            revision: 1,
            created_at: now.clone(),
            updated_at: now,
        };
        transaction.execute(
            "INSERT INTO projects (id, name, description, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![project.id, project.name, project.description, project.revision, project.created_at, project.updated_at],
        )?;
        transaction.commit()?;
        Ok(project)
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
        let mut project = project_by_id(&transaction, input.project_id)?;
        check_revision(
            "project",
            project.id,
            input.expected_revision,
            project.revision,
        )?;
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
                        &mut project.description,
                        old_text.as_deref(),
                        new_text.as_deref(),
                        old_value.as_deref(),
                        new_value.as_deref(),
                        "description",
                    )?;
                }
                ProjectChange::PromotedDecisionIds {
                    old_value,
                    new_value,
                } => {
                    typed_change(&mut seen, "promoted_decision_ids")?;
                    if old_value
                        .as_ref()
                        .is_some_and(|old| old != &project.promoted_decision_ids)
                    {
                        return invalid(
                            "promoted_decision_ids old_value does not match the current order",
                        );
                    }
                    project.promoted_decision_ids =
                        resolve_promoted_decisions(&transaction, &project.id, new_value)?;
                }
            }
        }
        required(&project.description, "description")?;
        project.revision += 1;
        project.updated_at = timestamp(Utc::now());
        transaction.execute(
            "UPDATE projects SET description=?1, revision=?2, updated_at=?3 WHERE id=?4",
            params![
                project.description,
                project.revision,
                project.updated_at,
                project.id
            ],
        )?;
        if seen.contains_key("promoted_decision_ids") {
            replace_promoted_decisions(&transaction, &project.id, &project.promoted_decision_ids)?;
        }
        transaction.commit()?;
        Ok(project)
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
            input.prerequisite_task_ids.iter(),
        )?;
        let mut task = Task {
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
            topics: vec![],
            context_source_ids: sorted_ids(&input.context_source_ids),
            prerequisite_task_ids: sorted_ids(&input.prerequisite_task_ids),
        };
        write_task_row(&transaction, &task)?;
        task.topics = resolve_topics(&transaction, &input.project_id, &input.topics)?;
        write_task_links(&transaction, &task)?;
        reject_cycle(&transaction, &input.project_id, id)?;
        save_task_revision(&transaction, &task)?;
        transaction.commit()?;
        Ok(task)
    }

    /// Read the complete stored content of one task revision.
    pub fn get_task_revision(
        &self,
        project_id: &Id,
        task_id: Id,
        revision: i64,
    ) -> StoreResult<Task> {
        if revision < 1 {
            return invalid("revision must be at least 1");
        }
        let mut connection = self.connect()?;
        let transaction = connection.transaction()?;
        ensure_project(&transaction, project_id)?;
        ensure_exists(&transaction, project_id, "task", task_id)?;
        let task = transaction
            .query_row(
                "SELECT snapshot FROM task_revisions WHERE project_id=?1 AND task_id=?2 AND revision=?3",
                params![project_id, task_id, revision],
                |row| json_column(row, "snapshot"),
            )
            .optional()?
            .ok_or(StoreError::TaskRevisionNotFound { task_id, revision })?;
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
        let mut draft = task_by_id(&transaction, &input.project_id, input.task_id)?;
        check_revision("task", draft.id, input.expected_revision, draft.revision)?;
        let previous_status = draft.status;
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
                        apply_snippet(
                            criterion,
                            required_text(old_text.as_deref(), "acceptance_criteria old_text")?,
                            required_text(new_text.as_deref(), "acceptance_criteria new_text")?,
                            &format!("acceptance_criteria[{index}]"),
                        )?;
                        criterion_edited = true;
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
                        draft.id,
                        new_value.iter(),
                    )?;
                    draft.prerequisite_task_ids = sorted_ids(new_value);
                }
            }
        }
        validate_parent(
            &transaction,
            &input.project_id,
            Some(draft.id),
            draft.kind,
            draft.parent_task_id,
        )?;
        validate_brief(
            &draft.title,
            &draft.problem_or_goal,
            &draft.design,
            &draft.acceptance_criteria,
        )?;
        validate_task_lifecycle(draft.kind, draft.status, draft.trigger_event.as_deref())?;
        draft.revision += 1;
        draft.updated_at = timestamp(Utc::now());
        write_task_row(&transaction, &draft)?;
        write_task_links(&transaction, &draft)?;
        reject_cycle(&transaction, &input.project_id, draft.id)?;
        let state = dependency_state(&transaction, &draft)?;
        if draft.status == TaskStatus::InProgress
            && previous_status != TaskStatus::InProgress
            && !state.unmet_prerequisite_task_ids.is_empty()
        {
            return invalid(format!(
                "cannot start task while prerequisite tasks are unfinished: {:?}",
                state.unmet_prerequisite_task_ids
            ));
        }
        if draft.status == TaskStatus::Done {
            let has_success: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM task_comments WHERE project_id=?1 AND task_id=?2 AND outcome IN ('success', 'no_change'))",
                params![input.project_id, draft.id],
                |row| row.get(0),
            )?;
            if !has_success {
                return invalid(
                    "cannot finish task without a successful execution result; append success or no_change with record_task_comment",
                );
            }
            if !state.unmet_prerequisite_task_ids.is_empty() {
                return invalid(format!(
                    "cannot finish task; unmet prerequisite tasks: {:?}",
                    state.unmet_prerequisite_task_ids
                ));
            }
        }
        save_task_revision(&transaction, &draft)?;
        transaction.commit()?;
        Ok(draft)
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
                if !state.unmet_prerequisite_task_ids.is_empty() {
                    return invalid(format!(
                        "cannot record successful execution; unmet prerequisite tasks: {:?}",
                        state.unmet_prerequisite_task_ids
                    ));
                }
            }
        }
        let comment = TaskComment {
            id: new_id(&transaction)?,
            project_id: input.project_id,
            task_id: task.id,
            task_revision: input.task_revision,
            body: input.body,
            reply_to_comment_id: input.reply_to_comment_id,
            recorded_at: timestamp(Utc::now()),
            execution_result: input.execution_result.map(|result| ExecutionResult {
                outcome: result.outcome,
                output_source_ids: sorted_ids(&result.output_source_ids),
            }),
        };
        transaction.execute(
            "INSERT INTO task_comments (id, project_id, task_id, task_revision, body, reply_to_comment_id, outcome, recorded_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                comment.id,
                comment.project_id,
                comment.task_id,
                comment.task_revision,
                comment.body,
                comment.reply_to_comment_id,
                comment.execution_result.as_ref().map(|result| outcome_name(result.outcome)),
                comment.recorded_at,
            ],
        )?;
        if let Some(result) = &comment.execution_result {
            for &source_id in &result.output_source_ids {
                transaction.execute(
                    "INSERT INTO task_comment_sources (project_id, comment_id, source_id) VALUES (?1, ?2, ?3)",
                    params![comment.project_id, comment.id, source_id],
                )?;
            }
        }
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
        let mut source = Source {
            id: new_id(&transaction)?,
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
            topics: vec![],
        };
        write_source_row(&transaction, &source)?;
        source.topics = resolve_topics(&transaction, &input.project_id, &input.topics)?;
        replace_topic_memberships(
            &transaction,
            &input.project_id,
            "source",
            source.id,
            &source.topics,
        )?;
        transaction.commit()?;
        Ok(source)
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
        let mut draft = source_by_id(&transaction, &input.project_id, input.source_id)?;
        check_revision("source", draft.id, input.expected_revision, draft.revision)?;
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
        draft.revision += 1;
        draft.updated_at = timestamp(Utc::now());
        write_source_row(&transaction, &draft)?;
        if seen.contains_key("topics") {
            replace_topic_memberships(
                &transaction,
                &input.project_id,
                "source",
                draft.id,
                &draft.topics,
            )?;
        }
        transaction.commit()?;
        Ok(draft)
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
        let mut decision = Decision {
            id,
            project_id: input.project_id,
            statement: input.statement,
            rationale: input.rationale,
            alternatives_rejected: input.alternatives_rejected,
            supersedes_id: input.supersedes_id,
            created_at: timestamp(Utc::now()),
            topics: vec![],
            is_current: true,
            current_decision_id: id,
        };
        transaction.execute(
            "INSERT INTO decisions (id, project_id, statement, rationale, alternatives_rejected, supersedes_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                decision.id,
                decision.project_id,
                decision.statement,
                decision.rationale,
                decision.alternatives_rejected,
                decision.supersedes_id,
                decision.created_at,
            ],
        )?;
        decision.topics = resolve_topics(&transaction, &input.project_id, &input.topics)?;
        replace_topic_memberships(
            &transaction,
            &input.project_id,
            "decision",
            id,
            &decision.topics,
        )?;
        transaction.commit()?;
        Ok(decision)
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
}

fn write_task_row(connection: &Connection, task: &Task) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO tasks (id, project_id, parent_task_id, kind, priority, trigger_event, title, problem_or_goal, design, acceptance_criteria, alternatives_rejected, status, progress, revision, created_at, updated_at)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
        ON CONFLICT(id) DO UPDATE SET parent_task_id=excluded.parent_task_id, priority=excluded.priority, trigger_event=excluded.trigger_event, title=excluded.title, problem_or_goal=excluded.problem_or_goal, design=excluded.design, acceptance_criteria=excluded.acceptance_criteria, alternatives_rejected=excluded.alternatives_rejected, status=excluded.status, progress=excluded.progress, revision=excluded.revision, updated_at=excluded.updated_at",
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
    Ok(())
}

fn write_task_links(connection: &Connection, task: &Task) -> StoreResult<()> {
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
        &task.prerequisite_task_ids,
    )?;
    Ok(())
}

fn save_task_revision(connection: &Connection, task: &Task) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO task_revisions (project_id, task_id, revision, snapshot) VALUES (?1, ?2, ?3, ?4)",
        params![task.project_id, task.id, task.revision, encode(task)?],
    )?;
    Ok(())
}

fn write_source_row(connection: &Connection, source: &Source) -> StoreResult<()> {
    connection.execute(
        "INSERT INTO sources (id, project_id, name, description, content, locator, context_policy, action, revision, created_at, updated_at)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        ON CONFLICT(id) DO UPDATE SET name=excluded.name, description=excluded.description, content=excluded.content, locator=excluded.locator, context_policy=excluded.context_policy, action=excluded.action, revision=excluded.revision, updated_at=excluded.updated_at",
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
    Ok(())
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
) -> StoreResult<()> {
    if old_text.is_some() || new_text.is_some() {
        if old_value.is_some() || new_value.is_some() {
            return invalid(format!(
                "{field} snippet mode cannot include old_value or new_value"
            ));
        }
        return apply_snippet(
            value,
            required_text(old_text, &format!("{field} old_text"))?,
            required_text(new_text, &format!("{field} new_text"))?,
            field,
        );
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
        return apply_snippet(
            current,
            required_text(old_text, &format!("{field} old_text"))?,
            required_text(new_text, &format!("{field} new_text"))?,
            field,
        );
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
) -> StoreResult<()> {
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
    value.replace_range(start..start + old_text.len(), new_text);
    Ok(())
}

fn sorted_ids(ids: &[Id]) -> Vec<Id> {
    ids.iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn same_topic_names(topics: &[Topic], names: &[String]) -> bool {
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

fn replace_promoted_decisions(
    connection: &Connection,
    project_id: &Id,
    anchors: &[Id],
) -> StoreResult<()> {
    connection.execute(
        "DELETE FROM project_promoted_decisions WHERE project_id=?1",
        [project_id],
    )?;
    for (position, &anchor) in anchors.iter().enumerate() {
        connection.execute(
            "INSERT INTO project_promoted_decisions (project_id, decision_id, position) VALUES (?1, ?2, ?3)",
            params![project_id, anchor, position as i64],
        )?;
    }
    Ok(())
}

fn promoted_decisions(
    connection: &Connection,
    project: &Project,
) -> StoreResult<Vec<PromotedDecision>> {
    project
        .promoted_decision_ids
        .iter()
        .map(|&reference_id| {
            let id = current_decision_id(connection, &project.id, reference_id)?;
            let statement = connection.query_row(
                "SELECT statement FROM decisions WHERE project_id=?1 AND id=?2",
                params![project.id, id],
                |row| row.get(0),
            )?;
            Ok(PromotedDecision {
                reference_id,
                id,
                statement,
            })
        })
        .collect()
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

/// Resolve or create project-local topics inside the caller's write transaction.
fn resolve_topics(
    connection: &Connection,
    project_id: &Id,
    names: &[String],
) -> StoreResult<Vec<Topic>> {
    let mut seen = BTreeSet::new();
    let mut topics = Vec::new();
    for name in names {
        let name = topic_name(name)?;
        let key = name.to_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        let existing = connection
            .query_row(
                "SELECT id, project_id, name FROM topics WHERE project_id=?1 AND name_key=?2",
                params![project_id, key],
                map_topic,
            )
            .optional()?;
        let topic = match existing {
            Some(topic) => topic,
            None => {
                let id = new_id(connection)?;
                connection.execute(
                    "INSERT INTO topics (id, project_id, name, name_key) VALUES (?1, ?2, ?3, ?4)",
                    params![id, project_id, name, key],
                )?;
                Topic {
                    id,
                    project_id: *project_id,
                    name,
                }
            }
        };
        topics.push(topic);
    }
    topics.sort_unstable_by_key(|topic| topic.id);
    Ok(topics)
}

fn replace_topic_memberships(
    connection: &Connection,
    project_id: &Id,
    entity: &str,
    id: Id,
    topics: &[Topic],
) -> StoreResult<()> {
    let (table, column) = topic_relation(entity);
    connection.execute(
        &format!("DELETE FROM {table} WHERE project_id=?1 AND {column}=?2"),
        params![project_id, id],
    )?;
    for topic in topics {
        connection.execute(
            &format!("INSERT INTO {table} (project_id, {column}, topic_id) VALUES (?1, ?2, ?3)"),
            params![project_id, id, topic.id],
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
    ids: &[Id],
) -> StoreResult<()> {
    connection.execute(
        "DELETE FROM task_dependencies WHERE task_id=?1 AND project_id=?2",
        params![task_id, project_id],
    )?;
    for &id in ids {
        connection.execute(
            "INSERT INTO task_dependencies (task_id, depends_on_task_id, project_id) VALUES (?1, ?2, ?3)",
            params![task_id, id, project_id],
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
        invalid("task dependency would create a cycle")
    } else {
        Ok(())
    }
}

fn linked_ids(
    connection: &Connection,
    project_id: &Id,
    sql: &str,
    task_id: Id,
) -> StoreResult<Vec<Id>> {
    let mut statement = connection.prepare(sql)?;
    Ok(statement
        .query_map(params![task_id, project_id], |row| row.get(0))?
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
    let dependency_sql = "SELECT depends_on_task_id FROM task_dependencies WHERE task_id=?1 AND project_id=?2 ORDER BY depends_on_task_id";
    task.prerequisite_task_ids = linked_ids(connection, project_id, dependency_sql, id)?;
    Ok(task)
}

fn dependency_state(connection: &Connection, task: &Task) -> StoreResult<DependencyState> {
    let sql = "SELECT d.depends_on_task_id FROM task_dependencies d JOIN tasks t ON d.depends_on_task_id=t.id WHERE d.task_id=?1 AND d.project_id=?2 AND t.project_id=?2 AND t.status!='done' ORDER BY d.depends_on_task_id";
    let unmet_prerequisite_task_ids = linked_ids(connection, &task.project_id, sql, task.id)?;
    let ready_to_start = task.kind == TaskKind::OneTime
        && task.status == TaskStatus::Todo
        && unmet_prerequisite_task_ids.is_empty();
    Ok(DependencyState {
        ready_to_start,
        unmet_prerequisite_task_ids,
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
