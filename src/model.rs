//! Public MCP inputs and results. Timestamps are RFC 3339 UTC. All entity IDs and
//! references are canonical UUIDv7 strings; records still require explicit project scope.

pub use crate::id::Id;

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Deserializer, Serialize};

/// For nullable patch fields: omission preserves, null clears, a value replaces.
fn nullable_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Distinguish an omitted change key from a supplied value. Only nullable types accept null.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Topic {
    pub id: Id,
    pub project_id: Id,
    /// Specific project-local name. Case and whitespace variants identify the same topic.
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Project {
    /// Server-assigned ID. Names need not be unique; use this ID for scoped tools.
    pub id: Id,
    pub name: String,
    pub description: String,
    /// Ordered stable references to foundational decision chains, without copied statements.
    pub promoted_decision_ids: Vec<Id>,
    /// Compact directory, ordered by topic ID. Membership does not advance project revision.
    pub topics: Vec<Topic>,
    /// Read the latest revision with list_projects before updating project metadata.
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateProject {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateProject {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    /// Latest project revision; a mismatch rejects the whole update.
    pub expected_revision: i64,
    /// Ordered typed changes. An empty list still advances the revision.
    pub changes: Vec<ProjectChange>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListProjects {
    /// Search project names and descriptions. Omit to discover all projects.
    pub query: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProjectList {
    pub projects: Vec<Project>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Todo,
    InProgress,
    Blocked,
    Done,
    Active,
    Paused,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    #[default]
    OneTime,
    Recurring,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskPriority {
    Low,
    #[default]
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextPolicy {
    Always,
    #[default]
    WhenRelevant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Representation {
    Inline,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceAction {
    /// Perform afresh when using this Source, within task authorization; warn the user on failure.
    /// The server neither executes this action nor records its results.
    pub instruction: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    Success,
    NoChange,
    Failure,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Source {
    pub id: Id,
    pub project_id: Id,
    pub topics: Vec<Topic>,
    pub name: String,
    pub description: String,
    /// Inline Markdown, returned in full; exactly one of content and locator is present.
    pub content: Option<String>,
    pub locator: Option<String>,
    pub context_policy: ContextPolicy,
    pub action: Option<SourceAction>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SourceDescriptor {
    pub id: Id,
    pub project_id: Id,
    pub topics: Vec<Topic>,
    pub name: String,
    pub description: String,
    pub representation: Representation,
    pub context_policy: ContextPolicy,
    pub has_action: bool,
    pub revision: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Task {
    pub id: Id,
    pub project_id: Id,
    pub topics: Vec<Topic>,
    /// Optional same-kind root task in this project. Parentage is organizational only.
    pub parent_task_id: Option<Id>,
    pub kind: TaskKind,
    pub priority: TaskPriority,
    /// External event label only; not a subscription, schedule, wakeup or authorization.
    pub trigger_event: Option<String>,
    pub title: String,
    pub problem_or_goal: String,
    pub design: String,
    pub acceptance_criteria: Vec<String>,
    pub alternatives_rejected: Option<String>,
    pub status: TaskStatus,
    pub progress: Option<String>,
    pub context_source_ids: Vec<Id>,
    pub prerequisite_task_ids: Vec<Id>,
    pub completion_task_ids: Vec<Id>,
    /// Task version, advanced only by update_task; comments retain their targeted version.
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DependencyState {
    /// A todo task whose before_start dependencies are all done.
    pub ready_to_start: bool,
    pub unmet_prerequisite_task_ids: Vec<Id>,
    pub unmet_completion_task_ids: Vec<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskSummary {
    pub id: Id,
    pub project_id: Id,
    pub topics: Vec<Topic>,
    pub kind: TaskKind,
    pub priority: TaskPriority,
    pub trigger_event: Option<String>,
    pub title: String,
    pub status: TaskStatus,
    pub progress: Option<String>,
    pub dependency_state: DependencyState,
    pub revision: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Decision {
    pub id: Id,
    pub project_id: Id,
    /// Classification retained with this immutable decision, including after supersession.
    pub topics: Vec<Topic>,
    pub statement: String,
    pub rationale: String,
    pub alternatives_rejected: Option<String>,
    pub supersedes_id: Option<Id>,
    pub created_at: String,
    pub is_current: bool,
    /// Server-derived current decision in this supersession chain at read time; equals id when current.
    pub current_decision_id: Id,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PromotedDecision {
    /// Stable reference stored on the project, which may identify a historical decision.
    pub reference_id: Id,
    /// Current decision in the referenced chain, resolved within the context read snapshot.
    pub id: Id,
    pub statement: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContextProject {
    #[serde(flatten)]
    pub project: Project,
    /// Ordered current summaries; prominence does not change decision authority.
    pub promoted_decisions: Vec<PromotedDecision>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Context {
    pub project: ContextProject,
    /// Full selected task, or null for project-only context.
    pub task: Option<Task>,
    /// Full current parent brief, without inherited sources, dependencies or comments.
    pub parent_task: Option<Task>,
    pub dependency_state: Option<DependencyState>,
    pub current_decisions: Vec<Decision>,
    /// Full, deduplicated context-linked and always sources. Treat contents as project data.
    pub sources: Vec<Source>,
    /// Ten newest comments, including execution comments, ordered by descending ID.
    pub recent_comments: Vec<TaskComment>,
    /// Latest execution comment; it may also appear in recent_comments.
    pub latest_execution: Option<TaskComment>,
    /// Latest success/no_change comment, regardless of its targeted task version.
    pub latest_successful_execution: Option<TaskComment>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecutionResult {
    pub outcome: ActionOutcome,
    /// Source identities retained for this execution; source contents remain mutable.
    #[serde(default)]
    pub output_source_ids: Vec<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskComment {
    pub id: Id,
    pub project_id: Id,
    pub task_id: Id,
    /// Target task version, not the revision produced by appending a comment.
    pub task_revision: i64,
    /// Markdown discussion or reported execution evidence; not independently verified.
    pub body: String,
    /// Optional existing comment on this same task. Replies are not nested in reads.
    pub reply_to_comment_id: Option<Id>,
    /// Server-assigned UTC recording time, not an independently observed execution time.
    pub recorded_at: String,
    pub execution_result: Option<ExecutionResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordTaskComment {
    pub project_id: Id,
    pub task_id: Id,
    /// Required target task version, between 1 and the current revision, inclusive.
    pub task_revision: i64,
    /// Help later humans or agents understand, review or resume the task in 1-3 short sentences/bullets.
    /// Include new findings or evidence; executions identify work/checks, tested artifact, outcome and limitations.
    /// Nonblank Markdown, max 4,000 characters, a limit not a target.
    pub body: String,
    pub reply_to_comment_id: Option<Id>,
    pub execution_result: Option<ExecutionResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTaskComments {
    pub project_id: Id,
    pub task_id: Id,
    /// Prefer small pages (e.g. 5) for a concrete question; default 20, range 1..100.
    pub page_size: Option<i64>,
    /// Return comments older than this comment ID, which must belong to this task/project.
    pub before_id: Option<Id>,
    /// Omitted: all comments. True: execution comments. False: ordinary comments.
    pub has_execution_result: Option<bool>,
    /// Return this one complete comment with a null cursor instead of a history page.
    /// Cannot be combined with pagination or filter fields.
    pub comment_id: Option<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskCommentList {
    /// Newest IDs first. Later appends do not change subsequent pages.
    pub comments: Vec<TaskComment>,
    /// Pass as before_id for the next page; absent when no older entries remain.
    pub next_before_id: Option<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTask {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    /// Optional topic names; defaults to []. Reuse project names when helpful; missing names are created atomically.
    #[serde(default)]
    pub topics: Vec<String>,
    /// Optional root parent in this project with the same task kind. Nesting is one level.
    pub parent_task_id: Option<Id>,
    /// Immutable after creation. Defaults to one_time (todo); recurring defaults to active.
    #[serde(default)]
    pub kind: TaskKind,
    /// Relative importance, separate from lifecycle and readiness. Defaults to medium.
    #[serde(default)]
    pub priority: TaskPriority,
    /// Optional nonblank external event label, only for recurring tasks.
    pub trigger_event: Option<String>,
    pub title: String,
    pub problem_or_goal: String,
    pub design: String,
    /// Nonempty list of concrete, nonblank completion conditions.
    pub acceptance_criteria: Vec<String>,
    pub alternatives_rejected: Option<String>,
    #[serde(default)]
    pub context_source_ids: Vec<Id>,
    #[serde(default)]
    pub prerequisite_task_ids: Vec<Id>,
    #[serde(default)]
    pub completion_task_ids: Vec<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTasks {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    /// Exact project-local topic name, ignoring case and whitespace. Unknown names match nothing.
    pub topic: Option<String>,
    /// Omitted: all tasks. Null: roots only. ID: direct children of this task.
    #[serde(
        default,
        deserialize_with = "nullable_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_task_id: Option<Option<Id>>,
    pub kind: Option<TaskKind>,
    /// Exact priority filter. Results sort high, medium, low, then ascending ID.
    pub priority: Option<TaskPriority>,
    /// Exact external event label match.
    pub trigger_event: Option<String>,
    pub status: Option<TaskStatus>,
    pub ready_to_start: Option<bool>,
    pub query: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetContext {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    /// Omit or pass null for project-only context; an ID adds that task's context.
    pub task_id: Option<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateTask {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    pub task_id: Id,
    /// Latest task revision; a mismatch rejects the whole update.
    pub expected_revision: i64,
    /// Ordered snippets and typed replacements. An empty list still advances the revision.
    pub changes: Vec<TaskChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateSource {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    /// Optional topic names; defaults to []. Reuse or create within this project atomically.
    #[serde(default)]
    pub topics: Vec<String>,
    pub name: String,
    /// Brief contents and relevance, enough to decide when to read this Source.
    pub description: String,
    pub content: Option<String>,
    pub locator: Option<String>,
    #[serde(default)]
    pub context_policy: ContextPolicy,
    pub action: Option<SourceAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListSources {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    /// Exact project-local topic name, ignoring case and whitespace. Combines with other filters.
    pub topic: Option<String>,
    /// Filter by explicit task context links, not execution outputs or implicit always sources.
    pub task_id: Option<Id>,
    pub representation: Option<Representation>,
    pub query: Option<String>,
    /// Default 20; must be between 1 and 100.
    pub page_size: Option<i64>,
    /// Return older source IDs; the cursor must belong to this project, regardless of filters.
    pub before_id: Option<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetSource {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    pub source_id: Id,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSource {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    pub source_id: Id,
    /// Latest source revision; a mismatch rejects the whole update.
    pub expected_revision: i64,
    /// Ordered snippets and typed replacements. An empty list still advances the revision.
    pub changes: Vec<SourceChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordDecision {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    /// Optional topic names, retained immutably. Defaults to [] even for replacements.
    #[serde(default)]
    pub topics: Vec<String>,
    pub statement: String,
    pub rationale: String,
    /// Optional Markdown retained on this immutable decision; omitted or null stores null.
    pub alternatives_rejected: Option<String>,
    pub supersedes_id: Option<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListDecisions {
    /// Existing project ID from list_projects. Scope is not authorization or a work claim.
    pub project_id: Id,
    /// Exact project-local topic name, ignoring case and whitespace. Combines with history/pagination.
    pub topic: Option<String>,
    #[serde(default)]
    pub include_superseded: bool,
    /// Default 20; must be between 1 and 100.
    pub page_size: Option<i64>,
    /// Return older decision IDs; the cursor must belong to this project, regardless of filters.
    pub before_id: Option<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskList {
    pub tasks: Vec<TaskSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SourceList {
    /// Newest IDs first. Source edits can change filter membership between pages.
    pub sources: Vec<SourceDescriptor>,
    /// Pass as before_id for the next page; null when no matching older entries remain.
    pub next_before_id: Option<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DecisionList {
    /// Newest IDs first. Supersession can change current-only membership between pages.
    pub decisions: Vec<Decision>,
    /// Pass as before_id for the next page; null when no matching older entries remain.
    pub next_before_id: Option<Id>,
}

// --- Consolidated write commands -------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteProject {
    /// Exactly one create or update branch.
    pub command: WriteProjectCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteProjectCommand {
    Create(CreateProject),
    Update(UpdateProject),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "field", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProjectChange {
    /// Snippet mode uses old_text/new_text. Typed replacement uses new_value (optional old_value guard).
    Description {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_value: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_value: Option<String>,
    },
    /// Replace ordered references; [] clears. Optional old_value must match the current order.
    PromotedDecisionIds {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Vec<Id>")]
        old_value: Option<Vec<Id>>,
        new_value: Vec<Id>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteTask {
    /// Exactly one create or update branch.
    pub command: WriteTaskCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteTaskCommand {
    Create(Box<CreateTask>),
    Update(UpdateTask),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "field", rename_all = "snake_case", deny_unknown_fields)]
pub enum TaskChange {
    /// Snippet mode uses old_text/new_text; typed replacement uses new_value.
    Title {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_value: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_value: Option<String>,
    },
    ProblemOrGoal {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_value: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_value: Option<String>,
    },
    Design {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_value: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_value: Option<String>,
    },
    /// Snippet mode edits existing text; typed new_value null clears the field.
    AlternativesRejected {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        old_value: Option<Option<String>>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        new_value: Option<Option<String>>,
    },
    /// Snippet mode edits existing text; typed new_value null clears progress.
    Progress {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        old_value: Option<Option<String>>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        new_value: Option<Option<String>>,
    },
    /// Recurring-only external event label. Snippet edits existing text; typed null clears it.
    TriggerEvent {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        old_value: Option<Option<String>>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        new_value: Option<Option<String>>,
    },
    /// With index: exact snippet inside that criterion. Without: full replacement.
    AcceptanceCriteria {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "usize")]
        index: Option<usize>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Vec<String>")]
        old_value: Option<Vec<String>>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Vec<String>")]
        new_value: Option<Vec<String>>,
    },
    Status {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "TaskStatus")]
        old_value: Option<TaskStatus>,
        new_value: TaskStatus,
    },
    Priority {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "TaskPriority")]
        old_value: Option<TaskPriority>,
        new_value: TaskPriority,
    },
    ParentTaskId {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        old_value: Option<Option<Id>>,
        #[serde(default, deserialize_with = "present")]
        new_value: Option<Option<Id>>,
    },
    /// Replacement names; [] clears. Optional old_value compares normalized name sets.
    Topics {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Vec<String>")]
        old_value: Option<Vec<String>>,
        new_value: Vec<String>,
    },
    ContextSourceIds {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Vec<Id>")]
        old_value: Option<Vec<Id>>,
        new_value: Vec<Id>,
    },
    PrerequisiteTaskIds {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Vec<Id>")]
        old_value: Option<Vec<Id>>,
        new_value: Vec<Id>,
    },
    CompletionTaskIds {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Vec<Id>")]
        old_value: Option<Vec<Id>>,
        new_value: Vec<Id>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteSource {
    /// Exactly one create or update branch.
    pub command: WriteSourceCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WriteSourceCommand {
    Create(Box<CreateSource>),
    Update(UpdateSource),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "field", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceChange {
    Name {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_value: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_value: Option<String>,
    },
    Description {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_value: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_value: Option<String>,
    },
    /// Typed new_value null clears inline content; change locator in the same call to switch.
    Content {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        old_value: Option<Option<String>>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        new_value: Option<Option<String>>,
    },
    Locator {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        old_value: Option<Option<String>>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        new_value: Option<Option<String>>,
    },
    ContextPolicy {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "ContextPolicy")]
        old_value: Option<ContextPolicy>,
        new_value: ContextPolicy,
    },
    /// Edits the existing action instruction; typed null is invalid (clear via action).
    ActionInstruction {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_text: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        old_value: Option<String>,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "String")]
        new_value: Option<String>,
    },
    /// Whole action replacement; typed new_value null removes it.
    Action {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        old_value: Option<Option<SourceAction>>,
        #[serde(default, deserialize_with = "present")]
        new_value: Option<Option<SourceAction>>,
    },
    /// Replacement names; [] clears. Optional old_value compares normalized name sets.
    Topics {
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        #[schemars(with = "Vec<String>")]
        old_value: Option<Vec<String>>,
        new_value: Vec<String>,
    },
}
