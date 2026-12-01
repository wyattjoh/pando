use std::{
    collections::HashSet,
    env,
    fmt::Write as _,
    fs,
    fs::OpenOptions,
    io::{self, Write},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use fs2::FileExt;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) mod journaled_merge;
mod merge_machine;

use crate::{
    Condition, Worktree, WorktreeKind,
    branch::{Snapshot, TargetError, TargetSource},
    config::{EffectiveConfig, HookPhase},
    git::{
        self, HistoryObservation, LifecycleMutation, LifecycleOutput, LineageLease, Repository,
        RepositoryObservation,
    },
    hash,
    hook::{self, HookOutcome},
    hook_approval,
    protocol::{
        self, BytePath, Diagnostic, Effect, ErrorBody, MutationClass, RecoveryAction,
        RecoveryInvocation,
    },
    render, size, squash, trust, ui,
};

/// Stable, journal-aware merge state exposed to command adapters.
#[derive(Clone, Debug, JsonSchema, Serialize)]
#[allow(clippy::struct_excessive_bools)] // Protocol facts are intentionally explicit, not state switches.
pub struct MergeContext {
    /// Stable Git worktree identity used to bind a plan to its journal.
    pub repository_identity: BytePath,
    pub source_branch: String,
    pub target_branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_branch: Option<String>,
    /// Commit excluded from replay by a planned or journaled restack.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebase_upstream: Option<String>,
    pub phase: MergePhase,
    pub policy: MergePolicy,
    pub source_commit: String,
    pub target_commit: String,
    pub topic_worktree: BytePath,
    pub primary_worktree: BytePath,
    /// The worktree that has the target branch checked out and receives the
    /// fast-forward. It is the primary worktree for an in-place merge.
    pub target_worktree: BytePath,
    pub target_source: MergeTargetSource,
    /// The topic branch is checked out in the primary worktree itself, so the
    /// merge switches that worktree to the target instead of removing anything.
    pub in_place: bool,
    pub cleanup_pending: bool,
    pub journaled: bool,
    pub rebase_active: bool,
    /// The topic will be collapsed into one generated-message commit.
    pub squashes: bool,
    /// Commits between the topic's `HEAD` and the target (or the pinned restack
    /// upstream before a restack). This previews what the squash would collapse.
    pub squash_commits: usize,
    pub squash_generator_configured: bool,
    pub squash_generator_trusted: bool,
    pub pre_merge_hooks_trusted: bool,
    pub pre_remove_hooks_trusted: bool,
}

impl MergeContext {
    fn target_description(&self) -> Option<String> {
        matches!(
            self.target_source,
            MergeTargetSource::Argument | MergeTargetSource::Parent
        )
        .then(|| {
            format!(
                "{} {:?} ({})",
                self.target_source.subject(),
                self.target_branch,
                self.target_source.origin()
            )
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MergePhase {
    Planned,
    Rebase,
    Squash,
    Validation,
    Integration,
    Cleanup,
    Complete,
}

/// Where the merge target branch was selected from.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeTargetSource {
    /// Supplied for this invocation.
    Argument,
    /// Selected from the recorded parent branch.
    Parent,
    /// Pinned by the lifecycle journal of an interrupted merge.
    Journal,
    Local,
    Shared,
    Global,
    /// No layer sets `worktrees.target-branch`, so the target was discovered.
    Fallback,
}

impl MergeTargetSource {
    const fn from_selection(source: TargetSource) -> Self {
        match source {
            TargetSource::Argument => Self::Argument,
            TargetSource::Parent => Self::Parent,
            TargetSource::Local => Self::Local,
            TargetSource::Shared => Self::Shared,
            TargetSource::Global => Self::Global,
            TargetSource::Fallback => Self::Fallback,
        }
    }

    const fn subject(self) -> &'static str {
        match self {
            Self::Argument => "requested target branch",
            Self::Parent => "parent target branch",
            Self::Journal => "journaled target branch",
            Self::Local | Self::Shared | Self::Global => "configured target branch",
            Self::Fallback => "resolved target branch",
        }
    }

    const fn origin(self) -> &'static str {
        match self {
            Self::Argument => "from --into",
            Self::Parent => "from the recorded parent",
            Self::Journal => "pinned when this merge started",
            Self::Local => "from .pando.local.yaml",
            Self::Shared => "from .pando.yaml",
            Self::Global => "from the global config",
            Self::Fallback => "no worktrees.target-branch is configured",
        }
    }
}

/// Why the target branch has no worktree the merge can integrate into.
#[derive(Clone, Copy, Debug, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeTargetProblem {
    /// No registered worktree has the target branch checked out.
    NotCheckedOut,
    /// More than one registered worktree has the target branch checked out.
    Ambiguous,
    /// An in-place merge cannot switch the primary worktree to a target that
    /// another worktree has checked out.
    CheckedOutElsewhere,
    /// The target worktree has uncommitted tracked changes.
    Dirty,
    Locked,
    /// The target worktree is missing, prunable, or unreadable.
    Inaccessible,
}

/// Typed facts for a merge whose target worktree cannot be used.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct MergeTargetLocation {
    pub problem: MergeTargetProblem,
    pub target_branch: String,
    pub target_source: MergeTargetSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_branch: Option<String>,
    pub primary_worktree: BytePath,
    /// The primary worktree's branch, or `None` when it is detached.
    pub primary_branch: Option<String>,
    pub topic_worktree: BytePath,
    /// Every registered worktree that has the target branch checked out.
    pub target_worktrees: Vec<BytePath>,
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
pub struct MergePolicy {
    pub no_rebase: bool,
    pub no_remove: bool,
    pub no_squash: bool,
}

impl MergePolicy {
    #[must_use]
    pub const fn new(no_rebase: bool, no_remove: bool, no_squash: bool) -> Self {
        Self {
            no_rebase,
            no_remove,
            no_squash,
        }
    }

    #[must_use]
    pub const fn removes_topic(self, in_place: bool) -> bool {
        !self.no_remove && !in_place
    }
}

/// Strict version 1 input for the merge lifecycle.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // Each flag is an independent policy opt-out.
pub struct MergeInput {
    #[serde(default)]
    pub into: Option<String>,
    #[serde(default)]
    pub no_rebase: bool,
    #[serde(default)]
    pub no_remove: bool,
    #[serde(default)]
    pub no_squash: bool,
    #[serde(default)]
    pub dry_run: bool,
}

impl MergeInput {
    #[must_use]
    pub const fn policy(&self) -> MergePolicy {
        MergePolicy::new(self.no_rebase, self.no_remove, self.no_squash)
    }
}

/// Public result shared by human and JSON merge adapters.
#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum MergeResult {
    DryRun {
        plan: String,
        policy: MergePolicy,
        ready: bool,
        approval_required: bool,
    },
    InPlace {
        destination: Option<BytePath>,
    },
    Removed {
        destination: Option<BytePath>,
    },
    Retained {
        destination: Option<BytePath>,
    },
}

/// Stable merge failure rendered by protocol adapters.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct MergeError {
    pub code: String,
    pub message: String,
}

impl From<MergeError> for ErrorBody {
    fn from(error: MergeError) -> Self {
        Self {
            code: error.code,
            message: error.message,
        }
    }
}

/// One exact hook command awaiting merge approval.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct MergeApprovalCommand {
    pub name: Option<String>,
    pub command: String,
}

/// Hook trust facts preserved when a merge is blocked before mutation.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct MergeApprovalContext {
    pub phase: String,
    pub commands: Vec<MergeApprovalCommand>,
    pub repository: String,
    pub identity: String,
}

/// Adapter-neutral context for every merge outcome shape in protocol version 1.
#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(untagged)]
pub enum MergeOutcomeContext {
    Unavailable {},
    TargetUnavailable(MergeTargetLocation),
    Lifecycle(MergeContext),
    Approval {
        #[serde(flatten)]
        lifecycle: MergeContext,
        approval: MergeApprovalContext,
    },
    Completed {
        initial: MergeContext,
        phase: MergePhase,
    },
}

/// Complete command-owned merge outcome before presentation adaptation.
#[derive(Debug)]
pub struct MergeOutcome {
    pub result: std::result::Result<MergeResult, MergeError>,
    pub context: MergeOutcomeContext,
    pub effects: Vec<Effect>,
    pub diagnostics: Vec<Diagnostic>,
    pub recovery: Vec<RecoveryAction<protocol::Request<MergeInput>>>,
    destination: Option<PathBuf>,
}

/// Stable version 1 merge protocol catalogs owned by the merge command.
pub const MERGE_ERRORS: &[&str] = &[
    "json.invalid_request",
    "json.unsupported_schema_version",
    "repository.invalid",
    "merge.primary_forbidden",
    "merge.target_unavailable",
    "merge.invalid_target",
    "merge.target_descendant",
    "merge.parent_unavailable",
    "merge.parent_tip_diverged",
    "merge.dirty",
    "merge.not_fast_forwardable",
    "merge.squash_generator_missing",
    "merge.squash_approval_required",
    "merge.policy_conflict",
    "merge.hook_approval_required",
    "merge.nothing_to_merge",
    "merge.stale_plan",
    "merge.rebase_conflict",
    "merge.validation_failed",
    "merge.cleanup_failed",
    "merge.remove_failed",
    "merge.journal_failed",
    "merge.execution_failed",
    "merge.busy",
    "merge.blocked",
    "trust.read_failed",
];
pub const MERGE_ACTIONS: &[&str] = &[
    "journal",
    "rebase",
    "squash",
    "pre_merge_hooks",
    "fast_forward_merge",
    "reparent_children",
    "pre_remove_hooks",
    "remove_worktree",
    "destination",
    "trust.review",
    "merge.retry",
    "trust.review_squash_generator",
    "worktree.enter_target",
    "worktree.create_target",
    "worktree.switch_primary",
    "git.inspect_branch_parent",
];

#[derive(Clone, Copy, Debug)]
pub enum PreflightFailureKind {
    DuplicateTarget,
    PrimaryForbidden,
    ForceRequired,
    LifecycleActive,
    JournalInvalid,
    UnknownTarget,
    NothingToMerge,
    PolicyConflict,
    SquashGeneratorMissing,
    Dirty,
    NotFastForwardable,
    StalePlan,
    LeaseBusy,
    TargetUnavailable,
    InvalidTarget,
    TargetDescendant,
    ParentUnavailable,
    ParentTipDiverged,
    Blocked,
}
#[derive(Debug)]
pub struct PreflightFailure {
    pub kind: PreflightFailureKind,
    error: anyhow::Error,
    detail: Option<Box<MergePreflightDetail>>,
}
#[derive(Debug)]
enum MergePreflightDetail {
    TargetUnavailable(MergeTargetLocation),
    TargetDescendant { child: String, topic: BytePath },
}
impl std::fmt::Display for PreflightFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.error)
    }
}
impl std::error::Error for PreflightFailure {}
impl From<anyhow::Error> for PreflightFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            kind: PreflightFailureKind::Blocked,
            error,
            detail: None,
        }
    }
}
fn preflight(kind: PreflightFailureKind, message: impl Into<String>) -> PreflightFailure {
    PreflightFailure {
        kind,
        error: anyhow::anyhow!(message.into()),
        detail: None,
    }
}

/// Converts a merge preflight blocker to its stable command outcome.
#[must_use]
pub fn merge_preflight_outcome(error: &PreflightFailure) -> MergeOutcome {
    let code = match error.kind {
        PreflightFailureKind::PolicyConflict => "merge.policy_conflict",
        PreflightFailureKind::Dirty => "merge.dirty",
        PreflightFailureKind::NotFastForwardable => "merge.not_fast_forwardable",
        PreflightFailureKind::NothingToMerge => "merge.nothing_to_merge",
        PreflightFailureKind::SquashGeneratorMissing => "merge.squash_generator_missing",
        PreflightFailureKind::StalePlan => "merge.stale_plan",
        PreflightFailureKind::LeaseBusy => "merge.busy",
        PreflightFailureKind::TargetUnavailable => "merge.target_unavailable",
        PreflightFailureKind::InvalidTarget => "merge.invalid_target",
        PreflightFailureKind::TargetDescendant => "merge.target_descendant",
        PreflightFailureKind::ParentUnavailable => "merge.parent_unavailable",
        PreflightFailureKind::ParentTipDiverged => "merge.parent_tip_diverged",
        _ => "merge.blocked",
    };
    let (context, recovery) = match error.detail.as_deref() {
        Some(MergePreflightDetail::TargetUnavailable(target)) => (
            MergeOutcomeContext::TargetUnavailable(target.clone()),
            target_recovery(target),
        ),
        Some(MergePreflightDetail::TargetDescendant { child, topic }) => (
            MergeOutcomeContext::Unavailable {},
            vec![RecoveryAction {
                action: "git.inspect_branch_parent".into(),
                description: format!(
                    "Inspect the recorded parent of {child:?} before choosing how to proceed"
                ),
                mutation: MutationClass::None,
                requires_human_approval: false,
                invocation: RecoveryInvocation {
                    argv: vec![
                        "git".into(),
                        "config".into(),
                        "--local".into(),
                        "--get".into(),
                        git::branch_parent_config_keys(child)[1].clone(),
                    ],
                    stdin: None,
                    working_directory: Some(topic.clone()),
                },
            }],
        ),
        None => (MergeOutcomeContext::Unavailable {}, Vec::new()),
    };
    MergeOutcome {
        result: Err(MergeError {
            code: code.into(),
            message: error.to_string(),
        }),
        context,
        effects: Vec::new(),
        diagnostics: Vec::new(),
        recovery,
        destination: None,
    }
}

/// Recovery steps for a target worktree the merge cannot use. None of them
/// retries the merge, because each leaves a choice the caller must make first.
fn target_recovery(
    target: &MergeTargetLocation,
) -> Vec<RecoveryAction<protocol::Request<MergeInput>>> {
    let action = |action: &str,
                  description: String,
                  mutation: MutationClass,
                  argv: &[&str],
                  working_directory: &BytePath| RecoveryAction {
        action: action.into(),
        description,
        mutation,
        requires_human_approval: false,
        invocation: RecoveryInvocation {
            argv: argv.iter().map(|&arg| arg.to_owned()).collect(),
            stdin: None,
            working_directory: Some(working_directory.clone()),
        },
    };
    let branch = target.target_branch.as_str();
    match target.problem {
        MergeTargetProblem::NotCheckedOut => vec![
            action(
                "worktree.create_target",
                format!(
                    "Create a worktree for {branch:?} and retry the merge from the topic worktree"
                ),
                MutationClass::Worktree,
                &["pando", "switch", branch],
                &target.topic_worktree,
            ),
            action(
                "worktree.switch_primary",
                format!(
                    "Switch the primary worktree to {branch:?} and retry the merge from the topic worktree"
                ),
                MutationClass::Worktree,
                &["git", "switch", branch],
                &target.primary_worktree,
            ),
        ],
        MergeTargetProblem::Dirty
        | MergeTargetProblem::Locked
        | MergeTargetProblem::CheckedOutElsewhere => vec![action(
            "worktree.enter_target",
            format!(
                "Enter the worktree that has {branch:?} checked out to resolve the reported blocker"
            ),
            MutationClass::None,
            &["pando", "switch", branch],
            &target.topic_worktree,
        )],
        MergeTargetProblem::Ambiguous | MergeTargetProblem::Inaccessible => Vec::new(),
    }
}

type PreflightResult<T> = std::result::Result<T, PreflightFailure>;

#[derive(Debug)]
struct MergeLease {
    file: fs::File,
}

impl Drop for MergeLease {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// Validated, read-only state held behind the journaled merge preparation seam.
#[derive(Debug)]
struct MergePlan {
    _lease: Option<MergeLease>,
    pub repository: Repository,
    pub context: MergeContext,
    pub config: EffectiveConfig,
    /// Where the fast-forward runs and where a removing merge lands.
    target_worktree: PathBuf,
    pub needs_rebase: bool,
    pub(crate) squash: squash::Assessment,
    resuming_squash: bool,
    /// A validated in-place retry already on the exact target checkout.
    resuming_on_target: bool,
    integration: merge_machine::IntegrationRecovery,
    /// Typed lifecycle effects. Planning never attempts or completes one.
    effects: MergeEffects,
}

/// One diagnostic produced by a lifecycle phase.
#[derive(Clone, Debug)]
pub struct MergeDiagnostic {
    pub phase: &'static str,
    pub stream: &'static str,
    pub content: Vec<u8>,
    pub original_size: usize,
    pub truncated: bool,
}

/// Typed failure returned at the plan-to-execution seam.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MergeExecutionFailureKind {
    Busy,
    StalePlan,
    Journal,
    Rebase,
    Squash,
    Validation,
    Integration,
    Cleanup,
    Removal,
    JournalCleanup,
}

/// Result of executing a validated merge plan.
#[derive(Debug)]
pub struct MergeExecutionOutcome {
    pub context: MergeContext,
    pub effects: Vec<Effect>,
    pub diagnostics: Vec<MergeDiagnostic>,
    pub destination: Option<PathBuf>,
    pub failure: Option<(MergeExecutionFailureKind, String)>,
}

impl MergeExecutionOutcome {
    #[must_use]
    pub const fn succeeded(&self) -> bool {
        self.failure.is_none()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MergeFailureMessage {
    ReportedVerbatim,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MergeFailureRecovery {
    RetryPinnedLifecycle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MergeFailureRule {
    phase: MergePhase,
    kind: MergeExecutionFailureKind,
    code: &'static str,
    message: MergeFailureMessage,
    recovery: MergeFailureRecovery,
}

const fn failure_rule(
    phase: MergePhase,
    kind: MergeExecutionFailureKind,
    code: &'static str,
) -> MergeFailureRule {
    MergeFailureRule {
        phase,
        kind,
        code,
        message: MergeFailureMessage::ReportedVerbatim,
        recovery: MergeFailureRecovery::RetryPinnedLifecycle,
    }
}

const MERGE_FAILURE_RULES: &[MergeFailureRule] = &[
    failure_rule(
        MergePhase::Planned,
        MergeExecutionFailureKind::StalePlan,
        "merge.stale_plan",
    ),
    failure_rule(
        MergePhase::Planned,
        MergeExecutionFailureKind::Journal,
        "merge.journal_failed",
    ),
    failure_rule(
        MergePhase::Rebase,
        MergeExecutionFailureKind::Rebase,
        "merge.rebase_conflict",
    ),
    failure_rule(
        MergePhase::Rebase,
        MergeExecutionFailureKind::StalePlan,
        "merge.stale_plan",
    ),
    failure_rule(
        MergePhase::Squash,
        MergeExecutionFailureKind::Journal,
        "merge.journal_failed",
    ),
    failure_rule(
        MergePhase::Squash,
        MergeExecutionFailureKind::Squash,
        "merge.execution_failed",
    ),
    failure_rule(
        MergePhase::Squash,
        MergeExecutionFailureKind::StalePlan,
        "merge.stale_plan",
    ),
    failure_rule(
        MergePhase::Validation,
        MergeExecutionFailureKind::Journal,
        "merge.journal_failed",
    ),
    failure_rule(
        MergePhase::Validation,
        MergeExecutionFailureKind::StalePlan,
        "merge.stale_plan",
    ),
    failure_rule(
        MergePhase::Validation,
        MergeExecutionFailureKind::Validation,
        "merge.validation_failed",
    ),
    failure_rule(
        MergePhase::Integration,
        MergeExecutionFailureKind::Busy,
        "merge.busy",
    ),
    failure_rule(
        MergePhase::Integration,
        MergeExecutionFailureKind::Integration,
        "merge.execution_failed",
    ),
    failure_rule(
        MergePhase::Integration,
        MergeExecutionFailureKind::Journal,
        "merge.journal_failed",
    ),
    failure_rule(
        MergePhase::Integration,
        MergeExecutionFailureKind::StalePlan,
        "merge.stale_plan",
    ),
    failure_rule(
        MergePhase::Cleanup,
        MergeExecutionFailureKind::StalePlan,
        "merge.stale_plan",
    ),
    failure_rule(
        MergePhase::Cleanup,
        MergeExecutionFailureKind::Cleanup,
        "merge.cleanup_failed",
    ),
    failure_rule(
        MergePhase::Cleanup,
        MergeExecutionFailureKind::Removal,
        "merge.remove_failed",
    ),
    failure_rule(
        MergePhase::Cleanup,
        MergeExecutionFailureKind::JournalCleanup,
        "merge.journal_failed",
    ),
    failure_rule(
        MergePhase::Complete,
        MergeExecutionFailureKind::JournalCleanup,
        "merge.journal_failed",
    ),
];

#[derive(Clone, Debug, Eq, PartialEq)]
struct ClassifiedMergeFailure {
    code: &'static str,
    message: String,
    recovery: MergeFailureRecovery,
}

fn classify_execution_failure(
    phase: MergePhase,
    kind: MergeExecutionFailureKind,
    reported: impl std::fmt::Display,
) -> ClassifiedMergeFailure {
    let rule = MERGE_FAILURE_RULES
        .iter()
        .find(|rule| rule.phase == phase && rule.kind == kind)
        .expect("every merge execution failure has one classification rule");
    let message = match rule.message {
        MergeFailureMessage::ReportedVerbatim => reported.to_string(),
    };
    ClassifiedMergeFailure {
        code: rule.code,
        message,
        recovery: rule.recovery,
    }
}

fn merge_diagnostics(diagnostics: Vec<MergeDiagnostic>) -> Vec<Diagnostic> {
    diagnostics
        .into_iter()
        .filter(|diagnostic| !diagnostic.content.is_empty())
        .map(|diagnostic| Diagnostic {
            source: diagnostic.phase.into(),
            stream: diagnostic.stream.into(),
            content: String::from_utf8_lossy(&diagnostic.content).into_owned(),
            original_size: diagnostic.original_size,
            truncated: diagnostic.truncated,
        })
        .collect()
}

fn merge_approval_context(candidate: &hook_approval::Candidate) -> MergeApprovalContext {
    MergeApprovalContext {
        phase: candidate.phase().key().into(),
        commands: candidate
            .commands()
            .iter()
            .map(|step| MergeApprovalCommand {
                name: step.name.clone(),
                command: step.command.clone(),
            })
            .collect(),
        repository: candidate.repository().into(),
        identity: candidate.identity().into(),
    }
}

/// Executes one structured merge request through read-only preparation and the
/// opaque journaled merge authority.
#[must_use]
pub(crate) fn execute_merge_request(input: &MergeInput) -> MergeOutcome {
    match journaled_merge::prepare(journaled_merge::MergeRequest::ordinary(input)) {
        journaled_merge::Preparation::Ready(prepared) => {
            let mut observations = journaled_merge::Observations::captured();
            let outcome = prepared.run(&mut observations);
            drop(observations.finish());
            outcome
        }
        journaled_merge::Preparation::ApprovalRequired(pending) => pending.into_outcome(),
        journaled_merge::Preparation::Complete(outcome) => outcome,
    }
}

#[must_use]
#[allow(clippy::too_many_lines)] // The outcome records every version 1 lifecycle contract in one seam.
fn run_prepared_merge(
    plan: &MergePlan,
    input: &MergeInput,
    changes: journaled_merge::ChangePolicy,
    observations: &mut journaled_merge::Observations,
) -> MergeOutcome {
    let execution = execute_merge(plan, input, changes, observations);
    let diagnostics = merge_diagnostics(execution.diagnostics);
    if let Some((kind, reported)) = execution.failure {
        let failure = classify_execution_failure(execution.context.phase, kind, reported);
        let working_directory = execution
            .destination
            .as_deref()
            .map_or_else(|| plan.context.topic_worktree.clone(), BytePath::path);
        let recovery = match failure.recovery {
            MergeFailureRecovery::RetryPinnedLifecycle => vec![RecoveryAction {
                action: "merge.retry".into(),
                description: "Resolve the reported blocker and retry the journaled lifecycle with its pinned policy".into(),
                mutation: MutationClass::Repository,
                requires_human_approval: false,
                invocation: RecoveryInvocation {
                    argv: vec!["pando".into(), "merge".into(), "--input-output".into(), "json".into()],
                    stdin: Some(protocol::Request {
                        schema_version: 1,
                        request_id: None,
                        input: input.clone(),
                    }),
                    working_directory: Some(working_directory),
                },
            }],
        };
        return MergeOutcome {
            result: Err(MergeError {
                code: failure.code.into(),
                message: failure.message,
            }),
            context: MergeOutcomeContext::Lifecycle(execution.context),
            effects: execution.effects,
            diagnostics,
            recovery,
            destination: execution.destination,
        };
    }
    let serialized_destination = execution.destination.as_deref().map(BytePath::path);
    let result = if plan.context.in_place {
        MergeResult::InPlace {
            destination: serialized_destination,
        }
    } else if input.no_remove {
        MergeResult::Retained {
            destination: serialized_destination,
        }
    } else {
        MergeResult::Removed {
            destination: serialized_destination,
        }
    };
    MergeOutcome {
        result: Ok(result),
        context: MergeOutcomeContext::Completed {
            initial: plan.context.clone(),
            phase: execution.context.phase,
        },
        effects: execution.effects,
        diagnostics,
        recovery: Vec::new(),
        destination: execution.destination,
    }
}

fn merge_trust_recovery(
    plan: &MergePlan,
    squash_blocked: bool,
) -> RecoveryAction<protocol::Request<MergeInput>> {
    RecoveryAction {
        action: if squash_blocked {
            "trust.review_squash_generator"
        } else {
            "trust.review"
        }
        .into(),
        description: if squash_blocked {
            "Review and explicitly trust the shared squash message generator before retrying, or retry with no_squash"
        } else {
            "Review and explicitly trust the configured lifecycle hooks before retrying"
        }
        .into(),
        mutation: MutationClass::Trust,
        requires_human_approval: true,
        invocation: RecoveryInvocation {
            argv: if squash_blocked {
                vec!["pando".into(), "trust".into(), "merge-approve".into()]
            } else {
                vec!["pando".into(), "trust".into(), "show".into()]
            },
            stdin: None,
            working_directory: Some(plan.context.topic_worktree.clone()),
        },
    }
}

fn recorded_tip_in_topic(history: HistoryObservation<'_>, tip: &str, topic: &str) -> Result<bool> {
    match history.is_ancestor(tip, topic) {
        // An object pruned after a history rewrite cannot be an ancestor either.
        Err(_) if history.find_commit(tip)?.is_none() => Ok(false),
        result => result,
    }
}

/// Picks a replay boundary only when dropping the parent's history is safe.
fn plan_restack_upstream(
    history: HistoryObservation<'_>,
    snapshot: &Snapshot<'_>,
    source: &str,
    source_commit: &str,
    target: &str,
    target_commit: &str,
) -> PreflightResult<Option<String>> {
    let Some(tip) = snapshot
        .parent_record(source)
        .filter(|record| record.branch == target)
        .and_then(|record| record.tip.as_deref())
    else {
        return Ok(None);
    };
    if !recorded_tip_in_topic(history, tip, source_commit)? {
        let [_, parent_key] = git::branch_parent_config_keys(source);
        return Err(preflight(
            PreflightFailureKind::ParentTipDiverged,
            format!(
                "recorded parent tip {tip} is not an ancestor of {source:?}; rebase the topic manually, correct its parent record, or unset it with git config --local --unset-all {}",
                protocol::shell_quote(&parent_key),
            ),
        ));
    }
    Ok((!history.is_ancestor(tip, target_commit)?).then(|| tip.to_owned()))
}

fn restack_needs_start(
    state: &MergeJournal,
    repository: &Repository,
    mutation: LifecycleMutation<'_>,
    source_commit: &str,
    target_commit: &str,
    rebase_active: bool,
    integration_observed: bool,
) -> PreflightResult<bool> {
    let unproven = || preflight(PreflightFailureKind::StalePlan, UNPROVEN_RESTACK);
    if integration_observed {
        return if rebase_active {
            Err(unproven())
        } else {
            Ok(false)
        };
    }
    // Until integration is observed, the target must still be the original onto.
    let pinned_target = state
        .restack
        .as_ref()
        .map(|checkpoint| &checkpoint.target_commit)
        .or(state.validated_target.as_ref());
    let Some(pinned_target) = pinned_target else {
        return Err(preflight(
            PreflightFailureKind::StalePlan,
            "the restack journal does not record the original target commit; reconcile the lifecycle journal before retrying",
        ));
    };
    if pinned_target != target_commit {
        return Err(preflight(
            PreflightFailureKind::StalePlan,
            STALE_RESTACK_TARGET,
        ));
    }
    if rebase_active {
        return if state.owns_active_restack(mutation, source_commit)? {
            Ok(false)
        } else {
            Err(unproven())
        };
    }
    // Integration preflight already verified the exact refs and the allowed
    // checkout. An in-place retry may have switched to the target since then.
    if state.validated_source.is_some() && state.validated_target.is_some() {
        return Ok(false);
    }
    if repository.current_branch().ok() != Some(state.source_branch.as_str()) {
        return Err(unproven());
    }
    let checkpoint = state.restack.as_ref().ok_or_else(unproven)?;
    match &state.squash {
        // The squash checkpoint is written only after replay. The squash
        // operation itself verifies the exact commit or recoverable index tree.
        SquashStateV2::Prepared { checkpoint } if checkpoint.target_commit == target_commit => {
            Ok(false)
        }
        SquashStateV2::Completed { resulting_commit } if resulting_commit == source_commit => {
            Ok(false)
        }
        SquashStateV2::NotStarted | SquashStateV2::Skipped { .. } => {
            if mutation.observed_restack_finish(
                &state.source_branch,
                target_commit,
                &checkpoint.id,
                source_commit,
            ) {
                Ok(false)
            } else if state.pre_rebase_source_tip.as_deref() == Some(source_commit)
                && checkpoint
                    .source_reflog_stamp
                    .as_ref()
                    .is_some_and(|stamp| {
                        mutation
                            .restack_origin_stamp(&state.source_branch, source_commit)
                            .as_ref()
                            == Some(stamp)
                    })
            {
                // A parent rewind can need a restack even though onto already
                // is an ancestor of the original topic. Do not test ancestry here.
                Ok(true)
            } else {
                Err(unproven())
            }
        }
        _ => Err(unproven()),
    }
}

fn parent_cycle_message(source: &str, target: &str, child: &str, journaled: bool) -> String {
    let guidance = if journaled {
        "reconcile the recorded lineage before retrying with the original flags"
    } else {
        "choose a target outside this lineage with --into <branch>"
    };
    format!(
        "target {target:?} is a recorded descendant of {source:?}; reparenting {child:?} to it would create a cycle; {guidance}"
    )
}

/// Performs all lifecycle checks without changing Git, trust, hooks, or the journal.
///
/// # Errors
/// Returns an error for an invalid or blocked lifecycle state.
#[allow(clippy::too_many_lines)]
fn plan_merge(
    input: &MergeInput,
    changes: journaled_merge::ChangePolicy,
    acquire_lease: bool,
) -> PreflightResult<MergePlan> {
    let policy = input.policy();
    let cwd = env::current_dir().context("failed to read the current directory")?;
    let repository = RepositoryObservation::new(&cwd).repository()?;
    let primary = repository
        .primary
        .as_ref()
        .context("cannot merge from a bare repository")?;
    let in_place = repository.current().path == *primary;
    let current_history = HistoryObservation::new(&repository.current().path);
    let identity = RepositoryObservation::new(&repository.current().path).worktree_identity()?;
    let lease = acquire_lease
        .then(|| merge_lease(&repository.common_dir, &identity))
        .transpose()?;
    let journal = read_journal(&repository.common_dir, &identity)?;
    let mutation = LifecycleMutation::new(&repository.current().path);
    let rebase_active = mutation.rebase_in_progress()?;
    if rebase_active && journal.is_none() {
        return Err(preflight(
            PreflightFailureKind::LifecycleActive,
            "an unrelated Git rebase is already in progress; finish or abort it before merging",
        ));
    }
    if let Some(state) = &journal {
        if state.topic_path != repository.current().path || state.topic_identity != identity {
            return Err(anyhow::anyhow!(
                "lifecycle journal is unsupported or does not match the current topic worktree"
            )
            .into());
        }
        if state.no_rebase != policy.no_rebase
            || state.no_remove != policy.no_remove
            || state.no_squash != policy.no_squash
            || state.into != input.into
            || state.yolo_stage_all != matches!(changes, journaled_merge::ChangePolicy::IncludeAll)
        {
            return Err(preflight(
                PreflightFailureKind::PolicyConflict,
                "merge retry flags conflict with the journaled lifecycle policy; rerun with the original flags",
            ));
        }
    }
    let dirty = !rebase_active && current_history.status()?.is_dirty();
    if journal.is_none() && matches!(changes, journaled_merge::ChangePolicy::IncludeAll) && !dirty {
        return Err(preflight(
            PreflightFailureKind::NothingToMerge,
            "nothing to commit",
        ));
    }
    if dirty
        && journal
            .as_ref()
            .is_none_or(|state| !state.squash.prepared())
        && matches!(changes, journaled_merge::ChangePolicy::RequireClean)
    {
        return Err(preflight(
            PreflightFailureKind::Dirty,
            "the topic worktree has local changes; commit or discard them before merging",
        ));
    }
    let config = EffectiveConfig::load(&repository)?;
    let source = journal.as_ref().map_or_else(
        || repository.current_branch().map(str::to_owned),
        |s| Ok(s.source_branch.clone()),
    )?;
    let snapshot = Snapshot::observe(&repository)?;
    let selected = journal
        .as_ref()
        .map(|state| state.target_branch.as_str())
        .or(input.into.as_deref());
    let merge_target = snapshot
        .merge_target(
            selected,
            &source,
            config.target_branch.as_deref(),
            config.target_branch_source,
        )
        .map_err(|error| match error {
            TargetError::Invalid(_)
                if journal
                    .as_ref()
                    .is_some_and(|s| s.rebase_upstream.is_some()) =>
            {
                preflight(PreflightFailureKind::StalePlan, STALE_RESTACK_TARGET)
            }
            TargetError::Invalid(error)
                if journal
                    .as_ref()
                    .is_some_and(|s| s.validated_source.is_some() || s.cleanup_pending) =>
            {
                preflight(
                    PreflightFailureKind::StalePlan,
                    format!(
                        "{error:#}; restore the journaled target or reconcile the lifecycle journal"
                    ),
                )
            }
            TargetError::Invalid(error) => preflight(
                PreflightFailureKind::InvalidTarget,
                format!("{error:#}; create the target branch locally with git branch <branch>"),
            ),
            TargetError::ParentUnavailable(error) => preflight(
                PreflightFailureKind::ParentUnavailable,
                error.message("--into"),
            ),
        })?;
    let parent_branch = snapshot.parent_branch(&source).map(str::to_owned);
    let target = merge_target.branch;
    snapshot.validate(&target)?;
    let target_source = if journal.is_some() {
        MergeTargetSource::Journal
    } else {
        MergeTargetSource::from_selection(merge_target.source)
    };
    if target == source && input.into.is_some() {
        return Err(preflight(
            PreflightFailureKind::InvalidTarget,
            format!(
                "target {target:?} is the source branch; choose or create a different local branch with git branch <branch>"
            ),
        ));
    }
    if in_place && journal.is_none() && primary_branch(&repository)? == target {
        return Err(preflight(
            PreflightFailureKind::NothingToMerge,
            format!(
                "the primary worktree is already on {target:?}; check out a topic branch before merging"
            ),
        ));
    }
    let checkout_commit = merge_target.source_commit;
    let source_commit = if journal
        .as_ref()
        .is_some_and(|s| s.validated_source.is_some())
    {
        // An in-place merge can leave HEAD on the target while the validated
        // source still exists as a separate local branch.
        snapshot.local_commit(&source).map(str::to_owned).ok_or_else(|| {
            preflight(PreflightFailureKind::StalePlan, "the journaled source branch no longer exists; restore it or reconcile the lifecycle journal")
        })?
    } else {
        checkout_commit.clone()
    };
    let target_commit = merge_target.target_commit;
    let integration = match &journal {
        Some(state) => state.observe_integration(
            HistoryObservation::new(primary),
            &source_commit,
            &target_commit,
        ),
        None => merge_machine::IntegrationRecovery::Unvalidated,
    };
    if let Some(message) = integration.stale_reason() {
        return Err(preflight(PreflightFailureKind::StalePlan, message));
    }
    if let Some(child) = snapshot.child_on_parent_path(&source, &target) {
        let mut failure = preflight(
            PreflightFailureKind::TargetDescendant,
            parent_cycle_message(&source, &target, child, journal.is_some()),
        );
        failure.detail = Some(Box::new(MergePreflightDetail::TargetDescendant {
            child: child.to_owned(),
            topic: BytePath::path(&repository.current().path),
        }));
        return Err(failure);
    }
    let target_worktree = locate_target_worktree(
        &repository,
        &target,
        target_source,
        parent_branch.as_deref(),
        in_place,
    )?;
    let cleanup_pending = integration == merge_machine::IntegrationRecovery::Completed;
    let validation_pending_integration =
        integration == merge_machine::IntegrationRecovery::ValidatedPendingFastForward;
    let checkout = repository.current_branch().ok();
    let resuming_on_target = (validation_pending_integration || cleanup_pending)
        && in_place
        && checkout == Some(target.as_str());
    let (checkout_branch, checkout_tip) = if resuming_on_target {
        (&target, &target_commit)
    } else {
        (&source, &source_commit)
    };
    if (validation_pending_integration || cleanup_pending)
        && (rebase_active
            || (validation_pending_integration && dirty)
            || checkout != Some(checkout_branch.as_str())
            || &checkout_commit != checkout_tip
            || !RepositoryObservation::new(&repository.current().path)
                .branch_is_checked_out(checkout_branch))
    {
        return Err(preflight(
            PreflightFailureKind::StalePlan,
            "the worktree no longer matches the validated checkout; restore it or reconcile the lifecycle journal",
        ));
    }
    let rebase_upstream = match &journal {
        Some(state) => state.rebase_upstream.clone(),
        None => plan_restack_upstream(
            current_history,
            &snapshot,
            &source,
            &source_commit,
            &target,
            &target_commit,
        )?,
    };
    let restack_pending = match (&journal, &rebase_upstream) {
        (Some(state), Some(_)) => restack_needs_start(
            state,
            &repository,
            mutation,
            &source_commit,
            &target_commit,
            rebase_active,
            cleanup_pending,
        )?,
        (None, Some(_)) => true,
        (_, None) => false,
    };
    // Once the target has been fast-forwarded, its worktree is only the
    // destination, so local changes there no longer block cleanup.
    if !in_place && !cleanup_pending {
        check_target_worktree(
            &repository,
            &target,
            target_source,
            parent_branch.as_deref(),
            &target_worktree,
        )?;
    }
    let needs_rebase = integration == merge_machine::IntegrationRecovery::Unvalidated
        && !rebase_active
        && if rebase_upstream.is_some() {
            restack_pending
        } else {
            !current_history.is_ancestor(&target_commit, &source_commit)?
        };
    if needs_rebase && policy.no_rebase {
        return Err(preflight(
            PreflightFailureKind::NotFastForwardable,
            if restack_pending {
                format!(
                    "the topic needs to be restacked onto its rewritten parent {target:?}; rerun without --no-rebase"
                )
            } else {
                format!(
                    "the topic is not fast-forwardable onto {target:?}; rerun without --no-rebase to rebase it"
                )
            },
        ));
    }
    // Squashing is off the table once the branch has already been collapsed,
    // and during cleanup the integration is behind us entirely.
    let squash_enabled = !policy.no_squash
        && integration == merge_machine::IntegrationRecovery::Unvalidated
        && journal
            .as_ref()
            .is_none_or(|state| state.squash.not_started());
    let squash = squash::assess(squash::AssessRequest {
        repository: &repository,
        config: &config,
        target: &target,
        preview_upstream: rebase_upstream.as_deref().filter(|_| restack_pending),
        enabled: squash_enabled,
        final_history: !rebase_active,
        include_staged: matches!(changes, journaled_merge::ChangePolicy::IncludeAll),
    })?;
    if squash.applicable() && !squash.generator_configured() {
        return Err(preflight(
            PreflightFailureKind::SquashGeneratorMissing,
            "no squash message generator is configured; set merge.generation.command or commit.generation.command, or rerun with --no-squash",
        ));
    }
    let resuming_squash = journal
        .as_ref()
        .is_some_and(|state| state.squash.prepared());
    let phase = if cleanup_pending {
        MergePhase::Cleanup
    } else if validation_pending_integration {
        MergePhase::Integration
    } else if rebase_active {
        MergePhase::Rebase
    } else if squash.applicable() || resuming_squash {
        MergePhase::Squash
    } else {
        MergePhase::Planned
    };
    let pre_merge_hooks_trusted = integration == merge_machine::IntegrationRecovery::Unvalidated
        && matches!(
            hook_approval::evaluate(&repository, HookPhase::PreMerge, &config.pre_merge)?,
            hook_approval::Evaluation::NoCommands | hook_approval::Evaluation::Trusted { .. }
        );
    // An in-place merge removes nothing, so its pre-remove hooks never run.
    let pre_remove_hooks_trusted = if in_place {
        true
    } else {
        let remove_config =
            EffectiveConfig::load_for_worktree(&repository, &repository.current().path)?;
        matches!(
            hook_approval::evaluate(&repository, HookPhase::PreRemove, &remove_config.pre_remove,)?,
            hook_approval::Evaluation::NoCommands | hook_approval::Evaluation::Trusted { .. }
        )
    };
    let context = MergeContext {
        repository_identity: BytePath::path(&identity),
        source_branch: source,
        target_branch: target,
        parent_branch,
        rebase_upstream,
        phase,
        policy,
        source_commit,
        target_commit,
        topic_worktree: BytePath::path(&repository.current().path),
        primary_worktree: BytePath::path(primary),
        target_worktree: BytePath::path(&target_worktree),
        target_source,
        in_place,
        cleanup_pending,
        journaled: journal.is_some(),
        rebase_active,
        squashes: squash.applicable(),
        squash_commits: squash.commit_count(),
        squash_generator_configured: squash.generator_configured(),
        squash_generator_trusted: squash.generator_trusted(),
        pre_merge_hooks_trusted,
        pre_remove_hooks_trusted,
    };
    let removes = policy.removes_topic(in_place);
    let mut effects = planned_merge_effects(&context, &config, needs_rebase, removes);
    if validation_pending_integration {
        effects.mark(MergeAction::PreMergeHooks, false, true);
    }
    if input.dry_run {
        let children: Vec<_> = snapshot
            .direct_children(&context.source_branch)
            .map(|(branch, _, _)| ChildReparent {
                branch,
                from: &context.source_branch,
                to: &context.target_branch,
            })
            .collect();
        effects.reparent_children.details = reparent_details(!children.is_empty(), &children);
    }
    Ok(MergePlan {
        _lease: lease,
        repository,
        context,
        config,
        target_worktree,
        needs_rebase,
        squash,
        resuming_squash,
        resuming_on_target,
        integration,
        effects,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MergeAction {
    Journal,
    Rebase,
    Squash,
    PreMergeHooks,
    FastForwardMerge,
    ReparentChildren,
    PreRemoveHooks,
    RemoveWorktree,
    Destination,
    JournalCleanup,
}

impl MergeAction {
    const ORDERED: [Self; 10] = [
        Self::Journal,
        Self::Rebase,
        Self::Squash,
        Self::PreMergeHooks,
        Self::FastForwardMerge,
        Self::ReparentChildren,
        Self::PreRemoveHooks,
        Self::RemoveWorktree,
        Self::Destination,
        Self::JournalCleanup,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Journal => "journal",
            Self::Rebase => "rebase",
            Self::Squash => "squash",
            Self::PreMergeHooks => "pre_merge_hooks",
            Self::FastForwardMerge => "fast_forward_merge",
            Self::ReparentChildren => "reparent_children",
            Self::PreRemoveHooks => "pre_remove_hooks",
            Self::RemoveWorktree => "remove_worktree",
            Self::Destination => "destination",
            Self::JournalCleanup => "journal_cleanup",
        }
    }
}

#[derive(Clone, Debug)]
struct MergeEffectState {
    attempted: bool,
    completed: bool,
    details: serde_json::Value,
}

impl MergeEffectState {
    const fn planned(details: serde_json::Value) -> Self {
        Self {
            attempted: false,
            completed: false,
            details,
        }
    }
}

#[derive(Clone, Debug)]
struct MergeEffects {
    journal: MergeEffectState,
    rebase: MergeEffectState,
    squash: MergeEffectState,
    pre_merge_hooks: MergeEffectState,
    fast_forward_merge: MergeEffectState,
    reparent_children: MergeEffectState,
    pre_remove_hooks: MergeEffectState,
    remove_worktree: MergeEffectState,
    destination: MergeEffectState,
    journal_cleanup: MergeEffectState,
}

impl MergeEffects {
    fn state(&self, action: MergeAction) -> &MergeEffectState {
        match action {
            MergeAction::Journal => &self.journal,
            MergeAction::Rebase => &self.rebase,
            MergeAction::Squash => &self.squash,
            MergeAction::PreMergeHooks => &self.pre_merge_hooks,
            MergeAction::FastForwardMerge => &self.fast_forward_merge,
            MergeAction::ReparentChildren => &self.reparent_children,
            MergeAction::PreRemoveHooks => &self.pre_remove_hooks,
            MergeAction::RemoveWorktree => &self.remove_worktree,
            MergeAction::Destination => &self.destination,
            MergeAction::JournalCleanup => &self.journal_cleanup,
        }
    }

    fn state_mut(&mut self, action: MergeAction) -> &mut MergeEffectState {
        match action {
            MergeAction::Journal => &mut self.journal,
            MergeAction::Rebase => &mut self.rebase,
            MergeAction::Squash => &mut self.squash,
            MergeAction::PreMergeHooks => &mut self.pre_merge_hooks,
            MergeAction::FastForwardMerge => &mut self.fast_forward_merge,
            MergeAction::ReparentChildren => &mut self.reparent_children,
            MergeAction::PreRemoveHooks => &mut self.pre_remove_hooks,
            MergeAction::RemoveWorktree => &mut self.remove_worktree,
            MergeAction::Destination => &mut self.destination,
            MergeAction::JournalCleanup => &mut self.journal_cleanup,
        }
    }

    fn mark(&mut self, action: MergeAction, attempted: bool, completed: bool) {
        let state = self.state_mut(action);
        state.attempted = attempted;
        state.completed = completed;
    }

    fn completed(&self, action: MergeAction) -> bool {
        self.state(action).completed
    }

    fn into_protocol(self) -> Vec<Effect> {
        MergeAction::ORDERED
            .into_iter()
            .map(|action| {
                let state = self.state(action);
                Effect {
                    action: action.name().into(),
                    attempted: state.attempted,
                    completed: state.completed,
                    details: Some(state.details.clone()),
                }
            })
            .collect()
    }
}

fn planned_merge_effects(
    context: &MergeContext,
    config: &EffectiveConfig,
    needs_rebase: bool,
    removes: bool,
) -> MergeEffects {
    MergeEffects {
        journal: MergeEffectState::planned(serde_json::json!({"applicable":!context.journaled})),
        rebase: MergeEffectState::planned(
            serde_json::json!({"applicable":needs_rebase || context.rebase_active}),
        ),
        squash: MergeEffectState::planned(
            serde_json::json!({"applicable":context.squashes,"commits":context.squash_commits,"trusted":context.squash_generator_trusted}),
        ),
        pre_merge_hooks: MergeEffectState::planned(
            serde_json::json!({"configured":!config.pre_merge.is_empty(),"trusted":context.pre_merge_hooks_trusted}),
        ),
        fast_forward_merge: MergeEffectState::planned(
            serde_json::json!({"applicable":!context.cleanup_pending}),
        ),
        reparent_children: MergeEffectState::planned(reparent_details(false, &[])),
        pre_remove_hooks: MergeEffectState::planned(
            serde_json::json!({"applicable":removes,"trusted":context.pre_remove_hooks_trusted}),
        ),
        remove_worktree: MergeEffectState::planned(serde_json::json!({"applicable":removes})),
        destination: MergeEffectState::planned(
            serde_json::json!({"applicable":removes,"path":context.target_worktree}),
        ),
        journal_cleanup: MergeEffectState::planned(serde_json::json!({"applicable":true})),
    }
}

#[derive(Serialize)]
struct ChildReparent<'a> {
    branch: &'a str,
    from: &'a str,
    to: &'a str,
}

fn reparent_details(applicable: bool, children: &[ChildReparent<'_>]) -> serde_json::Value {
    serde_json::json!({"applicable": applicable, "children": children})
}

const fn child_branch_label(count: usize) -> &'static str {
    if count == 1 {
        "child branch"
    } else {
        "child branches"
    }
}

#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // A journal records pinned policy facts, not state switches.
struct MergeJournal {
    topic_path: PathBuf,
    topic_identity: PathBuf,
    source_branch: String,
    target_branch: String,
    into: Option<String>,
    target_source: Option<MergeTargetSource>,
    rebase_upstream: Option<String>,
    pre_rebase_source_tip: Option<String>,
    restack: Option<RestackCheckpoint>,
    no_rebase: bool,
    no_remove: bool,
    no_squash: bool,
    /// Stage local changes into the generated squash commit.
    yolo_stage_all: bool,
    squash: SquashStateV2,
    cleanup_pending: bool,
    validated_source: Option<String>,
    validated_target: Option<String>,
}

const STALE_RESTACK_TARGET: &str = "the target no longer matches the journaled restack; restore the original target or reconcile the lifecycle journal before retrying";
const UNPROVEN_RESTACK: &str = "Git does not show the journaled restack and replay sequence at the current topic; reconcile the topic and lifecycle journal before retrying";

impl MergeJournal {
    fn observe_integration(
        &self,
        history: HistoryObservation<'_>,
        source_commit: &str,
        target_commit: &str,
    ) -> merge_machine::IntegrationRecovery {
        let (source, target) = (
            self.validated_source.as_deref(),
            self.validated_target.as_deref(),
        );
        let ancestry_observed = match (source, target) {
            (Some(candidate), Some(original_target))
                if source_commit == candidate
                    && (target_commit == candidate || target_commit == original_target) =>
            {
                history
                    .is_ancestor(original_target, candidate)
                    .unwrap_or(false)
            }
            _ => false,
        };
        merge_machine::integration_recovery(
            source,
            target,
            source_commit,
            target_commit,
            self.cleanup_pending,
            ancestry_observed,
        )
    }

    fn owns_active_restack(&self, mutation: LifecycleMutation<'_>, head: &str) -> Result<bool> {
        let (Some(checkpoint), Some(original_tip), Some(parent_tip)) = (
            &self.restack,
            &self.pre_rebase_source_tip,
            &self.rebase_upstream,
        ) else {
            return Ok(false);
        };
        mutation.owns_active_restack(
            &git::RestackProof {
                branch: &self.source_branch,
                original_tip,
                target_tip: &checkpoint.target_commit,
                upstream: parent_tip,
                operation_id: &checkpoint.id,
            },
            head,
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RestackCheckpoint {
    target_commit: String,
    id: String,
    #[serde(deserialize_with = "required_option")]
    source_reflog_stamp: Option<String>,
}

impl RestackCheckpoint {
    fn new(target_commit: String, source_reflog_stamp: Option<String>) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            target_commit,
            id: format!("{nanos}-{}", std::process::id()),
            source_reflog_stamp,
        }
    }
}

#[derive(Deserialize)]
struct JournalVersion {
    version: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // Compatibility DTO mirrors the closed historical wire shape.
struct MergeJournalV1 {
    version: u8,
    topic_path: PathBuf,
    topic_identity: PathBuf,
    source_branch: String,
    target_branch: String,
    no_rebase: bool,
    no_remove: bool,
    #[serde(default)]
    no_squash: bool,
    #[serde(default)]
    yolo_stage_all: bool,
    #[serde(default)]
    squashed: bool,
    #[serde(default)]
    cleanup_pending: bool,
    #[serde(default)]
    validated_source: Option<String>,
    #[serde(default)]
    validated_target: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)] // Compatibility DTO mirrors pinned policy facts on the wire.
struct MergeJournalV2 {
    version: u8,
    topic_path: EncodedPath,
    topic_identity: EncodedPath,
    source_branch: String,
    target_branch: String,
    no_rebase: bool,
    no_remove: bool,
    no_squash: bool,
    yolo_stage_all: bool,
    squashed: SquashStateV2,
    cleanup_pending: bool,
    validated_source: Option<String>,
    validated_target: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
struct MergeJournalV3 {
    version: u8,
    topic_path: EncodedPath,
    topic_identity: EncodedPath,
    source_branch: String,
    target_branch: String,
    #[serde(deserialize_with = "required_option")]
    into: Option<String>,
    #[serde(deserialize_with = "required_option")]
    target_source: Option<MergeTargetSource>,
    #[serde(deserialize_with = "required_option")]
    rebase_upstream: Option<String>,
    #[serde(deserialize_with = "required_option")]
    pre_rebase_source_tip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restack: Option<RestackCheckpoint>,
    no_rebase: bool,
    no_remove: bool,
    no_squash: bool,
    yolo_stage_all: bool,
    squashed: SquashStateV2,
    cleanup_pending: bool,
    validated_source: Option<String>,
    validated_target: Option<String>,
}

fn required_option<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum SquashStateV2 {
    NotStarted,
    Skipped {
        reason: SquashSkipReasonV2,
    },
    Prepared {
        checkpoint: SquashCheckpointV2,
    },
    Completed {
        resulting_commit: String,
    },
    #[serde(skip)]
    LegacyCompleted,
}

impl SquashStateV2 {
    #[cfg(test)]
    const fn completed(&self) -> bool {
        matches!(self, Self::Completed { .. })
    }

    const fn prepared(&self) -> bool {
        matches!(self, Self::Prepared { .. })
    }

    const fn not_started(&self) -> bool {
        matches!(self, Self::NotStarted)
    }
}

fn initial_squash_state(squash_disabled: bool, assessment: &squash::Assessment) -> SquashStateV2 {
    if squash_disabled {
        SquashStateV2::Skipped {
            reason: SquashSkipReasonV2::Disabled,
        }
    } else if matches!(
        assessment,
        squash::Assessment::Skipped {
            reason: squash::SkipReason::SingleCommit,
            ..
        }
    ) {
        SquashStateV2::Skipped {
            reason: SquashSkipReasonV2::SingleCommit,
        }
    } else {
        SquashStateV2::NotStarted
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SquashSkipReasonV2 {
    Disabled,
    SingleCommit,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SquashCheckpointV2 {
    topic_commit: String,
    target_commit: String,
    expected_tree: String,
    message_bytes: EncodedBytes,
    topic_branch: String,
    target_branch: String,
    topic_worktree: EncodedPath,
    commit_count: usize,
    include_staged: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodedBytes {
    encoding: ByteEncoding,
    value: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ByteEncoding {
    Base64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodedPath {
    encoding: ByteEncoding,
    value: String,
    display: String,
}

/// Strict version 1 input for worktree removal.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemovalInput {
    #[serde(default)]
    pub branches: Vec<String>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Public result shared by human and JSON removal adapters.
#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RemovalResult {
    DryRun {
        targets: Vec<RemovalTargetContext>,
        force: bool,
    },
    Removed {
        targets: Vec<RemovalTargetContext>,
        destination: Option<BytePath>,
    },
}

/// Stable removal failure rendered by protocol adapters.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct RemovalError {
    pub code: String,
    pub message: String,
}

impl From<RemovalError> for ErrorBody {
    fn from(error: RemovalError) -> Self {
        Self {
            code: error.code,
            message: error.message,
        }
    }
}

/// Partial-completion state exposed by both removal adapters.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct RemovalOutcomeContext {
    #[serde(flatten)]
    pub removal: RemovalContext,
    pub completed_targets: Vec<RemovalTargetContext>,
    pub failed_targets: Vec<RemovalTargetContext>,
    pub pending_targets: Vec<RemovalTargetContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<BytePath>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<RemovalApprovalContext>,
}

/// Hook trust facts preserved when removal is blocked before mutation.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct RemovalApprovalContext {
    pub phase: String,
    pub commands: Vec<RemovalApprovalCommand>,
    pub repository: String,
    pub identity: String,
}

/// One exact hook command awaiting approval.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct RemovalApprovalCommand {
    pub name: Option<String>,
    pub command: String,
}

/// Complete command-owned removal outcome before presentation adaptation.
#[derive(Debug)]
pub struct RemovalOutcome {
    pub result: std::result::Result<RemovalResult, RemovalError>,
    pub context: RemovalOutcomeContext,
    pub effects: Vec<Effect>,
    pub diagnostics: Vec<Diagnostic>,
    pub recovery: Vec<RecoveryAction<protocol::Request<RemovalInput>>>,
}

/// Stable version 1 removal error catalog.
pub const REMOVE_ERRORS: &[&str] = &[
    "json.invalid_request",
    "json.unsupported_schema_version",
    "repository.invalid",
    "remove.duplicate_target",
    "remove.primary_forbidden",
    "remove.force_required",
    "remove.lifecycle_active",
    "remove.journal_invalid",
    "remove.unknown_target",
    "remove.preflight_failed",
    "remove.target_unavailable",
    "trust.approval_required",
];

/// Stable version 1 removal action catalog.
pub const REMOVE_ACTIONS: &[&str] = &["pre_remove_hooks", "remove_worktree"];

/// Adapter-neutral facts captured by removal preflight.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct RemovalContext {
    pub primary_worktree: BytePath,
    pub current_worktree: BytePath,
    pub force: bool,
    pub targets: Vec<RemovalTargetContext>,
    pub destination: Option<BytePath>,
}

/// Stable facts about one ordered removal target.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct RemovalTargetContext {
    pub branch: String,
    pub path: BytePath,
    pub branch_retained: bool,
    pub current: bool,
    pub force: bool,
    pub pre_remove_hooks: usize,
}

/// A fully validated, read-only removal plan shared by human and JSON adapters.
#[derive(Debug)]
pub struct RemovalPlan {
    pub repository: Repository,
    pub primary: PathBuf,
    pub current: PathBuf,
    pub targets: Vec<RemovalTarget>,
    pub force: bool,
    pub context: RemovalContext,
    /// Ordered hook, removal, and destination effects. Planning never attempts them.
    pub effects: Vec<Effect>,
}

/// One target and the configuration captured during removal preflight.
#[derive(Clone, Debug)]
pub struct RemovalTarget {
    pub worktree: Worktree,
    pub config: EffectiveConfig,
    pub stale_journal: Option<PathBuf>,
}

/// Execution state of one ordered target.
#[derive(Clone, Copy, Debug, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalTargetStatus {
    Completed,
    Failed,
    Pending,
}

/// One target's state after execution stops or completes.
#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct RemovalTargetOutcome {
    pub target: RemovalTargetContext,
    pub status: RemovalTargetStatus,
}

/// Typed removal failure at the plan-to-execution seam.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RemovalFailureKind {
    ApprovalRequired,
    HookStart,
    Hook,
    JournalCleanup,
    GitStart,
    Git,
}

/// Captured output from removal hooks or Git.
#[derive(Clone, Debug)]
pub struct RemovalDiagnostic {
    pub source: &'static str,
    pub stream: &'static str,
    pub content: Vec<u8>,
    pub original_size: usize,
    pub truncated: bool,
}

/// Adapter-neutral result of executing a removal plan.
#[derive(Debug)]
pub struct RemovalExecutionOutcome {
    pub context: RemovalContext,
    pub targets: Vec<RemovalTargetOutcome>,
    pub approval: Option<RemovalApprovalContext>,
    pub effects: Vec<Effect>,
    pub diagnostics: Vec<RemovalDiagnostic>,
    pub failure: Option<(RemovalFailureKind, String)>,
}

impl RemovalExecutionOutcome {
    #[must_use]
    pub const fn succeeded(&self) -> bool {
        self.failure.is_none()
    }
}

/// Executes a validated removal plan with bounded captured output.
///
/// Approval is evaluated for every target before any hook, journal, or Git
/// mutation. Execution stops at the first failure and reports completed,
/// failed, and still-pending targets for a reproducible retry.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn execute_removal(plan: &RemovalPlan) -> RemovalExecutionOutcome {
    let mut observations = hook::Observations::captured();
    let outcome = execute_removal_with_observations(plan, &[], &mut observations);
    drop(observations.finish());
    outcome
}

/// Executes the shared removal operation while emitting non-authoritative hook observations.
#[must_use]
#[allow(clippy::too_many_lines)]
pub(crate) fn execute_removal_with_observations(
    plan: &RemovalPlan,
    sizes: &[(PathBuf, size::Size)],
    observations: &mut hook::Observations,
) -> RemovalExecutionOutcome {
    let mut effects = plan.effects.clone();
    let mut diagnostics = Vec::new();
    let mut targets = plan
        .context
        .targets
        .iter()
        .cloned()
        .map(|target| RemovalTargetOutcome {
            target,
            status: RemovalTargetStatus::Pending,
        })
        .collect::<Vec<_>>();

    for (index, target) in plan.targets.iter().enumerate() {
        match hook_approval::evaluate(
            &plan.repository,
            HookPhase::PreRemove,
            &target.config.pre_remove,
        ) {
            Ok(hook_approval::Evaluation::ApprovalRequired(candidate)) => {
                targets[index].status = RemovalTargetStatus::Failed;
                let mut outcome = removal_failure(
                    plan,
                    targets,
                    effects,
                    diagnostics,
                    RemovalFailureKind::ApprovalRequired,
                    format!(
                        "pre-remove hooks for {} require approval",
                        target.worktree.branch_label()
                    ),
                );
                outcome.approval = Some(RemovalApprovalContext {
                    phase: candidate.phase().key().into(),
                    commands: candidate
                        .commands()
                        .iter()
                        .map(|step| RemovalApprovalCommand {
                            name: step.name.clone(),
                            command: step.command.clone(),
                        })
                        .collect(),
                    repository: candidate.repository().into(),
                    identity: candidate.identity().into(),
                });
                return outcome;
            }
            Ok(_) => {}
            Err(error) => {
                targets[index].status = RemovalTargetStatus::Failed;
                return removal_failure(
                    plan,
                    targets,
                    effects,
                    diagnostics,
                    RemovalFailureKind::ApprovalRequired,
                    error,
                );
            }
        }
    }

    for (index, target) in plan.targets.iter().enumerate() {
        let hook_effect = index * 2;
        if target.config.pre_remove.is_empty() {
            effects[hook_effect].completed = true;
        } else {
            effects[hook_effect].attempted = true;
            let execution = match hook::execute(
                HookPhase::PreRemove,
                &target.config.pre_remove,
                &target.worktree.path,
                observations,
            ) {
                Ok(execution) => execution,
                Err(error) => {
                    targets[index].status = RemovalTargetStatus::Failed;
                    return removal_failure(
                        plan,
                        targets,
                        effects,
                        diagnostics,
                        RemovalFailureKind::HookStart,
                        error,
                    );
                }
            };
            for step in execution.output {
                for (stream, captured) in [("stdout", step.stdout), ("stderr", step.stderr)] {
                    if captured.original_size > 0 {
                        diagnostics.push(RemovalDiagnostic {
                            source: "hook",
                            stream,
                            content: captured.content,
                            original_size: captured.original_size,
                            truncated: captured.truncated,
                        });
                    }
                }
            }
            if execution.outcome != HookOutcome::Success {
                targets[index].status = RemovalTargetStatus::Failed;
                return removal_failure(
                    plan,
                    targets,
                    effects,
                    diagnostics,
                    RemovalFailureKind::Hook,
                    format!("pre-remove hook outcome: {:?}", execution.outcome),
                );
            }
            effects[hook_effect].completed = true;
        }

        if let Some(path) = &target.stale_journal {
            if let Err(error) = fs::remove_file(path) {
                targets[index].status = RemovalTargetStatus::Failed;
                return removal_failure(
                    plan,
                    targets,
                    effects,
                    diagnostics,
                    RemovalFailureKind::JournalCleanup,
                    error,
                );
            }
        }

        let remove_effect = hook_effect + 1;
        effects[remove_effect].attempted = true;
        let removal_mode = if plan.context.targets[index].force {
            git::RemovalMode::Force
        } else {
            git::RemovalMode::Safe
        };
        let branch = removal_label(&target.worktree);
        let scale = measured_size(sizes, &target.worktree.path)
            .map_or_else(String::new, |size| format!(" (up to {size})"));
        observations.progress_started(
            &format!("Removing {branch}{scale}"),
            &format!("Removed {branch}{scale}"),
            &format!("Failed to remove {branch}"),
        );
        let removal =
            git::WorktreeMutation::new(&plan.primary).remove(&target.worktree.path, removal_mode);
        let captured = match removal {
            Ok(captured) => captured,
            Err(error) => {
                observations.progress_failed();
                targets[index].status = RemovalTargetStatus::Failed;
                return removal_failure(
                    plan,
                    targets,
                    effects,
                    diagnostics,
                    RemovalFailureKind::GitStart,
                    error,
                );
            }
        };
        push_removal_git_diagnostic(&mut diagnostics, "stdout", &captured.stdout);
        push_removal_git_diagnostic(&mut diagnostics, "stderr", &captured.stderr);
        if !captured.status.success() {
            observations.progress_failed();
            targets[index].status = RemovalTargetStatus::Failed;
            return removal_failure(
                plan,
                targets,
                effects,
                diagnostics,
                RemovalFailureKind::Git,
                format!("git worktree remove failed with {}", captured.status),
            );
        }
        observations.progress_completed();
        effects[remove_effect].completed = true;
        targets[index].status = RemovalTargetStatus::Completed;
    }

    if plan.context.destination.is_some() {
        let destination = effects.len() - 1;
        effects[destination].attempted = true;
        effects[destination].completed = true;
    }
    RemovalExecutionOutcome {
        context: plan.context.clone(),
        targets,
        effects,
        diagnostics,
        failure: None,
        approval: None,
    }
}

/// Plans and executes one removal request through the command-owned interface.
///
/// # Errors
///
/// Returns a typed preflight failure before execution can begin.
pub(crate) fn execute_removal_request(
    input: &RemovalInput,
    force: bool,
) -> std::result::Result<RemovalOutcome, PreflightFailure> {
    let plan = plan_remove(&input.branches, force)?;
    if input.dry_run {
        return Ok(RemovalOutcome {
            result: Ok(RemovalResult::DryRun {
                targets: plan.context.targets.clone(),
                force,
            }),
            context: RemovalOutcomeContext {
                removal: plan.context.clone(),
                completed_targets: Vec::new(),
                failed_targets: Vec::new(),
                pending_targets: plan.context.targets.clone(),
                branch: None,
                path: None,
                approval: None,
            },
            effects: plan.effects.clone(),
            diagnostics: Vec::new(),
            recovery: Vec::new(),
        });
    }
    let mut observations = hook::Observations::captured();
    let execution = execute_removal_with_observations(&plan, &[], &mut observations);
    drop(observations.finish());
    Ok(removal_outcome(execution, input))
}

/// Returns the stable protocol code for a removal preflight failure.
#[must_use]
pub const fn removal_preflight_code(kind: PreflightFailureKind) -> &'static str {
    match kind {
        PreflightFailureKind::DuplicateTarget => "remove.duplicate_target",
        PreflightFailureKind::PrimaryForbidden => "remove.primary_forbidden",
        PreflightFailureKind::ForceRequired => "remove.force_required",
        PreflightFailureKind::LifecycleActive => "remove.lifecycle_active",
        PreflightFailureKind::JournalInvalid => "remove.journal_invalid",
        PreflightFailureKind::UnknownTarget => "remove.unknown_target",
        _ => "remove.preflight_failed",
    }
}

/// Converts execution state into the single typed outcome consumed by adapters.
#[must_use]
pub fn removal_outcome(execution: RemovalExecutionOutcome, input: &RemovalInput) -> RemovalOutcome {
    let diagnostics = execution
        .diagnostics
        .into_iter()
        .map(|diagnostic| Diagnostic {
            source: diagnostic.source.into(),
            stream: diagnostic.stream.into(),
            content: String::from_utf8_lossy(&diagnostic.content).into_owned(),
            original_size: diagnostic.original_size,
            truncated: diagnostic.truncated,
        })
        .collect();
    let result = match execution.failure.as_ref() {
        None => Ok(RemovalResult::Removed {
            targets: execution.context.targets.clone(),
            destination: execution.context.destination.clone(),
        }),
        Some((kind, message)) => Err(RemovalError {
            code: removal_failure_code(*kind).into(),
            message: message.clone(),
        }),
    };
    let recovery = execution
        .failure
        .as_ref()
        .map_or_else(Vec::new, |(kind, _)| {
            let approval = *kind == RemovalFailureKind::ApprovalRequired;
            let branches = execution
                .targets
                .iter()
                .filter(|target| {
                    if approval {
                        target.status == RemovalTargetStatus::Failed
                    } else {
                        target.status != RemovalTargetStatus::Completed
                    }
                })
                .map(|target| target.target.branch.clone())
                .collect::<Vec<_>>();
            let mut argv = vec!["pando".into(), "remove".into()];
            let stdin = if approval {
                argv.extend(branches.clone());
                None
            } else {
                argv.extend(["--input-output".into(), "json".into()]);
                if execution.context.force {
                    argv.push("--force".into());
                }
                Some(protocol::Request {
                    schema_version: protocol::SCHEMA_VERSION,
                    request_id: None,
                    input: RemovalInput {
                        branches,
                        dry_run: input.dry_run,
                    },
                })
            };
            vec![RecoveryAction {
                action: if approval {
                    "trust.approve_hooks".into()
                } else {
                    "remove.retry".into()
                },
                description: if approval {
                    "Review and approve pre-remove hooks interactively".into()
                } else {
                    "Retry pending removal targets after resolving the failure".into()
                },
                mutation: if approval {
                    MutationClass::Trust
                } else {
                    MutationClass::Worktree
                },
                requires_human_approval: approval || execution.context.force,
                invocation: RecoveryInvocation {
                    argv,
                    stdin,
                    working_directory: Some(execution.context.current_worktree.clone()),
                },
            }]
        });
    let completed_targets = targets_with_status(&execution.targets, RemovalTargetStatus::Completed);
    let failed_targets = targets_with_status(&execution.targets, RemovalTargetStatus::Failed);
    let pending_targets = targets_with_status(&execution.targets, RemovalTargetStatus::Pending);
    RemovalOutcome {
        result,
        context: RemovalOutcomeContext {
            removal: execution.context,
            completed_targets,
            failed_targets: failed_targets.clone(),
            pending_targets,
            branch: failed_targets.first().map(|target| target.branch.clone()),
            path: failed_targets.first().map(|target| target.path.clone()),
            approval: execution.approval,
        },
        effects: execution.effects,
        diagnostics,
        recovery,
    }
}

fn targets_with_status(
    targets: &[RemovalTargetOutcome],
    status: RemovalTargetStatus,
) -> Vec<RemovalTargetContext> {
    targets
        .iter()
        .filter(|target| target.status == status)
        .map(|target| target.target.clone())
        .collect()
}

const fn removal_failure_code(kind: RemovalFailureKind) -> &'static str {
    match kind {
        RemovalFailureKind::ApprovalRequired => "trust.approval_required",
        RemovalFailureKind::HookStart => "remove.hook_start_failed",
        RemovalFailureKind::Hook => "remove.hook_failed",
        RemovalFailureKind::JournalCleanup => "remove.journal_cleanup_failed",
        RemovalFailureKind::GitStart => "remove.git_start_failed",
        RemovalFailureKind::Git => "remove.git_failed",
    }
}

fn removal_failure(
    plan: &RemovalPlan,
    targets: Vec<RemovalTargetOutcome>,
    effects: Vec<Effect>,
    diagnostics: Vec<RemovalDiagnostic>,
    kind: RemovalFailureKind,
    error: impl std::fmt::Display,
) -> RemovalExecutionOutcome {
    RemovalExecutionOutcome {
        context: plan.context.clone(),
        targets,
        effects,
        diagnostics,
        failure: Some((kind, error.to_string())),
        approval: None,
    }
}

fn push_removal_git_diagnostic(
    diagnostics: &mut Vec<RemovalDiagnostic>,
    stream: &'static str,
    bytes: &[u8],
) {
    const LIMIT: usize = 16 * 1024;
    if bytes.is_empty() {
        return;
    }
    diagnostics.push(RemovalDiagnostic {
        source: "git",
        stream,
        content: bytes[..bytes.len().min(LIMIT)].to_vec(),
        original_size: bytes.len(),
        truncated: bytes.len() > LIMIT,
    });
}

/// Removes selected topic worktrees and emits a destination only if the current
/// worktree was removed.
///
/// # Errors
///
/// Returns an error when preflight, hook execution, or Git deletion fails.
pub fn remove(branches: &[String], force: bool) -> Result<()> {
    remove_reported(branches, force, &RemovalReport::for_remove())
}

/// How one removal batch reports itself on the human rail.
///
/// Both `remove` and `clean` drive the same execution, so what differs between
/// them travels here rather than forking the operation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RemovalReport<'caller> {
    /// The command to suggest rerunning after a batch stops partway.
    pub(crate) rerun: &'caller str,
    /// Worktree sizes the caller already measured, keyed by byte-preserving path.
    pub(crate) measured: &'caller [(PathBuf, size::Size)],
}

impl RemovalReport<'static> {
    /// Returns the wording and (absent) measurements used by `pando remove`.
    pub(crate) const fn for_remove() -> Self {
        Self {
            rerun: "pando remove",
            measured: &[],
        }
    }
}

/// Removes worktrees, reporting each one's size as it goes.
///
/// # Errors
/// Returns an error when preflight, hook approval, or removal fails.
pub(crate) fn remove_reported(
    branches: &[String],
    force: bool,
    report: &RemovalReport<'_>,
) -> Result<()> {
    let selection = RemovalSelection::Branches(branches);
    let approved = approve_removal_force(selection, force)?;
    let plan = plan_removal(selection, force, &approved)?;
    execute_reported_removal(&plan, report)
}

/// Removes the picker's path-identified targets with only the named force approvals.
pub(crate) fn remove_paths_reported(
    paths: &[PathBuf],
    approved: &[PathBuf],
    report: &RemovalReport<'_>,
    dry_run: bool,
) -> Result<()> {
    let plan = plan_removal(RemovalSelection::Paths(paths), false, approved)?;
    if dry_run {
        return render_removal_plan(&plan);
    }
    execute_reported_removal(&plan, report)
}

fn execute_reported_removal(plan: &RemovalPlan, report: &RemovalReport<'_>) -> Result<()> {
    for target in &plan.targets {
        hook_approval::approve_interactively(
            &plan.repository,
            HookPhase::PreRemove,
            &target.config.pre_remove,
        )?;
    }
    let sizes = measure_targets(plan, report.measured);
    let input = RemovalInput {
        branches: plan
            .targets
            .iter()
            .filter_map(|target| match &target.worktree.kind {
                WorktreeKind::Branch(branch) => Some(branch.clone()),
                _ => None,
            })
            .collect(),
        dry_run: false,
    };
    let mut observations = hook::Observations::human();
    let outcome = removal_outcome(
        execute_removal_with_observations(plan, &sizes, &mut observations),
        &input,
    );
    drop(observations.finish());
    render_removal_git_diagnostics(&outcome);
    if let Err(error) = &outcome.result {
        render_removal_status(&outcome.context, report.rerun);
        bail!(error.message.clone());
    }
    if plan.context.destination.is_some() {
        write_destination(&plan.primary)?;
    }
    let count = plan.targets.len();
    let reclaimed = size::Total::of(sizes.iter().map(|(_, size)| size));
    let _ = ui::finish(ui::success_style().apply_to(format!(
        "Removed {count} worktree{}; branches retained. Reclaimed up to {reclaimed}.",
        plural(count)
    )));
    Ok(())
}

/// Measures every target the caller has not already measured.
///
/// Sizes are presentation-only: they name how much data each removal is about
/// to delete and never decide whether it happens. Measuring up front rather
/// than per target keeps one timed step in front of the removals instead of
/// interleaving a walk between each pair of them.
fn measure_targets(
    plan: &RemovalPlan,
    supplied: &[(PathBuf, size::Size)],
) -> Vec<(PathBuf, size::Size)> {
    let excluded: HashSet<PathBuf> = plan
        .repository
        .worktrees
        .iter()
        .map(|worktree| worktree.path.clone())
        .collect();
    let outstanding = plan
        .targets
        .iter()
        .filter(|target| measured_size(supplied, &target.worktree.path).is_none())
        .count();
    let progress = (outstanding > 0)
        .then(|| {
            ui::TimedProgress::start(
                true,
                &format!("Measuring {outstanding} worktree{}", plural(outstanding)),
            )
            .ok()
        })
        .flatten();
    let sizes: Vec<(PathBuf, size::Size)> = plan
        .targets
        .iter()
        .map(|target| {
            let path = target.worktree.path.clone();
            let size = measured_size(supplied, &path)
                .unwrap_or_else(|| size::measure_now(&path, &excluded));
            (path, size)
        })
        .collect();
    if let Some(progress) = progress {
        let total = size::Total::of(sizes.iter().map(|(_, size)| size));
        let _ = progress.complete(
            &format!(
                "Measured {} worktree{} (up to {total})",
                sizes.len(),
                plural(sizes.len())
            ),
            ui::Completion::Step,
        );
    }
    sizes
}

fn measured_size(measured: &[(PathBuf, size::Size)], path: &Path) -> Option<size::Size> {
    measured
        .iter()
        .find(|(name, _)| name == path)
        .map(|(_, size)| *size)
}

/// Reports every target's state after a batch removal stops partway.
///
/// Removal is fail-fast, so a failed run can leave earlier targets removed and
/// later ones untouched. Without this the error names only the target that
/// failed, which is ambiguous once more than one was requested.
fn render_removal_status(context: &RemovalOutcomeContext, rerun: &str) {
    let states = [
        ("removed", &context.completed_targets),
        ("failed", &context.failed_targets),
        ("not attempted", &context.pending_targets),
    ];
    let total: usize = states.iter().map(|(_, targets)| targets.len()).sum();
    if total <= 1 {
        return;
    }
    let mut lines: Vec<String> = Vec::with_capacity(total + 1);
    for (state, targets) in states {
        for target in targets {
            let label = if target.branch_retained {
                target.branch.clone()
            } else {
                format!("{} at {}", target.branch, target.path.display())
            };
            lines.push(format!("{label}: {state}"));
        }
    }
    lines.push(format!("Rerun {rerun} to retry the rest."));
    let _ = ui::warning(lines.join("\n"));
}

fn render_removal_git_diagnostics(outcome: &RemovalOutcome) {
    for diagnostic in outcome
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.source == "git")
    {
        if !diagnostic.content.trim().is_empty() {
            let _ = ui::step(render::git_output(diagnostic.content.trim_end()));
        }
    }
}

/// Prints a human-readable removal plan without mutation or hook approval.
///
/// # Errors
/// Returns an error when preflight or terminal rendering fails.
pub fn remove_dry_run(branches: &[String], force: bool) -> Result<()> {
    let selection = RemovalSelection::Branches(branches);
    let approved = approve_removal_force(selection, force)?;
    let plan = plan_removal(selection, force, &approved)?;
    render_removal_plan(&plan)
}

fn render_removal_plan(plan: &RemovalPlan) -> Result<()> {
    for target in &plan.targets {
        ui::info(format!(
            "Would remove worktree for {} at {}; branch retained{}.",
            target.worktree.branch_label(),
            target.worktree.path.display(),
            if target.config.pre_remove.is_empty() {
                ""
            } else {
                "; pre-remove hooks require approval and would run"
            }
        ))?;
    }
    ui::finish(format!(
        "Removal plan ready for {} worktree{}.",
        plan.targets.len(),
        plural(plan.targets.len())
    ))
}

/// Prints a fully validated merge plan without writing journals, running hooks, or changing Git.
///
/// # Errors
/// Returns an error when merge preflight fails or output cannot be rendered.
pub fn merge_dry_run(input: &MergeInput) -> Result<()> {
    let journaled_merge::Preparation::Complete(outcome) =
        journaled_merge::prepare(journaled_merge::MergeRequest::ordinary(input))
    else {
        unreachable!("dry-run preparation never grants mutation authority")
    };
    if let Err(error) = &outcome.result {
        bail!(error.message.clone());
    }
    let context = match &outcome.context {
        MergeOutcomeContext::Lifecycle(context)
        | MergeOutcomeContext::Approval {
            lifecycle: context, ..
        } => context,
        MergeOutcomeContext::Completed { .. }
        | MergeOutcomeContext::Unavailable {}
        | MergeOutcomeContext::TargetUnavailable(_) => {
            unreachable!("a successful dry run has planned lifecycle context")
        }
    };
    if let Some(description) = context.target_description() {
        ui::info(description)?;
    }
    if let Some(upstream) = &context.rebase_upstream {
        ui::info(format!("Restack upstream: {upstream}"))?;
    }
    if context.squashes {
        ui::info(if context.squash_commits == 0 {
            format!(
                "Would squash the topic into a single generated-message commit after the rebase onto {}.",
                context.target_branch
            )
        } else {
            format!(
                "Would squash {} commits into a single generated-message commit.",
                context.squash_commits
            )
        })?;
    }
    if let Some(children) = outcome
        .effects
        .iter()
        .find(|effect| effect.action == MergeAction::ReparentChildren.name())
        .and_then(|effect| effect.details.as_ref())
        .and_then(|details| details["children"].as_array())
        .filter(|children| !children.is_empty())
    {
        let count = children.len();
        ui::info(format!(
            "Would reparent {count} {} to {}.",
            child_branch_label(count),
            context.target_branch,
        ))?;
    }
    let follow_up = if context.in_place {
        format!(
            " and switch the primary worktree to {}",
            context.target_branch
        )
    } else if context.policy.no_remove {
        " and retain the topic worktree".to_owned()
    } else {
        " and remove the topic worktree".to_owned()
    };
    let location = if context.in_place {
        String::new()
    } else {
        format!(" at {}", context.target_worktree.display())
    };
    ui::finish(format!(
        "Would merge {} into {}{location}{follow_up}; no changes made.",
        context.source_branch, context.target_branch,
    ))
}

fn observe_merge_action<T>(
    observations: &mut journaled_merge::Observations,
    starting: &str,
    completed: &str,
    failed: &str,
    operation: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _ = observations.progress_started(starting, completed, failed);
    let result = operation();
    if result.is_ok() {
        observations.progress_completed();
    } else {
        observations.progress_failed();
    }
    result
}

fn observe_merge_git(
    observations: &mut journaled_merge::Observations,
    starting: &str,
    completed: &str,
    failed: &str,
    operation: impl FnOnce(LifecycleOutput) -> Result<String>,
) -> Result<String> {
    let output = observations.progress_started(starting, completed, failed);
    let result = operation(output);
    if let Ok(transcript) = &result {
        observations.progress_completed();
        observations.git_output(transcript, output);
    } else {
        observations.progress_failed();
    }
    result
}

fn push_merge_diagnostic(
    diagnostics: &mut Vec<MergeDiagnostic>,
    phase: &'static str,
    stream: &'static str,
    content: &[u8],
) {
    const LIMIT: usize = 16 * 1024;
    if content.is_empty() {
        return;
    }
    diagnostics.push(MergeDiagnostic {
        phase,
        stream,
        content: content[..content.len().min(LIMIT)].to_vec(),
        original_size: content.len(),
        truncated: content.len() > LIMIT,
    });
}

fn push_captured_merge_diagnostic(
    diagnostics: &mut Vec<MergeDiagnostic>,
    phase: &'static str,
    stream: &'static str,
    captured: hook::CapturedStream,
) {
    if captured.original_size == 0 {
        return;
    }
    diagnostics.push(MergeDiagnostic {
        phase,
        stream,
        content: captured.content,
        original_size: captured.original_size,
        truncated: captured.truncated,
    });
}

fn execute_merge_hooks(
    hook_phase: HookPhase,
    diagnostic_phase: &'static str,
    steps: &[crate::config::HookStep],
    destination: &Path,
    observations: &mut journaled_merge::Observations,
    diagnostics: &mut Vec<MergeDiagnostic>,
) -> Result<()> {
    let mut hook_observations = if observations.is_human() {
        hook::Observations::human()
    } else {
        hook::Observations::captured()
    };
    let execution = hook::execute(hook_phase, steps, destination, &mut hook_observations);
    drop(hook_observations.finish());
    let execution = execution?;
    for step in execution.output {
        push_captured_merge_diagnostic(diagnostics, diagnostic_phase, "stdout", step.stdout);
        push_captured_merge_diagnostic(diagnostics, diagnostic_phase, "stderr", step.stderr);
    }
    match execution.outcome {
        HookOutcome::Success => Ok(()),
        HookOutcome::Failed(status) => Err(anyhow::anyhow!(
            "{} hook failed with status {status}",
            hook_phase.key()
        )),
        HookOutcome::Interrupted => Err(anyhow::anyhow!("{} hook interrupted", hook_phase.key())),
    }
}

fn merge_machine_snapshot(
    plan: &MergePlan,
    state: &MergeJournal,
    effects: &MergeEffects,
    changes: journaled_merge::ChangePolicy,
) -> merge_machine::Snapshot {
    let squash = match state.squash {
        SquashStateV2::NotStarted => merge_machine::SquashResumeState::NotStarted,
        SquashStateV2::Prepared { .. } => merge_machine::SquashResumeState::Prepared,
        SquashStateV2::Skipped { .. } => merge_machine::SquashResumeState::Skipped,
        SquashStateV2::Completed { .. } => merge_machine::SquashResumeState::Completed,
        SquashStateV2::LegacyCompleted => merge_machine::SquashResumeState::LegacyCompleted,
    };
    merge_machine::Snapshot {
        journaled: plan.context.journaled || effects.completed(MergeAction::Journal),
        needs_rebase: plan.needs_rebase || plan.context.rebase_active,
        squash,
        integration: plan.integration,
        removes_topic: plan.context.policy.removes_topic(plan.context.in_place),
        stage_all: matches!(changes, journaled_merge::ChangePolicy::IncludeAll),
    }
}

enum PostRebaseSquash {
    Required(squash::RequiredSquash),
    Skipped,
}

enum SquashRevalidationFailure {
    Stale(anyhow::Error),
    Squash(anyhow::Error),
}

impl SquashRevalidationFailure {
    const fn kind(&self) -> MergeExecutionFailureKind {
        match self {
            Self::Stale(_) => MergeExecutionFailureKind::StalePlan,
            Self::Squash(_) => MergeExecutionFailureKind::Squash,
        }
    }

    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Stale(error) | Self::Squash(error) => error,
        }
    }
}

fn revalidate_post_rebase_squash(
    plan: &MergePlan,
    target: &str,
    changes: journaled_merge::ChangePolicy,
) -> std::result::Result<PostRebaseSquash, SquashRevalidationFailure> {
    // A resumed rebase was detached at preflight. Git must have reattached
    // the topic before we assess the final history or generate a message.
    let repository = RepositoryObservation::new(&plan.repository.current().path)
        .repository()
        .map_err(SquashRevalidationFailure::Stale)?;
    if repository.current_branch().ok() != Some(plan.context.source_branch.as_str()) {
        return Err(SquashRevalidationFailure::Stale(anyhow::anyhow!(
            "the checkout no longer names the journaled topic before squash"
        )));
    }
    match squash::assess(squash::AssessRequest {
        repository: &repository,
        config: &plan.config,
        target,
        preview_upstream: None,
        enabled: true,
        final_history: true,
        include_staged: matches!(changes, journaled_merge::ChangePolicy::IncludeAll),
    }) {
        Ok(squash::Assessment::Required(required)) => Ok(PostRebaseSquash::Required(required)),
        Ok(squash::Assessment::Skipped { .. }) => Ok(PostRebaseSquash::Skipped),
        Ok(blocked @ squash::Assessment::Blocked { .. }) => Err(SquashRevalidationFailure::Stale(
            blocked
                .into_required()
                .expect_err("blocked assessment has no capability"),
        )),
        Ok(squash::Assessment::PendingFinalHistory) => Err(SquashRevalidationFailure::Stale(
            anyhow::anyhow!("final post-rebase history is required before squash preparation"),
        )),
        Err(error) => Err(SquashRevalidationFailure::Squash(error)),
    }
}

struct DriverStepFailure {
    kind: MergeExecutionFailureKind,
    message: String,
}

impl DriverStepFailure {
    fn new(kind: MergeExecutionFailureKind, error: impl std::fmt::Display) -> Self {
        Self {
            kind,
            message: error.to_string(),
        }
    }
}

fn run_stage_step(
    plan: &MergePlan,
    state: &MergeJournal,
    mutation: LifecycleMutation<'_>,
    observations: &mut journaled_merge::Observations,
) -> std::result::Result<(), DriverStepFailure> {
    let current = plan.repository.current();
    if HistoryObservation::new(&current.path)
        .status()
        .is_ok_and(|status| !status.is_dirty())
    {
        return Ok(());
    }
    observe_merge_action(
        observations,
        "Staging all changes...",
        "Staged all changes",
        "Failed to stage changes",
        || mutation.stage_all(),
    )
    .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::StalePlan, error))?;
    debug_assert!(state.squash.not_started());
    Ok(())
}

fn run_rebase_step(
    plan: &MergePlan,
    state: &MergeJournal,
    changes: journaled_merge::ChangePolicy,
    mutation: LifecycleMutation<'_>,
    effects: &mut MergeEffects,
    diagnostics: &mut Vec<MergeDiagnostic>,
    observations: &mut journaled_merge::Observations,
) -> std::result::Result<(), DriverStepFailure> {
    if plan.context.rebase_active
        && state.rebase_upstream.is_some()
        && !state
            .owns_active_restack(mutation, &plan.context.source_commit)
            .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::StalePlan, error))?
    {
        return Err(DriverStepFailure::new(
            MergeExecutionFailureKind::StalePlan,
            UNPROVEN_RESTACK,
        ));
    }
    effects.mark(MergeAction::Rebase, true, false);
    let rebase_result = if plan.context.rebase_active {
        observe_merge_git(
            observations,
            "Continuing rebase...",
            "Continued rebase",
            "Failed to continue the rebase",
            |output| match &state.restack {
                Some(checkpoint) => mutation.continue_restack(&checkpoint.id, output),
                None => mutation.continue_rebase(output),
            },
        )
    } else {
        observe_merge_git(
            observations,
            &format!("Rebasing onto {}...", state.target_branch),
            &format!("Rebased onto {}", state.target_branch),
            &format!("Failed to rebase onto {}", state.target_branch),
            |output| {
                let autostash = matches!(changes, journaled_merge::ChangePolicy::IncludeAll);
                if let Some(upstream) = &state.rebase_upstream {
                    let checkpoint = state.restack.as_ref().context(UNPROVEN_RESTACK)?;
                    mutation.restack(
                        &checkpoint.target_commit,
                        upstream,
                        &checkpoint.id,
                        autostash,
                        output,
                    )
                } else if autostash {
                    mutation.rebase_onto_autostash(&state.target_branch, output)
                } else {
                    mutation.rebase_onto(&state.target_branch, output)
                }
            },
        )
    };
    match rebase_result {
        Ok(transcript) => {
            push_merge_diagnostic(diagnostics, "rebase", "stderr", transcript.as_bytes());
            effects.mark(MergeAction::Rebase, true, true);
            Ok(())
        }
        Err(error) => {
            push_merge_diagnostic(
                diagnostics,
                "rebase",
                "stderr",
                error.to_string().as_bytes(),
            );
            Err(DriverStepFailure::new(
                MergeExecutionFailureKind::Rebase,
                error,
            ))
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_squash_step(
    plan: &MergePlan,
    state: &mut MergeJournal,
    changes: journaled_merge::ChangePolicy,
    effects: &mut MergeEffects,
    diagnostics: &mut Vec<MergeDiagnostic>,
    observations: &mut journaled_merge::Observations,
) -> std::result::Result<(), DriverStepFailure> {
    let mut prepared_squash = if let SquashStateV2::Prepared { checkpoint } = &state.squash {
        effects.mark(MergeAction::Squash, true, false);
        let checkpoint = squash_checkpoint(checkpoint)
            .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::Journal, error))?;
        Some(
            squash::resume(checkpoint).map_err(|error| {
                DriverStepFailure::new(MergeExecutionFailureKind::Squash, error)
            })?,
        )
    } else {
        None
    };

    if plan.squash.applicable() && state.squash.not_started() {
        effects.mark(MergeAction::Squash, true, false);
        match revalidate_post_rebase_squash(plan, &state.target_branch, changes) {
            Ok(PostRebaseSquash::Skipped) => {
                state.squash = SquashStateV2::Skipped {
                    reason: SquashSkipReasonV2::SingleCommit,
                };
                write_journal(&plan.repository.common_dir, state).map_err(|error| {
                    DriverStepFailure::new(MergeExecutionFailureKind::Journal, error)
                })?;
                effects.mark(MergeAction::Squash, true, true);
            }
            Ok(PostRebaseSquash::Required(required)) => {
                let preparation = observe_merge_action(
                    observations,
                    "Generating squash commit message...",
                    "Generated squash commit message:",
                    "Failed to generate the squash commit message",
                    || {
                        let preparation = squash::prepare(required)?;
                        if let squash::Preparation::Prepared(prepared) = &preparation {
                            state.squash = SquashStateV2::Prepared {
                                checkpoint: squash_checkpoint_v2(&prepared.checkpoint()),
                            };
                            write_journal(&plan.repository.common_dir, state)?;
                        }
                        Ok(preparation)
                    },
                );
                match preparation {
                    Ok(squash::Preparation::Prepared(prepared)) => {
                        prepared_squash = Some(prepared);
                    }
                    Ok(squash::Preparation::Skipped) => {
                        state.squash = SquashStateV2::Skipped {
                            reason: SquashSkipReasonV2::SingleCommit,
                        };
                        write_journal(&plan.repository.common_dir, state).map_err(|error| {
                            DriverStepFailure::new(MergeExecutionFailureKind::Journal, error)
                        })?;
                        effects.mark(MergeAction::Squash, true, true);
                    }
                    Err(error) => {
                        push_merge_diagnostic(
                            diagnostics,
                            "squash",
                            "stderr",
                            error.to_string().as_bytes(),
                        );
                        return Err(DriverStepFailure::new(
                            MergeExecutionFailureKind::Squash,
                            error,
                        ));
                    }
                }
            }
            Err(failure) => {
                let kind = failure.kind();
                return Err(DriverStepFailure::new(kind, failure.into_error()));
            }
        }
    }

    let Some(prepared) = prepared_squash else {
        return Ok(());
    };
    push_merge_diagnostic(
        diagnostics,
        "squash",
        "stderr",
        prepared.message().as_bytes(),
    );
    observations.commit_message(prepared.message());
    let commit_count = prepared.commit_count();
    let collapse = observe_merge_action(
        observations,
        &format!("Squashing {commit_count} commits..."),
        "Squashed the topic into a single commit",
        "Failed to squash the topic",
        || squash::collapse(prepared).map_err(anyhow::Error::from),
    );
    let collapsed = collapse.map_err(|error| {
        let detail = error.downcast_ref::<squash::CollapseFailure>().map_or_else(
            || error.to_string(),
            |failure| format!("collapse progress {:?}: {failure}", failure.progress()),
        );
        push_merge_diagnostic(diagnostics, "squash", "stderr", detail.as_bytes());
        DriverStepFailure::new(MergeExecutionFailureKind::Squash, error)
    })?;
    state.squash = SquashStateV2::Completed {
        resulting_commit: collapsed.commit().to_owned(),
    };
    write_journal(&plan.repository.common_dir, state)
        .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::Journal, error))?;
    effects.mark(MergeAction::Squash, true, true);
    Ok(())
}

fn run_validation_step(
    plan: &MergePlan,
    state: &mut MergeJournal,
    effects: &mut MergeEffects,
    diagnostics: &mut Vec<MergeDiagnostic>,
    observations: &mut journaled_merge::Observations,
) -> std::result::Result<(), DriverStepFailure> {
    let current = plan.repository.current();
    let current_history = HistoryObservation::new(&current.path);
    let target_history = HistoryObservation::new(&plan.target_worktree);
    let mut candidate = current_history
        .head_commit()
        .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::StalePlan, error))?;

    loop {
        match hook_approval::evaluate(
            &plan.repository,
            HookPhase::PreMerge,
            &plan.config.pre_merge,
        ) {
            Ok(
                hook_approval::Evaluation::NoCommands | hook_approval::Evaluation::Trusted { .. },
            ) => {}
            Ok(hook_approval::Evaluation::ApprovalRequired(_)) => {
                return Err(DriverStepFailure::new(
                    MergeExecutionFailureKind::StalePlan,
                    "pre-merge hook trust changed before execution; retry after approving the current commands",
                ));
            }
            Err(error) => {
                return Err(DriverStepFailure::new(
                    MergeExecutionFailureKind::Validation,
                    error,
                ));
            }
        }
        effects.mark(MergeAction::PreMergeHooks, true, false);
        if let Err(error) = execute_merge_hooks(
            HookPhase::PreMerge,
            "validation",
            &plan.config.pre_merge,
            &current.path,
            observations,
            diagnostics,
        ) {
            push_merge_diagnostic(
                diagnostics,
                "validation",
                "stderr",
                error.to_string().as_bytes(),
            );
            return Err(DriverStepFailure::new(
                MergeExecutionFailureKind::Validation,
                error,
            ));
        }
        if current_history
            .status()
            .map_or(true, |status| status.is_dirty())
        {
            return Err(DriverStepFailure::new(
                MergeExecutionFailureKind::StalePlan,
                "pre-merge hooks left the candidate worktree dirty; clean it before retrying",
            ));
        }
        let refreshed = current_history
            .head_commit()
            .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::StalePlan, error))?;
        if !target_history
            .commit(&plan.context.target_branch)
            .is_ok_and(|head| head == plan.context.target_commit)
        {
            return Err(DriverStepFailure::new(
                MergeExecutionFailureKind::StalePlan,
                "the target advanced during validation; retry to validate the new candidate",
            ));
        }
        if refreshed == candidate {
            break;
        }
        candidate = refreshed;
    }
    effects.mark(MergeAction::PreMergeHooks, true, true);
    state.validated_source = Some(candidate);
    state.validated_target = Some(plan.context.target_commit.clone());
    write_journal(&plan.repository.common_dir, state)
        .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::Journal, error))
}

fn acquire_merge_lineage(
    repository: &Repository,
    integrating: bool,
) -> std::result::Result<LineageLease, DriverStepFailure> {
    let (busy, failed) = if integrating {
        (
            MergeExecutionFailureKind::Busy,
            MergeExecutionFailureKind::Integration,
        )
    } else {
        (
            MergeExecutionFailureKind::Cleanup,
            MergeExecutionFailureKind::Cleanup,
        )
    };
    LineageLease::try_acquire(repository)
        .map_err(|error| DriverStepFailure::new(failed, format_args!("{error:#}")))?
        .ok_or_else(|| {
            DriverStepFailure::new(
                busy,
                "another Pando operation is updating branch lineage; retry after it finishes",
            )
        })
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_integration_step(
    plan: &MergePlan,
    state: &mut MergeJournal,
    mutation: LifecycleMutation<'_>,
    effects: &mut MergeEffects,
    diagnostics: &mut Vec<MergeDiagnostic>,
    observations: &mut journaled_merge::Observations,
) -> std::result::Result<LineageLease, DriverStepFailure> {
    // The topic lease is already held. Take the repository lease only now,
    // after approvals and validation hooks, and hand it to reparenting.
    let lease = acquire_merge_lineage(&plan.repository, true)?;
    let (Some(candidate), Some(validated_target)) = (
        state.validated_source.as_deref(),
        state.validated_target.as_deref(),
    ) else {
        return Err(DriverStepFailure::new(
            MergeExecutionFailureKind::StalePlan,
            "no complete validation checkpoint authorizes integration",
        ));
    };
    let current = plan.repository.current();
    let current_history = HistoryObservation::new(&current.path);
    let target_history = HistoryObservation::new(&plan.target_worktree);
    let (source, target) = (&state.source_branch, &state.target_branch);
    let refs_match = || {
        target_history
            .commit(&format!("refs/heads/{source}"))
            .is_ok_and(|tip| tip == candidate)
            && target_history
                .commit(&format!("refs/heads/{target}"))
                .is_ok_and(|tip| tip == validated_target)
            && target_history
                .is_ancestor(validated_target, candidate)
                .unwrap_or(false)
    };
    let (checkout_branch, checkout_tip) = if plan.resuming_on_target {
        (target, validated_target)
    } else {
        (source, candidate)
    };
    if !RepositoryObservation::new(&current.path).branch_is_checked_out(checkout_branch)
        || !current_history
            .head_commit()
            .is_ok_and(|head| head == checkout_tip)
        || (plan.context.in_place
            && current_history
                .status()
                .map_or(true, |status| status.is_dirty()))
        || !refs_match()
    {
        return Err(DriverStepFailure::new(
            MergeExecutionFailureKind::StalePlan,
            "repository state changed after validation; retry before fast-forwarding",
        ));
    }
    // Validation hooks can change parent records. Recheck before switching or
    // fast-forwarding, using the same bounded observation as preflight.
    let snapshot = Snapshot::observe(&plan.repository)
        .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::StalePlan, error))?;
    if let Some(child) = snapshot.child_on_parent_path(source, target) {
        return Err(DriverStepFailure::new(
            MergeExecutionFailureKind::StalePlan,
            parent_cycle_message(source, target, child, true),
        ));
    }
    if plan.context.in_place && !plan.resuming_on_target {
        observe_merge_git(
            observations,
            &format!("Switching to {}...", state.target_branch),
            &format!("Switched to {}", state.target_branch),
            &format!("Failed to switch to {}", state.target_branch),
            |output| mutation.switch_branch(&state.target_branch, output),
        )
        .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::Integration, error))?;
    }
    let refreshed_repository = RepositoryObservation::new(&plan.target_worktree)
        .repository()
        .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::StalePlan, error))?;
    if !refreshed_repository
        .worktrees
        .iter()
        .any(|worktree| worktree.path == current.path)
        || refreshed_repository.current().head.as_deref() != Some(validated_target)
        || !RepositoryObservation::new(&plan.target_worktree).branch_is_checked_out(target)
        || !refs_match()
    {
        return Err(DriverStepFailure::new(
            MergeExecutionFailureKind::StalePlan,
            "source, target, checkout, ancestry, or worktree registration changed before integration; retry",
        ));
    }
    effects.mark(MergeAction::FastForwardMerge, true, false);
    let transcript = observe_merge_git(
        observations,
        &format!("Merging into {}...", state.target_branch),
        &format!("Merged into {}", state.target_branch),
        &format!("Failed to merge into {}", state.target_branch),
        |output| mutation.fast_forward(&state.source_branch, output),
    )
    .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::Integration, error))?;
    push_merge_diagnostic(diagnostics, "integration", "stderr", transcript.as_bytes());
    effects.mark(MergeAction::FastForwardMerge, true, true);
    state.cleanup_pending = true;
    write_journal(&plan.repository.common_dir, state)
        .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::Journal, error))?;
    Ok(lease)
}

fn run_reparent_step(
    plan: &MergePlan,
    state: &MergeJournal,
    lease: Option<LineageLease>,
    effects: &mut MergeEffects,
    observations: &mut journaled_merge::Observations,
) -> std::result::Result<(), DriverStepFailure> {
    let lease = match lease {
        Some(lease) => lease,
        None => acquire_merge_lineage(&plan.repository, false)?,
    };
    // Observe again after potential native Git hooks and history rewrites.
    // Only the branches that still name the landed source may be changed.
    let snapshot = Snapshot::observe(&plan.repository)
        .map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::Cleanup, error))?;
    let history = HistoryObservation::new(&plan.target_worktree);
    let (source, target) = (&state.source_branch, &state.target_branch);
    let proved = snapshot
        .local_commit(source)
        .zip(snapshot.local_commit(target))
        .is_some_and(|(source_commit, target_commit)| {
            state.observe_integration(history, source_commit, target_commit)
                == merge_machine::IntegrationRecovery::Completed
        });
    if !proved {
        return Err(DriverStepFailure::new(
            MergeExecutionFailureKind::StalePlan,
            "source, target, or validation ancestry changed after integration; reconcile the lifecycle journal before retrying",
        ));
    }
    if let Some(child) = snapshot.child_on_parent_path(source, target) {
        return Err(DriverStepFailure::new(
            MergeExecutionFailureKind::StalePlan,
            parent_cycle_message(source, target, child, true),
        ));
    }
    let children: Vec<_> = snapshot.direct_children(source).collect();
    if children.is_empty() {
        return Ok(());
    }
    let mutation = git::WorktreeMutation::new(&plan.target_worktree);
    let mut rewritten = Vec::new();
    effects.mark(MergeAction::ReparentChildren, true, false);
    let count = children.len();
    let label = child_branch_label(count);
    let result = observe_merge_action(
        observations,
        &format!("Reparenting {count} {label} to {target}..."),
        &format!("Reparented {count} {label} to {target}"),
        "Failed to reparent child branches",
        || {
            let proposed = state.pre_rebase_source_tip.as_deref();
            let ancestry = if let Some(proposed) = proposed {
                history
                    .child_cut_ancestry(
                        proposed,
                        children
                            .iter()
                            .map(|(_, commit, record)| git::ChildReplayCut {
                                head: commit,
                                recorded: record.tip.as_deref(),
                            }),
                    )
                    .context("cannot verify the replay boundaries for direct children")?
            } else {
                vec![None; count]
            };
            for ((branch, _, _), ancestry) in children.into_iter().zip(ancestry) {
                // Preserve a usable replay cut unless the proposed one advances it.
                let tip = proposed
                    .filter(|_| ancestry.is_some_and(|cut| cut.in_proposed || !cut.in_child));
                mutation
                    .record_parent(&lease, branch, target, tip)
                    .with_context(|| {
                        format!(
                            "failed to reparent branch {branch:?} from {source:?} to {target:?}"
                        )
                    })?;
                rewritten.push(ChildReparent {
                    branch,
                    from: source,
                    to: target,
                });
            }
            Ok(())
        },
    );
    effects.reparent_children.details = reparent_details(true, &rewritten);
    effects.mark(MergeAction::ReparentChildren, true, result.is_ok());
    result.map_err(|error| DriverStepFailure::new(MergeExecutionFailureKind::Cleanup, error))
}

fn execution_failure(
    plan: &MergePlan,
    effects: MergeEffects,
    diagnostics: Vec<MergeDiagnostic>,
    phase: MergePhase,
    kind: MergeExecutionFailureKind,
    error: impl std::fmt::Display,
) -> MergeExecutionOutcome {
    let mut context = plan.context.clone();
    context.phase = phase;
    context.cleanup_pending |= effects.completed(MergeAction::FastForwardMerge);
    context.journaled = effects.completed(MergeAction::Journal) || plan.context.journaled;
    MergeExecutionOutcome {
        context,
        effects: effects.into_protocol(),
        diagnostics,
        destination: None,
        failure: Some((kind, error.to_string())),
    }
}

/// Executes an already validated merge plan, including cleanup-only recovery.
///
/// The journal is established before the first Git mutation, and effects are
/// updated beside their transitions so adapters never infer progress.
///
/// # Panics
/// Panics if the validated plan lacks a primary worktree, which is a planner
/// invariant.
#[must_use]
#[allow(clippy::too_many_lines)]
fn execute_merge(
    plan: &MergePlan,
    input: &MergeInput,
    changes: journaled_merge::ChangePolicy,
    observations: &mut journaled_merge::Observations,
) -> MergeExecutionOutcome {
    let mut effects = plan.effects.clone();
    let mut diagnostics = Vec::new();
    let current = plan.repository.current();
    let current_history = HistoryObservation::new(&current.path);
    let target_history = HistoryObservation::new(&plan.target_worktree);
    let current_mutation = LifecycleMutation::new(&current.path);
    let target_mutation = LifecycleMutation::new(&plan.target_worktree);
    if !current_history
        .head_commit()
        .is_ok_and(|head| Some(head.as_str()) == current.head.as_deref())
        || (plan.integration == merge_machine::IntegrationRecovery::Completed
            && !RepositoryObservation::new(&current.path).branch_is_checked_out(
                if plan.resuming_on_target {
                    &plan.context.target_branch
                } else {
                    &plan.context.source_branch
                },
            ))
        || !target_history
            .commit(&format!("refs/heads/{}", plan.context.target_branch))
            .is_ok_and(|head| head == plan.context.target_commit)
        || (!plan.context.rebase_active
            && !plan.resuming_squash
            && matches!(changes, journaled_merge::ChangePolicy::RequireClean)
            && current_history
                .status()
                .map_or(true, |status| status.is_dirty()))
    {
        return execution_failure(
            plan,
            effects,
            diagnostics,
            MergePhase::Planned,
            MergeExecutionFailureKind::StalePlan,
            "repository state changed after merge planning; retry to create a fresh plan",
        );
    }
    let identity = match RepositoryObservation::new(&current.path).worktree_identity() {
        Ok(identity) => identity,
        Err(error) => {
            return execution_failure(
                plan,
                effects,
                diagnostics,
                MergePhase::Planned,
                MergeExecutionFailureKind::StalePlan,
                error,
            );
        }
    };
    let mut state = if plan.context.journaled {
        match read_journal(&plan.repository.common_dir, &identity) {
            Ok(Some(state)) => state,
            Ok(None) => {
                return execution_failure(
                    plan,
                    effects,
                    diagnostics,
                    MergePhase::Planned,
                    MergeExecutionFailureKind::StalePlan,
                    "the lifecycle journal disappeared after merge planning; retry to create a fresh plan",
                );
            }
            Err(error) => {
                return execution_failure(
                    plan,
                    effects,
                    diagnostics,
                    MergePhase::Planned,
                    MergeExecutionFailureKind::Journal,
                    error,
                );
            }
        }
    } else {
        MergeJournal {
            topic_path: current.path.clone(),
            topic_identity: identity,
            source_branch: plan.context.source_branch.clone(),
            target_branch: plan.context.target_branch.clone(),
            into: input.into.clone(),
            target_source: Some(plan.context.target_source),
            rebase_upstream: plan.context.rebase_upstream.clone(),
            pre_rebase_source_tip: Some(plan.context.source_commit.clone()),
            restack: plan.context.rebase_upstream.as_ref().map(|_| {
                RestackCheckpoint::new(
                    plan.context.target_commit.clone(),
                    current_mutation.restack_origin_stamp(
                        &plan.context.source_branch,
                        &plan.context.source_commit,
                    ),
                )
            }),
            no_rebase: plan.context.policy.no_rebase,
            no_remove: plan.context.policy.no_remove,
            no_squash: plan.context.policy.no_squash,
            yolo_stage_all: matches!(changes, journaled_merge::ChangePolicy::IncludeAll),
            squash: initial_squash_state(
                plan.context.policy.no_squash || !plan.config.squash,
                &plan.squash,
            ),
            cleanup_pending: false,
            validated_source: None,
            validated_target: None,
        }
    };
    let mut machine_result = merge_machine::StepResult::Start;
    let mut lineage_lease = None;
    let mut terminal_outcome = None;
    loop {
        let snapshot = merge_machine_snapshot(plan, &state, &effects, changes);
        match merge_machine::transition(snapshot, machine_result) {
            merge_machine::Instruction::ExitFailure(failure) => {
                if let Some(outcome) = terminal_outcome {
                    return outcome;
                }
                return execution_failure(
                    plan,
                    effects,
                    diagnostics,
                    failure.phase,
                    failure.kind,
                    failure.message,
                );
            }
            merge_machine::Instruction::ExitSuccess => {
                return terminal_outcome
                    .expect("a successful terminal transition follows a terminal driver step");
            }
            merge_machine::Instruction::Run(step) => {
                let result = match step {
                    merge_machine::Step::PersistJournal => {
                        effects.mark(MergeAction::Journal, true, false);
                        write_journal(&plan.repository.common_dir, &state)
                            .map_err(|error| {
                                DriverStepFailure::new(MergeExecutionFailureKind::Journal, error)
                            })
                            .map(|()| {
                                effects.mark(MergeAction::Journal, true, true);
                            })
                    }
                    merge_machine::Step::StageBeforeRebase
                    | merge_machine::Step::StageAfterRebase => {
                        run_stage_step(plan, &state, current_mutation, observations)
                    }
                    merge_machine::Step::Rebase => run_rebase_step(
                        plan,
                        &state,
                        changes,
                        current_mutation,
                        &mut effects,
                        &mut diagnostics,
                        observations,
                    ),
                    merge_machine::Step::Squash => run_squash_step(
                        plan,
                        &mut state,
                        changes,
                        &mut effects,
                        &mut diagnostics,
                        observations,
                    ),
                    merge_machine::Step::Validation => run_validation_step(
                        plan,
                        &mut state,
                        &mut effects,
                        &mut diagnostics,
                        observations,
                    ),
                    merge_machine::Step::Integration => run_integration_step(
                        plan,
                        &mut state,
                        target_mutation,
                        &mut effects,
                        &mut diagnostics,
                        observations,
                    )
                    .map(|lease| lineage_lease = Some(lease)),
                    merge_machine::Step::RecordObservedIntegration => {
                        effects.mark(MergeAction::FastForwardMerge, false, true);
                        if state.cleanup_pending {
                            Ok(())
                        } else {
                            state.cleanup_pending = true;
                            write_journal(&plan.repository.common_dir, &state).map_err(|error| {
                                DriverStepFailure::new(MergeExecutionFailureKind::Journal, error)
                            })
                        }
                    }
                    merge_machine::Step::ReparentChildren => run_reparent_step(
                        plan,
                        &state,
                        lineage_lease.take(),
                        &mut effects,
                        observations,
                    ),
                    merge_machine::Step::Cleanup => {
                        let outcome = execute_merge_cleanup(
                            plan,
                            &state,
                            effects.clone(),
                            diagnostics.clone(),
                            observations,
                        );
                        let result = outcome.failure.as_ref().map_or(Ok(()), |(kind, message)| {
                            Err(DriverStepFailure::new(*kind, message))
                        });
                        terminal_outcome = Some(outcome);
                        result
                    }
                    merge_machine::Step::FinishRetained => {
                        let outcome = finish_retained_merge(
                            plan,
                            &state,
                            effects.clone(),
                            diagnostics.clone(),
                        );
                        let result = outcome.failure.as_ref().map_or(Ok(()), |(kind, message)| {
                            Err(DriverStepFailure::new(*kind, message))
                        });
                        terminal_outcome = Some(outcome);
                        result
                    }
                };
                machine_result = match result {
                    Ok(()) => merge_machine::StepResult::Completed(step),
                    Err(failure) => {
                        merge_machine::StepResult::failed(step, failure.kind, failure.message)
                    }
                };
            }
        }
    }
}

fn finish_retained_merge(
    plan: &MergePlan,
    state: &MergeJournal,
    mut effects: MergeEffects,
    diagnostics: Vec<MergeDiagnostic>,
) -> MergeExecutionOutcome {
    effects.mark(MergeAction::JournalCleanup, true, false);
    if let Err(error) = remove_journal(&plan.repository.common_dir, &state.topic_identity) {
        return execution_failure(
            plan,
            effects,
            diagnostics,
            MergePhase::Complete,
            MergeExecutionFailureKind::JournalCleanup,
            error,
        );
    }
    effects.mark(MergeAction::JournalCleanup, true, true);
    let mut context = plan.context.clone();
    context.phase = MergePhase::Complete;
    context.cleanup_pending = false;
    context.journaled = false;
    MergeExecutionOutcome {
        context,
        effects: effects.into_protocol(),
        diagnostics,
        destination: None,
        failure: None,
    }
}

#[allow(clippy::too_many_lines)] // Cleanup records each transition beside its failure.
fn execute_merge_cleanup(
    plan: &MergePlan,
    state: &MergeJournal,
    mut effects: MergeEffects,
    mut diagnostics: Vec<MergeDiagnostic>,
    observations: &mut journaled_merge::Observations,
) -> MergeExecutionOutcome {
    let failure = |effects, diagnostics, kind, error: anyhow::Error| {
        execution_failure(plan, effects, diagnostics, MergePhase::Cleanup, kind, error)
    };
    match hook_approval::evaluate(
        &plan.repository,
        HookPhase::PreRemove,
        &plan.config.pre_remove,
    ) {
        Ok(hook_approval::Evaluation::NoCommands | hook_approval::Evaluation::Trusted { .. }) => {}
        Ok(hook_approval::Evaluation::ApprovalRequired(_)) => {
            return failure(
                effects,
                diagnostics,
                MergeExecutionFailureKind::StalePlan,
                anyhow::anyhow!(
                    "pre-remove hook trust changed before cleanup; retry after approving the current commands"
                ),
            );
        }
        Err(error) => {
            return failure(
                effects,
                diagnostics,
                MergeExecutionFailureKind::Cleanup,
                error,
            );
        }
    }
    effects.mark(MergeAction::PreRemoveHooks, true, false);
    let hook_result = execute_merge_hooks(
        HookPhase::PreRemove,
        "cleanup",
        &plan.config.pre_remove,
        &state.topic_path,
        observations,
        &mut diagnostics,
    );
    if let Err(error) = hook_result {
        push_merge_diagnostic(
            &mut diagnostics,
            "cleanup",
            "stderr",
            error.to_string().as_bytes(),
        );
        return failure(
            effects,
            diagnostics,
            MergeExecutionFailureKind::Cleanup,
            error,
        );
    }
    effects.mark(MergeAction::PreRemoveHooks, true, true);

    let Some(worktree) = plan
        .repository
        .worktrees
        .iter()
        .find(|worktree| worktree.path == state.topic_path)
    else {
        return failure(
            effects,
            diagnostics,
            MergeExecutionFailureKind::Removal,
            anyhow::anyhow!("journaled topic worktree is no longer registered"),
        );
    };
    if let Err(error) = check_removable(worktree, false) {
        return failure(
            effects,
            diagnostics,
            MergeExecutionFailureKind::Removal,
            error,
        );
    }
    let primary = plan
        .repository
        .primary
        .as_ref()
        .expect("a merge plan always has a primary worktree");
    effects.mark(MergeAction::RemoveWorktree, true, false);
    let mutation = git::WorktreeMutation::new(primary);
    let removal = mutation.remove(&state.topic_path, git::RemovalMode::Safe);
    let removal = match removal {
        Ok(removal) => removal,
        Err(error) => {
            push_merge_diagnostic(
                &mut diagnostics,
                "cleanup",
                "stderr",
                error.to_string().as_bytes(),
            );
            return failure(
                effects,
                diagnostics,
                MergeExecutionFailureKind::Removal,
                error,
            );
        }
    };
    push_merge_diagnostic(&mut diagnostics, "cleanup", "stdout", &removal.stdout);
    push_merge_diagnostic(&mut diagnostics, "cleanup", "stderr", &removal.stderr);
    observations.git_output(
        &String::from_utf8_lossy(&removal.stdout),
        LifecycleOutput::Captured,
    );
    observations.git_output(
        &String::from_utf8_lossy(&removal.stderr),
        LifecycleOutput::Captured,
    );
    if !removal.status.success() {
        return failure(
            effects,
            diagnostics,
            MergeExecutionFailureKind::Removal,
            anyhow::anyhow!("git worktree remove failed"),
        );
    }
    effects.mark(MergeAction::RemoveWorktree, true, true);
    effects.mark(MergeAction::Destination, true, true);
    let destination = Some(plan.target_worktree.clone());

    effects.mark(MergeAction::JournalCleanup, true, false);
    if let Err(error) = remove_journal(&plan.repository.common_dir, &state.topic_identity) {
        let mut outcome = failure(
            effects,
            diagnostics,
            MergeExecutionFailureKind::JournalCleanup,
            error,
        );
        outcome.destination = destination;
        return outcome;
    }
    effects.mark(MergeAction::JournalCleanup, true, true);
    let mut context = plan.context.clone();
    context.phase = MergePhase::Complete;
    context.cleanup_pending = false;
    context.journaled = false;
    MergeExecutionOutcome {
        context,
        effects: effects.into_protocol(),
        diagnostics,
        destination,
        failure: None,
    }
}

/// Integrates the current topic branch into the resolved target branch.
///
/// # Errors
///
/// Returns an error when merge preconditions, hooks, Git execution, or cleanup fails.
pub fn merge(input: &MergeInput) -> Result<()> {
    run_human_merge(journaled_merge::MergeRequest::ordinary(input))
}

fn run_human_merge(request: journaled_merge::MergeRequest) -> Result<()> {
    let mut preparation = journaled_merge::prepare(request);
    loop {
        match preparation {
            journaled_merge::Preparation::Ready(prepared) => {
                if let Some(description) = prepared.target_description() {
                    let _ = ui::info(description);
                }
                let mut observations = journaled_merge::Observations::human();
                let outcome = prepared.run(&mut observations);
                drop(observations.finish());
                return finish_human_merge(&outcome);
            }
            journaled_merge::Preparation::ApprovalRequired(pending) => {
                if pending.requirement() == journaled_merge::ApprovalRequirement::SquashGenerator {
                    return pending.approve_interactively();
                }
                pending.approve_interactively()?;
                preparation = pending.reprepare();
            }
            journaled_merge::Preparation::Complete(outcome) => {
                return finish_human_merge(&outcome);
            }
        }
    }
}

fn finish_human_merge(outcome: &MergeOutcome) -> Result<()> {
    let destination_delivery = outcome
        .destination
        .as_deref()
        .map_or(Ok(()), write_destination);
    let epilogue = match &outcome.result {
        Ok(MergeResult::InPlace { .. }) => "; primary worktree switched to target.",
        Ok(MergeResult::Retained { .. }) => "; worktree retained.",
        Ok(MergeResult::Removed { .. }) => "; worktree removed.",
        Ok(MergeResult::DryRun { .. }) => {
            unreachable!("human merge execution is not a dry run")
        }
        Err(error) => bail!(error.message.clone()),
    };
    destination_delivery?;
    let context = match &outcome.context {
        MergeOutcomeContext::Lifecycle(context)
        | MergeOutcomeContext::Approval {
            lifecycle: context, ..
        }
        | MergeOutcomeContext::Completed {
            initial: context, ..
        } => context,
        MergeOutcomeContext::Unavailable {} | MergeOutcomeContext::TargetUnavailable(_) => {
            unreachable!("a successful merge always has lifecycle context")
        }
    };
    let squashed = outcome
        .effects
        .iter()
        .find(|effect| effect.action == "squash")
        .is_some_and(|effect| effect.completed);
    let _ = ui::finish(styled_merge_summary(
        &context.source_branch,
        &context.target_branch,
        squashed,
        epilogue,
    ));
    Ok(())
}

/// Integrates local changes directly into one generated squash commit.
///
/// # Errors
///
/// Returns an error when merge preconditions, hooks, Git execution, or cleanup fails.
pub fn merge_yolo(input: &MergeInput) -> Result<()> {
    run_human_merge(journaled_merge::MergeRequest::include_all(input))
}

fn styled_merge_summary(source: &str, target: &str, squashed: bool, epilogue: &str) -> String {
    format!(
        "{} {} {} {}{}",
        ui::success_style().apply_to(if squashed {
            "Squashed and merged"
        } else {
            "Merged"
        }),
        ui::worktree_data_style().apply_to(source),
        ui::success_style().apply_to("into"),
        ui::worktree_data_style().apply_to(target),
        ui::success_style().apply_to(epilogue),
    )
}

const fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Performs complete removal preflight without hooks, Git mutation, or journal cleanup.
///
/// # Errors
/// Returns an error for invalid repository state, targets, journals, or force policy.
pub fn plan_remove(branches: &[String], force: bool) -> PreflightResult<RemovalPlan> {
    plan_removal(RemovalSelection::Branches(branches), force, &[])
}

#[derive(Clone, Copy)]
enum RemovalSelection<'selection> {
    Branches(&'selection [String]),
    Paths(&'selection [PathBuf]),
}

fn plan_removal(
    selection: RemovalSelection<'_>,
    force: bool,
    approved: &[PathBuf],
) -> PreflightResult<RemovalPlan> {
    let cwd = env::current_dir().context("failed to read the current directory")?;
    let repository = RepositoryObservation::new(&cwd).repository()?;
    let primary = repository
        .primary
        .clone()
        .context("cannot remove a worktree from a bare repository")?;
    let worktrees =
        select_removal_targets(&repository, selection, force, approved).map_err(|error| {
            error
                .downcast::<PreflightFailure>()
                .unwrap_or_else(PreflightFailure::from)
        })?;
    let mut targets = Vec::with_capacity(worktrees.len());
    for worktree in worktrees {
        let stale_journal = inspect_removal_state(&repository, &worktree).map_err(|error| {
            error
                .downcast::<PreflightFailure>()
                .unwrap_or_else(PreflightFailure::from)
        })?;
        let config = EffectiveConfig::load_for_worktree(&repository, &worktree.path)?;
        targets.push(RemovalTarget {
            worktree,
            config,
            stale_journal,
        });
    }
    targets.sort_by_key(|target| target.worktree.path == repository.current().path);
    let current = repository.current().path.clone();
    let target_context = targets
        .iter()
        .map(|target| RemovalTargetContext {
            branch: target.worktree.branch_label().to_owned(),
            path: BytePath::path(&target.worktree.path),
            branch_retained: matches!(target.worktree.kind, WorktreeKind::Branch(_)),
            current: target.worktree.path == current,
            force: force || approved.contains(&target.worktree.path),
            pre_remove_hooks: target.config.pre_remove.len(),
        })
        .collect::<Vec<_>>();
    let destination = target_context
        .iter()
        .any(|target| target.current)
        .then(|| BytePath::path(&primary));
    let mut effects = Vec::with_capacity(targets.len() * 2 + usize::from(destination.is_some()));
    for target in &target_context {
        let details = Some(serde_json::json!({
            "branch": target.branch,
            "path": target.path,
            "branch_retained": target.branch_retained,
        }));
        effects.push(Effect {
            action: "pre_remove_hooks".into(),
            attempted: false,
            completed: false,
            details: details.clone(),
        });
        effects.push(Effect {
            action: "remove_worktree".into(),
            attempted: false,
            completed: false,
            details,
        });
    }
    if let Some(destination) = &destination {
        effects.push(Effect {
            action: "destination".into(),
            attempted: false,
            completed: false,
            details: Some(serde_json::json!({"path": destination})),
        });
    }
    let context = RemovalContext {
        primary_worktree: BytePath::path(&primary),
        current_worktree: BytePath::path(&current),
        force,
        targets: target_context,
        destination,
    };
    Ok(RemovalPlan {
        repository,
        primary,
        current,
        targets,
        force,
        context,
        effects,
    })
}

fn select_removal_targets(
    repository: &Repository,
    selection: RemovalSelection<'_>,
    force: bool,
    approved: &[PathBuf],
) -> Result<Vec<Worktree>> {
    let worktrees: Vec<&Worktree> = match selection {
        RemovalSelection::Paths(paths) => paths
            .iter()
            .map(|path| {
                repository
                    .worktrees
                    .iter()
                    .find(|worktree| &worktree.path == path)
                    .ok_or_else(|| {
                        preflight(
                            PreflightFailureKind::UnknownTarget,
                            format!("no registered worktree at {}", path.display()),
                        )
                    })
            })
            .collect::<std::result::Result<_, _>>()?,
        RemovalSelection::Branches(branches) => {
            let branches = if branches.is_empty() {
                vec![repository.current_branch()?.to_owned()]
            } else {
                branches.to_vec()
            };
            branches
                .iter()
                .map(|branch| {
                    repository.worktrees.iter().find(|worktree|
                    matches!(&worktree.kind, WorktreeKind::Branch(name) if name == branch))
                    .ok_or_else(|| preflight(PreflightFailureKind::UnknownTarget,
                        format!("no registered topic worktree is attached to branch {branch:?}")))
                })
                .collect::<std::result::Result<_, _>>()?
        }
    };
    let mut seen = HashSet::new();
    if worktrees
        .iter()
        .any(|worktree| !seen.insert(&worktree.path))
    {
        return Err(preflight(
            PreflightFailureKind::DuplicateTarget,
            "duplicate worktree targets are not allowed",
        )
        .into());
    }
    let mut targets = Vec::with_capacity(worktrees.len());
    for target in worktrees {
        if Some(&target.path) == repository.primary.as_ref() {
            return Err(preflight(
                PreflightFailureKind::PrimaryForbidden,
                "the primary worktree cannot be removed",
            )
            .into());
        }
        check_removable(target, force || approved.contains(&target.path))?;
        targets.push(target.clone());
    }
    Ok(targets)
}

fn inspect_removal_state(repository: &Repository, target: &Worktree) -> Result<Option<PathBuf>> {
    let identity = RepositoryObservation::new(&target.path).worktree_identity()?;
    let Some(state) = read_journal(&repository.common_dir, &identity)? else {
        return Ok(None);
    };
    if state.topic_identity != identity || state.topic_path != target.path {
        return Err(preflight(
            PreflightFailureKind::JournalInvalid,
            format!(
                "lifecycle journal for {} is malformed or does not match its worktree identity",
                target.path.display()
            ),
        )
        .into());
    }
    if state.cleanup_pending || LifecycleMutation::new(&target.path).rebase_in_progress()? {
        return Err(preflight(PreflightFailureKind::LifecycleActive, format!("worktree {} has an active lifecycle operation; rerun pando merge to recover it before removal", target.path.display())).into());
    }
    Ok(Some(journal_path(&repository.common_dir, &identity)))
}

/// Fresh force requirements for the picker's confirmation, keyed by worktree path.
pub(crate) fn removal_warnings(paths: &[PathBuf]) -> Result<Vec<(PathBuf, String)>> {
    let plan = plan_removal(RemovalSelection::Paths(paths), true, &[])?;
    force_warnings(&plan)
}

fn force_warnings(plan: &RemovalPlan) -> Result<Vec<(PathBuf, String)>> {
    plan.targets
        .iter()
        .filter_map(|target| match removal_force_warning(&target.worktree) {
            Ok(Some(warning)) => Some(Ok((target.worktree.path.clone(), warning))),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        })
        .collect()
}

fn removal_label(target: &Worktree) -> String {
    match &target.kind {
        WorktreeKind::Branch(branch) => branch.clone(),
        _ => format!("{} at {}", target.branch_label(), target.path.display()),
    }
}

fn removal_force_warning(target: &Worktree) -> Result<Option<String>> {
    let dirty = HistoryObservation::new(&target.path).status()?.is_dirty();
    let submodules = RepositoryObservation::new(&target.path).has_initialized_submodules()?;
    if !dirty && !submodules {
        return Ok(None);
    }
    let label = removal_label(target);
    let mut warning = String::new();
    if dirty {
        let _ = write!(warning, "Removing {label} discards uncommitted changes.");
    }
    if submodules {
        if !warning.is_empty() {
            warning.push(' ');
        }
        let _ = write!(
            warning,
            "Removing {label} deletes initialized submodules and their local contents."
        );
    }
    Ok(Some(warning))
}

fn approve_removal_force(selection: RemovalSelection<'_>, force: bool) -> Result<Vec<PathBuf>> {
    if force || !ui::is_interactive() {
        return Ok(Vec::new());
    }
    let plan = plan_removal(selection, true, &[])?;
    let mut approved = Vec::new();
    for (path, warning) in force_warnings(&plan)? {
        ui::warning(warning)?;
        let confirmed = ui::prompt_result(
            cliclack::confirm(format!("Force-remove worktree at {}?", path.display()))
                .initial_value(false)
                .interact(),
            "removal cancelled",
            "failed to read the removal confirmation from the terminal",
        )?;
        if !confirmed {
            return Err(ui::declined_noop("Removal declined.", "Nothing removed."));
        }
        approved.push(path);
    }
    Ok(approved)
}

fn check_removable(target: &Worktree, force: bool) -> Result<()> {
    // Repository discovery reports only accessibility, so observe this one
    // target's clean/dirty condition now rather than every worktree's up front.
    let target = &Worktree {
        condition: RepositoryObservation::worktree_condition(target),
        ..target.clone()
    };
    if target.locked.is_some()
        || target.prunable.is_some()
        || matches!(target.kind, WorktreeKind::Bare | WorktreeKind::Unknown)
    {
        bail!(
            "worktree {} is not removable: {}",
            target.path.display(),
            target.state_label()
        );
    }
    if !force {
        if let Some(reason) = removal_force_warning(target)? {
            return Err(preflight(
                PreflightFailureKind::ForceRequired,
                format!("{reason} Rerun with --force to discard only worktree contents."),
            )
            .into());
        }
    }
    if !matches!(target.condition, Condition::Clean | Condition::Dirty) {
        bail!(
            "worktree {} is not removable: {}",
            target.path.display(),
            target.state_label()
        );
    }
    Ok(())
}

/// Finds the one worktree that has the target branch checked out.
///
/// An in-place merge integrates in the primary worktree itself, so there the
/// target must not be checked out anywhere else.
fn locate_target_worktree(
    repository: &Repository,
    target: &str,
    source: MergeTargetSource,
    parent_branch: Option<&str>,
    in_place: bool,
) -> PreflightResult<PathBuf> {
    let primary = repository
        .primary
        .as_ref()
        .context("cannot merge from a bare repository")?;
    let owners: Vec<&Worktree> = repository
        .worktrees
        .iter()
        .filter(
            |worktree| matches!(&worktree.kind, WorktreeKind::Branch(branch) if branch == target),
        )
        .collect();
    let unavailable = |problem| {
        Err(target_unavailable(
            repository,
            target,
            source,
            parent_branch,
            problem,
            &owners,
        ))
    };
    if in_place {
        return if owners.iter().any(|owner| owner.path != *primary) {
            unavailable(MergeTargetProblem::CheckedOutElsewhere)
        } else {
            Ok(primary.clone())
        };
    }
    match owners.as_slice() {
        [] => unavailable(MergeTargetProblem::NotCheckedOut),
        [owner] if owner.path == repository.current().path => Err(preflight(
            PreflightFailureKind::NothingToMerge,
            format!(
                "the current worktree is already on {target:?}; check out a topic branch before merging"
            ),
        )),
        [owner] => Ok(owner.path.clone()),
        _ => unavailable(MergeTargetProblem::Ambiguous),
    }
}

/// Refuses a target worktree that cannot safely receive the fast-forward.
/// Untracked files do not block it; Git itself refuses to overwrite them.
fn check_target_worktree(
    repository: &Repository,
    target: &str,
    source: MergeTargetSource,
    parent_branch: Option<&str>,
    path: &Path,
) -> PreflightResult<()> {
    let owner = repository
        .worktrees
        .iter()
        .find(|worktree| worktree.path == path)
        .context("the target worktree is no longer registered")?;
    let problem = if owner.locked.is_some() {
        Some(MergeTargetProblem::Locked)
    } else if owner.prunable.is_some()
        || matches!(
            owner.condition,
            Condition::Missing | Condition::Inaccessible
        )
    {
        Some(MergeTargetProblem::Inaccessible)
    } else if HistoryObservation::new(path)
        .status()?
        .entries
        .iter()
        .any(|entry| !entry.is_untracked())
    {
        Some(MergeTargetProblem::Dirty)
    } else {
        None
    };
    problem.map_or(Ok(()), |problem| {
        Err(target_unavailable(
            repository,
            target,
            source,
            parent_branch,
            problem,
            &[owner],
        ))
    })
}

fn target_unavailable(
    repository: &Repository,
    target: &str,
    source: MergeTargetSource,
    parent_branch: Option<&str>,
    problem: MergeTargetProblem,
    owners: &[&Worktree],
) -> PreflightFailure {
    let primary = repository.primary.clone().unwrap_or_default();
    let primary_branch = primary_branch(repository).ok();
    let subject = format!("{} {target:?} ({})", source.subject(), source.origin());
    let paths = owners
        .iter()
        .map(|owner| owner.path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let message = match problem {
        MergeTargetProblem::NotCheckedOut => {
            let primary_state = primary_branch.as_deref().map_or_else(
                || "the primary worktree is detached".to_owned(),
                |branch| format!("the primary worktree is on {branch:?}"),
            );
            let configure = match source {
                MergeTargetSource::Journal | MergeTargetSource::Argument => "",
                MergeTargetSource::Parent => ", or override the parent with --into <branch>",
                _ => {
                    ", or set worktrees.target-branch in .pando.local.yaml, .pando.yaml, or the global config"
                }
            };
            format!(
                "{subject} is not checked out in any worktree and {primary_state}; create a target worktree with 'pando switch {target}', switch the primary worktree to {target}{configure}"
            )
        }
        MergeTargetProblem::Ambiguous => format!(
            "{subject} is checked out in more than one worktree ({paths}); keep it checked out in only one before merging"
        ),
        MergeTargetProblem::CheckedOutElsewhere => format!(
            "{subject} is checked out in {paths}, so the primary worktree cannot switch to it; switch that worktree to another branch or merge from a linked topic worktree"
        ),
        MergeTargetProblem::Dirty => format!(
            "{subject} is checked out in {paths}, which has uncommitted changes; commit or stash them there before merging"
        ),
        MergeTargetProblem::Locked => format!(
            "{subject} is checked out in {paths}, which is locked; unlock it with 'git worktree unlock' before merging"
        ),
        MergeTargetProblem::Inaccessible => format!(
            "{subject} is checked out in {paths}, which is missing or inaccessible; restore it or prune it with 'git worktree prune' before merging"
        ),
    };
    PreflightFailure {
        kind: PreflightFailureKind::TargetUnavailable,
        error: anyhow::anyhow!(message),
        detail: Some(Box::new(MergePreflightDetail::TargetUnavailable(
            MergeTargetLocation {
                problem,
                target_branch: target.to_owned(),
                target_source: source,
                parent_branch: parent_branch.map(str::to_owned),
                primary_worktree: BytePath::path(&primary),
                primary_branch,
                topic_worktree: BytePath::path(&repository.current().path),
                target_worktrees: owners
                    .iter()
                    .map(|owner| BytePath::path(&owner.path))
                    .collect(),
            },
        ))),
    }
}

fn primary_branch(repository: &Repository) -> Result<String> {
    let primary = repository
        .primary
        .as_ref()
        .context("repository has no primary worktree")?;
    repository
        .worktrees
        .iter()
        .find(|worktree| worktree.path == *primary)
        .and_then(|worktree| match &worktree.kind {
            WorktreeKind::Branch(branch) => Some(branch.clone()),
            _ => None,
        })
        .context("the primary worktree is not on a named branch")
}

fn lifecycle_key(identity: &Path) -> String {
    let mut digest = Sha256::new();
    digest.update(identity.as_os_str().as_bytes());
    hash::encode_hex(&digest.finalize())
}

fn journal_path(common_dir: &Path, identity: &Path) -> PathBuf {
    common_dir
        .join("pando-state/lifecycle")
        .join(format!("{}.json", lifecycle_key(identity)))
}

fn merge_lease(common_dir: &Path, identity: &Path) -> PreflightResult<MergeLease> {
    let path = common_dir
        .join("pando-state/merge-leases")
        .join(format!("{}.lock", lifecycle_key(identity)));
    let parent = path
        .parent()
        .expect("a lifecycle lease always has a parent directory");
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create merge lease directory {}",
            parent.display()
        )
    })?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open lifecycle lease {}", path.display()))?;
    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(MergeLease { file }),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(preflight(
            PreflightFailureKind::LeaseBusy,
            "another merge invocation is already executing this topic lifecycle; retry after it finishes",
        )),
        Err(error) => Err(anyhow::Error::new(error)
            .context(format!(
                "failed to acquire lifecycle lease {}",
                path.display()
            ))
            .into()),
    }
}

fn decode_journal(bytes: &[u8]) -> Result<MergeJournal> {
    let version: JournalVersion = serde_json::from_slice(bytes)
        .context("lifecycle journal must contain only a supported numeric version before its body is decoded")?;
    match version.version {
        1 => {
            let dto: MergeJournalV1 = serde_json::from_slice(bytes)?;
            if dto.version != 1 {
                bail!("lifecycle journal version changed during decoding")
            }
            let squash = if dto.squashed {
                dto.validated_source
                    .clone()
                    .map_or(SquashStateV2::LegacyCompleted, |resulting_commit| {
                        SquashStateV2::Completed { resulting_commit }
                    })
            } else if dto.no_squash {
                SquashStateV2::Skipped {
                    reason: SquashSkipReasonV2::Disabled,
                }
            } else {
                SquashStateV2::NotStarted
            };
            Ok(MergeJournal {
                topic_path: dto.topic_path,
                topic_identity: dto.topic_identity,
                source_branch: dto.source_branch,
                target_branch: dto.target_branch,
                into: None,
                target_source: None,
                rebase_upstream: None,
                pre_rebase_source_tip: None,
                restack: None,
                no_rebase: dto.no_rebase,
                no_remove: dto.no_remove,
                no_squash: dto.no_squash,
                yolo_stage_all: dto.yolo_stage_all,
                squash,
                cleanup_pending: dto.cleanup_pending,
                validated_source: dto.validated_source,
                validated_target: dto.validated_target,
            })
        }
        2 => {
            let dto: MergeJournalV2 = serde_json::from_slice(bytes)?;
            if dto.version != 2 {
                bail!("lifecycle journal version changed during decoding")
            }
            if let SquashStateV2::Prepared { checkpoint } = &dto.squashed {
                decode_bytes(&checkpoint.message_bytes)?;
                decode_path(checkpoint.topic_worktree.clone())?;
            }
            Ok(MergeJournal {
                topic_path: decode_path(dto.topic_path)?,
                topic_identity: decode_path(dto.topic_identity)?,
                source_branch: dto.source_branch,
                target_branch: dto.target_branch,
                into: None,
                target_source: None,
                rebase_upstream: None,
                pre_rebase_source_tip: None,
                restack: None,
                no_rebase: dto.no_rebase,
                no_remove: dto.no_remove,
                no_squash: dto.no_squash,
                yolo_stage_all: dto.yolo_stage_all,
                squash: dto.squashed,
                cleanup_pending: dto.cleanup_pending,
                validated_source: dto.validated_source,
                validated_target: dto.validated_target,
            })
        }
        3 => {
            let dto: MergeJournalV3 = serde_json::from_slice(bytes)?;
            if let SquashStateV2::Prepared { checkpoint } = &dto.squashed {
                decode_bytes(&checkpoint.message_bytes)?;
                decode_path(checkpoint.topic_worktree.clone())?;
            }
            Ok(MergeJournal {
                topic_path: decode_path(dto.topic_path)?,
                topic_identity: decode_path(dto.topic_identity)?,
                source_branch: dto.source_branch,
                target_branch: dto.target_branch,
                into: dto.into,
                target_source: dto.target_source,
                rebase_upstream: dto.rebase_upstream,
                pre_rebase_source_tip: dto.pre_rebase_source_tip,
                restack: dto.restack,
                no_rebase: dto.no_rebase,
                no_remove: dto.no_remove,
                no_squash: dto.no_squash,
                yolo_stage_all: dto.yolo_stage_all,
                squash: dto.squashed,
                cleanup_pending: dto.cleanup_pending,
                validated_source: dto.validated_source,
                validated_target: dto.validated_target,
            })
        }
        version => bail!("unsupported lifecycle journal version {version}"),
    }
}

fn encode_path(path: &Path) -> EncodedPath {
    EncodedPath {
        encoding: ByteEncoding::Base64,
        value: BASE64.encode(path.as_os_str().as_bytes()),
        display: path.display().to_string(),
    }
}

fn decode_bytes(encoded: &EncodedBytes) -> Result<Vec<u8>> {
    let bytes = BASE64
        .decode(&encoded.value)
        .context("invalid base64 byte payload")?;
    if BASE64.encode(&bytes) != encoded.value {
        bail!("byte payload is not canonical base64")
    }
    Ok(bytes)
}

fn decode_path(path: EncodedPath) -> Result<PathBuf> {
    let bytes = decode_bytes(&EncodedBytes {
        encoding: path.encoding,
        value: path.value,
    })?;
    Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

fn squash_checkpoint_v2(checkpoint: &squash::PreparedCheckpoint) -> SquashCheckpointV2 {
    SquashCheckpointV2 {
        topic_commit: checkpoint.expected_topic_commit().to_owned(),
        target_commit: checkpoint.expected_target_commit().to_owned(),
        expected_tree: checkpoint.expected_result_tree().to_owned(),
        message_bytes: EncodedBytes {
            encoding: ByteEncoding::Base64,
            value: BASE64.encode(checkpoint.message().as_bytes()),
        },
        topic_branch: checkpoint.topic_branch().to_owned(),
        target_branch: checkpoint.target_branch().to_owned(),
        topic_worktree: encode_path(checkpoint.topic_worktree()),
        commit_count: checkpoint.commit_count(),
        include_staged: checkpoint.include_staged(),
    }
}

fn squash_checkpoint(checkpoint: &SquashCheckpointV2) -> Result<squash::PreparedCheckpoint> {
    Ok(squash::PreparedCheckpoint::from_persisted(
        decode_path(checkpoint.topic_worktree.clone())?,
        checkpoint.topic_branch.clone(),
        checkpoint.target_branch.clone(),
        checkpoint.topic_commit.clone(),
        checkpoint.target_commit.clone(),
        checkpoint.expected_tree.clone(),
        checkpoint.commit_count,
        checkpoint.include_staged,
        String::from_utf8(decode_bytes(&checkpoint.message_bytes)?)
            .context("prepared squash message is not valid UTF-8")?,
    ))
}

fn journal_v2(state: &MergeJournal) -> Result<MergeJournalV2> {
    if matches!(state.squash, SquashStateV2::LegacyCompleted) {
        bail!("cannot serialize an unbound version 1 completed squash")
    }
    Ok(MergeJournalV2 {
        version: 2,
        topic_path: encode_path(&state.topic_path),
        topic_identity: encode_path(&state.topic_identity),
        source_branch: state.source_branch.clone(),
        target_branch: state.target_branch.clone(),
        no_rebase: state.no_rebase,
        no_remove: state.no_remove,
        no_squash: state.no_squash,
        yolo_stage_all: state.yolo_stage_all,
        squashed: state.squash.clone(),
        cleanup_pending: state.cleanup_pending,
        validated_source: state.validated_source.clone(),
        validated_target: state.validated_target.clone(),
    })
}

fn bind_legacy_completed(mut state: MergeJournal) -> Result<MergeJournal> {
    if matches!(state.squash, SquashStateV2::LegacyCompleted) {
        let resulting_commit = HistoryObservation::new(&state.topic_path)
            .head_commit()
            .with_context(|| {
                format!(
                    "failed to bind version 1 completed squash to HEAD at {}",
                    state.topic_path.display()
                )
            })?;
        state.squash = SquashStateV2::Completed { resulting_commit };
    }
    Ok(state)
}

fn read_journal(common_dir: &Path, identity: &Path) -> Result<Option<MergeJournal>> {
    let path = journal_path(common_dir, identity);
    match fs::read(&path) {
        Ok(bytes) => decode_journal(&bytes)
            .and_then(bind_legacy_completed)
            .map(Some)
            .with_context(|| format!("failed to parse lifecycle journal {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error)
            .with_context(|| format!("failed to read lifecycle journal {}", path.display())),
    }
}
fn write_journal(common_dir: &Path, state: &MergeJournal) -> Result<()> {
    let path = journal_path(common_dir, &state.topic_identity);
    let v2 = journal_v2(state)?;
    let dto = MergeJournalV3 {
        version: 3,
        topic_path: v2.topic_path,
        topic_identity: v2.topic_identity,
        source_branch: v2.source_branch,
        target_branch: v2.target_branch,
        into: state.into.clone(),
        target_source: state.target_source,
        rebase_upstream: state.rebase_upstream.clone(),
        pre_rebase_source_tip: state.pre_rebase_source_tip.clone(),
        restack: state.restack.clone(),
        no_rebase: v2.no_rebase,
        no_remove: v2.no_remove,
        no_squash: v2.no_squash,
        yolo_stage_all: v2.yolo_stage_all,
        squashed: v2.squashed,
        cleanup_pending: v2.cleanup_pending,
        validated_source: v2.validated_source,
        validated_target: v2.validated_target,
    };
    trust::write_atomic(&path, &serde_json::to_vec_pretty(&dto)?)
        .with_context(|| format!("failed to write lifecycle journal {}", path.display()))
}
fn remove_journal(common_dir: &Path, identity: &Path) -> Result<()> {
    let path = journal_path(common_dir, identity);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to remove lifecycle journal {}", path.display())),
    }
}
fn write_destination(destination: &Path) -> Result<()> {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(destination.as_os_str().as_bytes())
        .context("failed to write primary-worktree destination")?;
    stdout
        .write_all(b"\n")
        .context("failed to terminate primary-worktree destination")?;
    Ok(())
}

#[cfg(test)]
mod journal_tests {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    use super::*;

    const V1: &str = r#"{"version":1,"topic_path":"/tmp/topic","topic_identity":"/tmp/id","source_branch":"topic","target_branch":"main","no_rebase":false,"no_remove":false,"no_squash":false,"yolo_stage_all":false,"squashed":false,"cleanup_pending":false,"validated_source":null,"validated_target":null}"#;
    const V2: &str = r#"{"version":2,"topic_path":{"encoding":"base64","value":"L3RtcC90b3BpYw==","display":"/tmp/topic"},"topic_identity":{"encoding":"base64","value":"L3RtcC9pZA==","display":"/tmp/id"},"source_branch":"topic","target_branch":"main","no_rebase":false,"no_remove":false,"no_squash":false,"yolo_stage_all":false,"squashed":{"state":"not_started"},"cleanup_pending":false,"validated_source":null,"validated_target":null}"#;

    #[test]
    #[allow(clippy::too_many_lines)] // Exact protocol compatibility matrix stays visible in one test.
    fn execution_failure_table_preserves_all_stable_classifications() {
        let expected = [
            (
                MergePhase::Planned,
                MergeExecutionFailureKind::StalePlan,
                "merge.stale_plan",
            ),
            (
                MergePhase::Planned,
                MergeExecutionFailureKind::Journal,
                "merge.journal_failed",
            ),
            (
                MergePhase::Rebase,
                MergeExecutionFailureKind::Rebase,
                "merge.rebase_conflict",
            ),
            (
                MergePhase::Rebase,
                MergeExecutionFailureKind::StalePlan,
                "merge.stale_plan",
            ),
            (
                MergePhase::Squash,
                MergeExecutionFailureKind::Journal,
                "merge.journal_failed",
            ),
            (
                MergePhase::Squash,
                MergeExecutionFailureKind::Squash,
                "merge.execution_failed",
            ),
            (
                MergePhase::Squash,
                MergeExecutionFailureKind::StalePlan,
                "merge.stale_plan",
            ),
            (
                MergePhase::Validation,
                MergeExecutionFailureKind::Journal,
                "merge.journal_failed",
            ),
            (
                MergePhase::Validation,
                MergeExecutionFailureKind::StalePlan,
                "merge.stale_plan",
            ),
            (
                MergePhase::Validation,
                MergeExecutionFailureKind::Validation,
                "merge.validation_failed",
            ),
            (
                MergePhase::Integration,
                MergeExecutionFailureKind::Busy,
                "merge.busy",
            ),
            (
                MergePhase::Integration,
                MergeExecutionFailureKind::Integration,
                "merge.execution_failed",
            ),
            (
                MergePhase::Integration,
                MergeExecutionFailureKind::Journal,
                "merge.journal_failed",
            ),
            (
                MergePhase::Integration,
                MergeExecutionFailureKind::StalePlan,
                "merge.stale_plan",
            ),
            (
                MergePhase::Cleanup,
                MergeExecutionFailureKind::StalePlan,
                "merge.stale_plan",
            ),
            (
                MergePhase::Cleanup,
                MergeExecutionFailureKind::Cleanup,
                "merge.cleanup_failed",
            ),
            (
                MergePhase::Cleanup,
                MergeExecutionFailureKind::Removal,
                "merge.remove_failed",
            ),
            (
                MergePhase::Cleanup,
                MergeExecutionFailureKind::JournalCleanup,
                "merge.journal_failed",
            ),
            (
                MergePhase::Complete,
                MergeExecutionFailureKind::JournalCleanup,
                "merge.journal_failed",
            ),
        ];

        assert_eq!(MERGE_FAILURE_RULES.len(), expected.len());
        for (phase, kind, code) in expected {
            let fresh = classify_execution_failure(phase, kind, "reported failure");
            let resumed = classify_execution_failure(phase, kind, "reported failure");
            assert_eq!(fresh, resumed);
            assert_eq!(fresh.code, code);
            assert_eq!(fresh.message, "reported failure");
            assert_eq!(fresh.recovery, MergeFailureRecovery::RetryPinnedLifecycle);
        }
    }

    #[test]
    fn merge_action_result_is_independent_from_observation_delivery() {
        let mut captured = journaled_merge::Observations::captured();
        let captured_result =
            observe_merge_action(&mut captured, "starting", "completed", "failed", || {
                Ok::<_, anyhow::Error>(17)
            })
            .unwrap();
        let captured_events = captured.finish();

        let mut human = journaled_merge::Observations::human();
        let human_result =
            observe_merge_action(&mut human, "starting", "completed", "failed", || {
                Ok::<_, anyhow::Error>(17)
            })
            .unwrap();
        let human_events = human.finish();

        assert_eq!(human_result, captured_result);
        assert_eq!(human_events, captured_events);
    }

    #[test]
    fn decodes_exact_v1_and_v2_fixtures() {
        let v1 = decode_journal(V1.as_bytes()).unwrap();
        let v2 = decode_journal(V2.as_bytes()).unwrap();
        assert_eq!(v1.topic_path, Path::new("/tmp/topic"));
        assert_eq!(v2.topic_identity, Path::new("/tmp/id"));
    }

    #[test]
    fn version_three_round_trips_pinned_restack_and_accepts_older_shape() {
        let mut state = decode_journal(V2.as_bytes()).unwrap();
        assert!(state.into.is_none());
        assert!(state.target_source.is_none());
        assert!(state.rebase_upstream.is_none());
        assert!(state.pre_rebase_source_tip.is_none());
        assert!(state.restack.is_none());
        state.into = Some("integration".into());
        state.target_source = Some(MergeTargetSource::Argument);
        state.rebase_upstream = Some("parent-tip".into());
        state.pre_rebase_source_tip = Some("topic-tip".into());
        state.restack = Some(RestackCheckpoint {
            target_commit: "target-tip".into(),
            id: "attempt-1".into(),
            source_reflog_stamp: Some("stamp".into()),
        });
        let directory = tempfile::tempdir().unwrap();
        write_journal(directory.path(), &state).unwrap();
        let bytes = fs::read(journal_path(directory.path(), &state.topic_identity)).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["version"], 3);
        let decoded = decode_journal(&bytes).unwrap();
        assert_eq!(decoded.into.as_deref(), Some("integration"));
        assert_eq!(decoded.target_source, Some(MergeTargetSource::Argument));
        assert_eq!(decoded.rebase_upstream.as_deref(), Some("parent-tip"));
        assert_eq!(decoded.pre_rebase_source_tip.as_deref(), Some("topic-tip"));
        let checkpoint = decoded.restack.unwrap();
        assert_eq!(checkpoint.target_commit, "target-tip");
        assert_eq!(checkpoint.id, "attempt-1");
        assert_eq!(checkpoint.source_reflog_stamp.as_deref(), Some("stamp"));
        let mut older = value.clone();
        older.as_object_mut().unwrap().remove("restack");
        assert!(
            decode_journal(&serde_json::to_vec(&older).unwrap())
                .unwrap()
                .restack
                .is_none()
        );
        let mut unknown_nested = value.clone();
        unknown_nested["restack"]["unexpected"] = serde_json::json!(true);
        assert!(decode_journal(&serde_json::to_vec(&unknown_nested).unwrap()).is_err());
        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove("into");
        assert!(decode_journal(&serde_json::to_vec(&missing).unwrap()).is_err());
        let mut unknown = value;
        unknown["unexpected"] = serde_json::json!(true);
        assert!(decode_journal(&serde_json::to_vec(&unknown).unwrap()).is_err());
    }

    #[test]
    fn new_write_has_exact_v2_fixture() {
        let state = decode_journal(V1.as_bytes()).unwrap();
        assert_eq!(
            serde_json::to_string(&journal_v2(&state).unwrap()).unwrap(),
            V2
        );
    }

    #[test]
    fn all_squash_states_survive_decode_and_reencode_exactly() {
        let shapes = [
            r#"{"state":"not_started"}"#,
            r#"{"state":"skipped","reason":"single_commit"}"#,
            r#"{"state":"prepared","checkpoint":{"topic_commit":"aaaa","target_commit":"bbbb","expected_tree":"cccc","message_bytes":{"encoding":"base64","value":"/wA="},"topic_branch":"topic","target_branch":"main","topic_worktree":{"encoding":"base64","value":"L3RtcC90b3BpYy3+","display":"informational path"},"commit_count":2,"include_staged":false}}"#,
            r#"{"state":"completed","resulting_commit":"deadbeef"}"#,
        ];

        for shape in shapes {
            let encoded = V2.replace(r#"{"state":"not_started"}"#, shape);
            let state = decode_journal(encoded.as_bytes()).unwrap();
            assert_eq!(
                serde_json::to_string(&journal_v2(&state).unwrap().squashed).unwrap(),
                shape
            );
        }
    }

    #[test]
    fn prepared_message_and_path_bytes_round_trip_exactly() {
        let shape = r#"{"state":"prepared","checkpoint":{"topic_commit":"aaaa","target_commit":"bbbb","expected_tree":"cccc","message_bytes":{"encoding":"base64","value":"/wA="},"topic_branch":"topic","target_branch":"main","topic_worktree":{"encoding":"base64","value":"L3RtcC90b3BpYy3+","display":"not derived from bytes"},"commit_count":2,"include_staged":false}}"#;
        let encoded = V2.replace(r#"{"state":"not_started"}"#, shape);
        let state = decode_journal(encoded.as_bytes()).unwrap();
        let SquashStateV2::Prepared { checkpoint } = &state.squash else {
            panic!("expected prepared squash state");
        };
        assert_eq!(decode_bytes(&checkpoint.message_bytes).unwrap(), b"\xff\0");
        assert_eq!(
            decode_path(checkpoint.topic_worktree.clone())
                .unwrap()
                .as_os_str()
                .as_bytes(),
            b"/tmp/topic-\xfe"
        );
        assert_eq!(
            serde_json::to_string(&journal_v2(&state).unwrap().squashed).unwrap(),
            shape
        );
    }

    #[test]
    fn skipped_reasons_survive_safe_writes() {
        for reason in ["disabled", "single_commit"] {
            let shape = format!(r#"{{"state":"skipped","reason":"{reason}"}}"#);
            let encoded = V2.replace(r#"{"state":"not_started"}"#, &shape);
            let state = decode_journal(encoded.as_bytes()).unwrap();
            assert_eq!(
                serde_json::to_string(&journal_v2(&state).unwrap().squashed).unwrap(),
                shape
            );
        }
    }

    #[test]
    fn new_journals_persist_policy_and_single_commit_skips() {
        let skipped = squash::Assessment::Skipped {
            reason: squash::SkipReason::SingleCommit,
            commit_count: 1,
        };
        assert_eq!(
            initial_squash_state(true, &skipped),
            SquashStateV2::Skipped {
                reason: SquashSkipReasonV2::Disabled
            }
        );
        assert_eq!(
            initial_squash_state(false, &skipped),
            SquashStateV2::Skipped {
                reason: SquashSkipReasonV2::SingleCommit
            }
        );
        assert_eq!(
            initial_squash_state(
                false,
                &squash::Assessment::Skipped {
                    reason: squash::SkipReason::Disabled,
                    commit_count: 0,
                },
            ),
            SquashStateV2::NotStarted
        );
    }

    #[test]
    fn version_one_reader_rejects_version_two_shape() {
        assert!(serde_json::from_str::<MergeJournalV1>(V2).is_err());
    }

    #[test]
    fn refuses_unknown_versions_fields_states_and_noncanonical_bytes() {
        assert!(decode_journal(V2.replace("\"version\":2", "\"version\":3").as_bytes()).is_err());
        assert!(
            decode_journal(
                V2.replace("\"state\":\"not_started\"", "\"state\":\"future\"")
                    .as_bytes()
            )
            .is_err()
        );
        assert!(
            decode_journal(
                V2.replace(
                    "\"display\":\"/tmp/topic\"",
                    "\"display\":\"/tmp/topic\",\"extra\":true"
                )
                .as_bytes()
            )
            .is_err()
        );
        assert!(
            decode_journal(V2.replace("L3RtcC90b3BpYw==", "L3RtcC90b3BpYw").as_bytes()).is_err()
        );
    }

    #[test]
    fn v2_path_bytes_round_trip_without_using_display() {
        let path = PathBuf::from(OsString::from_vec(b"/tmp/topic-\xff".to_vec()));
        let mut encoded = encode_path(&path);
        encoded.display = "informational only".into();
        assert_eq!(decode_path(encoded).unwrap(), path);
    }

    #[test]
    fn prepared_checkpoint_requires_exact_canonical_bytes() {
        let prepared = V2.replace(
            r#"{"state":"not_started"}"#,
            r#"{"state":"prepared","checkpoint":{"topic_commit":"aaaa","target_commit":"bbbb","expected_tree":"cccc","message_bytes":{"encoding":"base64","value":"/w=="},"topic_branch":"topic","target_branch":"main","topic_worktree":{"encoding":"base64","value":"L3RtcC90b3BpYw==","display":"topic"},"commit_count":2,"include_staged":false}}"#,
        );
        let journal = decode_journal(prepared.as_bytes()).unwrap();
        assert!(journal.squash.prepared());
        assert!(decode_journal(prepared.replace("/w==", "/w").as_bytes()).is_err());
        assert!(
            decode_journal(
                prepared
                    .replace(
                        "\"topic_commit\":\"aaaa\"",
                        "\"topic_commit\":\"aaaa\",\"extra\":true"
                    )
                    .as_bytes()
            )
            .is_err()
        );
    }

    #[test]
    fn reading_v1_does_not_rewrite_it_until_a_safe_write() {
        let directory = tempfile::tempdir().unwrap();
        let identity = Path::new("/tmp/id");
        let path = journal_path(directory.path(), identity);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, V1).unwrap();
        let state = read_journal(directory.path(), identity).unwrap().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), V1);
        write_journal(directory.path(), &state).unwrap();
        assert_eq!(
            serde_json::from_slice::<JournalVersion>(&fs::read(path).unwrap())
                .unwrap()
                .version,
            3
        );
    }

    #[test]
    fn unvalidated_v1_completed_squash_binds_topic_head_before_safe_write() {
        let directory = tempfile::tempdir().unwrap();
        let topic = directory.path().join("topic");
        fs::create_dir(&topic).unwrap();
        git::initialize_test_repository_with_commit(&topic).unwrap();
        let head = HistoryObservation::new(&topic).head_commit().unwrap();

        let identity = directory.path().join("topic-id");
        let path = journal_path(directory.path(), &identity);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut fixture = serde_json::from_str::<serde_json::Value>(V1).unwrap();
        fixture["topic_path"] = serde_json::Value::String(topic.display().to_string());
        fixture["topic_identity"] = serde_json::Value::String(identity.display().to_string());
        fixture["squashed"] = serde_json::Value::Bool(true);
        let original = serde_json::to_vec(&fixture).unwrap();
        fs::write(&path, &original).unwrap();

        let decoded = decode_journal(&original).unwrap();
        assert_eq!(decoded.squash, SquashStateV2::LegacyCompleted);
        assert!(journal_v2(&decoded).is_err());

        let state = read_journal(directory.path(), &identity).unwrap().unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(state.squash.completed());
        assert!(!state.squash.not_started());
        assert_eq!(
            state.squash,
            SquashStateV2::Completed {
                resulting_commit: head.clone()
            }
        );

        write_journal(directory.path(), &state).unwrap();
        let written: MergeJournalV3 = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(written.version, 3);
        assert_eq!(
            written.squashed,
            SquashStateV2::Completed {
                resulting_commit: head
            }
        );
    }
}
