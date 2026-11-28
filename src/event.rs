//! Internal typed event payloads. Events are not exposed through MCP or HTTP.

use crate::model::{
    ActionOutcome, ContextPolicy, Id, SourceAction, TaskKind, TaskPriority, TaskStatus,
};
use serde::{Deserialize, Serialize};

pub(crate) const EVENT_VERSION: i64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventType {
    ProjectCreated,
    ProjectUpdated,
    TaskCreated,
    TaskUpdated,
    SourceCreated,
    SourceUpdated,
    DecisionRecorded,
    CommentRecorded,
    Baseline,
}

impl EventType {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ProjectCreated => "project_created",
            Self::ProjectUpdated => "project_updated",
            Self::TaskCreated => "task_created",
            Self::TaskUpdated => "task_updated",
            Self::SourceCreated => "source_created",
            Self::SourceUpdated => "source_updated",
            Self::DecisionRecorded => "decision_recorded",
            Self::CommentRecorded => "comment_recorded",
            Self::Baseline => "baseline",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "project_created" => Self::ProjectCreated,
            "project_updated" => Self::ProjectUpdated,
            "task_created" => Self::TaskCreated,
            "task_updated" => Self::TaskUpdated,
            "source_created" => Self::SourceCreated,
            "source_updated" => Self::SourceUpdated,
            "decision_recorded" => Self::DecisionRecorded,
            "comment_recorded" => Self::CommentRecorded,
            "baseline" => Self::Baseline,
            _ => return None,
        })
    }

    pub(crate) fn entity_type(self) -> &'static str {
        match self {
            Self::ProjectCreated | Self::ProjectUpdated | Self::Baseline => "project",
            Self::TaskCreated | Self::TaskUpdated => "task",
            Self::SourceCreated | Self::SourceUpdated => "source",
            Self::DecisionRecorded => "decision",
            Self::CommentRecorded => "comment",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TopicAllocation {
    pub id: Id,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProjectSnapshot {
    pub id: Id,
    pub name: String,
    pub description: String,
    pub promoted_decision_ids: Vec<Id>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TaskSnapshot {
    pub id: Id,
    pub project_id: Id,
    pub parent_task_id: Option<Id>,
    pub kind: TaskKind,
    pub priority: TaskPriority,
    pub trigger_event: Option<String>,
    pub title: String,
    pub problem_or_goal: String,
    pub design: String,
    pub acceptance_criteria: Vec<String>,
    pub alternatives_rejected: Option<String>,
    pub status: TaskStatus,
    pub progress: Option<String>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub topics: Vec<TopicAllocation>,
    pub context_source_ids: Vec<Id>,
    pub prerequisite_task_ids: Vec<Id>,
    pub completion_task_ids: Vec<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SourceSnapshot {
    pub id: Id,
    pub project_id: Id,
    pub name: String,
    pub description: String,
    pub content: Option<String>,
    pub locator: Option<String>,
    pub context_policy: ContextPolicy,
    pub action: Option<SourceAction>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub topics: Vec<TopicAllocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DecisionSnapshot {
    pub id: Id,
    pub project_id: Id,
    pub statement: String,
    pub rationale: String,
    pub alternatives_rejected: Option<String>,
    pub supersedes_id: Option<Id>,
    pub created_at: String,
    pub topics: Vec<TopicAllocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CommentSnapshot {
    pub id: Id,
    pub project_id: Id,
    pub task_id: Id,
    pub task_revision: i64,
    pub body: String,
    pub reply_to_comment_id: Option<Id>,
    pub outcome: Option<ActionOutcome>,
    pub recorded_at: String,
    pub output_source_ids: Vec<Id>,
}

/// Resolved edit audit metadata. Offsets are byte positions in the target at application time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AppliedTextEdit {
    pub field: String,
    pub start: usize,
    pub end: usize,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AppliedCriterionEdit {
    pub index: usize,
    pub start: usize,
    pub end: usize,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProjectPayload {
    pub project: ProjectSnapshot,
    pub text_edits: Vec<AppliedTextEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TaskPayload {
    pub task: TaskSnapshot,
    pub text_edits: Vec<AppliedTextEdit>,
    pub criterion_edits: Vec<AppliedCriterionEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SourcePayload {
    pub source: SourceSnapshot,
    pub text_edits: Vec<AppliedTextEdit>,
}

/// One project's complete v17 state, imported as a versioned baseline event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProjectBaseline {
    pub project: ProjectSnapshot,
    pub topics: Vec<TopicAllocation>,
    pub tasks: Vec<TaskSnapshot>,
    pub sources: Vec<SourceSnapshot>,
    pub decisions: Vec<DecisionSnapshot>,
    pub comments: Vec<CommentSnapshot>,
}
