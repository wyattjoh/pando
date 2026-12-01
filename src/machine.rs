//! Versioned JSON request routing and typed outcome adaptation.
//!
//! Command modules own planning, execution, effects, diagnostics, recovery, and
//! stable catalogs. This module only parses and routes requests, adapts typed
//! outcomes, writes responses, and selects the process status.

use crate::{
    git::{Repository, RepositoryObservation},
    install, pr,
    protocol::{self, EmptyInput},
    read_only::{self, GetProperty, GetRequest},
    trust,
    worktree_plan::{
        CreateInput, Intent, OperationContext, OperationInput, OperationResult, SwitchInput,
    },
};
use anyhow::{Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, ffi::OsString};

/// Resolves the exact structured command leaf named by a CLI argument vector.
#[must_use]
pub fn command_id(args: &[OsString]) -> Option<String> {
    let words: Vec<_> = args.iter().filter_map(|arg| arg.to_str()).collect();
    if let Some(index) = words.iter().position(|word| *word == "pr") {
        if words.get(index + 1) == Some(&"create") {
            return Some("pr.create".into());
        }
    }
    if let Some(index) = words.iter().position(|word| *word == "trust") {
        if let Some(leaf) = words.get(index + 1) {
            return Some(format!("trust.{}", leaf.replace('-', "_")));
        }
    }
    for command in [
        "list", "switch", "create", "get", "remove", "merge", "commit", "install",
    ] {
        if words.contains(&command) {
            return Some(command.into());
        }
    }
    None
}

fn checked_request<I>(
    request: protocol::Request<I>,
) -> std::result::Result<(Option<String>, I), String> {
    if request.schema_version != protocol::SCHEMA_VERSION {
        return Err(format!(
            "unsupported schema version {}",
            request.schema_version
        ));
    }
    Ok((request.request_id, request.input))
}

fn resolve_request(
    intent: Intent,
    request_mode: bool,
    branch: Option<String>,
) -> std::result::Result<(Option<String>, OperationInput), String> {
    if !request_mode {
        return Ok((
            None,
            OperationInput {
                branch,
                remote: None,
                from: None,
                fetch: false,
                dry_run: false,
                description: None,
            },
        ));
    }
    if branch.is_some() {
        return Err("command arguments are forbidden with --input-output json".into());
    }
    match intent {
        Intent::Switch => {
            let (id, input) = checked_request(protocol::read_request::<SwitchInput>()?)?;
            Ok((id, input.into()))
        }
        Intent::Create => {
            let (id, input) = checked_request(protocol::read_request::<CreateInput>()?)?;
            Ok((id, input.into()))
        }
    }
}

/// Runs the non-interactive switch interface.
///
/// # Errors
/// Returns an error only when response output fails or an underlying Git operation cannot be represented locally.
pub fn switch(
    request_mode: bool,
    branch: Option<String>,
    from: Option<String>,
    fetch: bool,
    dry_run: bool,
) -> Result<()> {
    resolve(Intent::Switch, request_mode, branch, from, fetch, dry_run)
}

/// Runs the non-interactive create interface.
///
/// Unlike [`switch`], this is the one machine entry point permitted to create a genuinely
/// new branch without a human confirmation.
///
/// # Errors
/// Returns an error only when response output fails or an underlying Git operation cannot be represented locally.
pub fn create(
    request_mode: bool,
    branch: Option<String>,
    from: Option<String>,
    fetch: bool,
    dry_run: bool,
) -> Result<()> {
    resolve(Intent::Create, request_mode, branch, from, fetch, dry_run)
}

fn resolve(
    intent: Intent,
    request_mode: bool,
    branch: Option<String>,
    from: Option<String>,
    fetch: bool,
    dry_run: bool,
) -> Result<()> {
    let command = intent.id();
    if request_mode && (dry_run || fetch || from.is_some()) {
        return emit_err(
            command,
            None,
            "json.invalid_request",
            "command options are forbidden with --input-output json",
        );
    }
    let (id, mut input) = match resolve_request(intent, request_mode, branch) {
        Ok(value) => value,
        Err(error) => return emit_err(command, None, "json.invalid_request", error),
    };
    if !request_mode {
        input.dry_run = dry_run;
        input.fetch = fetch;
        input.from = from;
    }
    let prepared = crate::worktree_plan::prepare(
        intent,
        &input,
        intent == Intent::Create,
        None,
        None,
        crate::worktree_plan::Delivery::Captured,
    );
    let outcome = crate::worktree_plan::finish_noninteractive(prepared);
    let failed = outcome.result.is_err();
    emit(
        protocol::adapt(
            command,
            id,
            outcome.result,
            outcome.context,
            outcome.effects,
            outcome.diagnostics,
            outcome.recovery,
        )?,
        failed,
    )
}

#[derive(Debug, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
struct DryRunInput {
    #[serde(default)]
    dry_run: bool,
}

fn repository() -> Result<Repository> {
    let cwd = env::current_dir().context("failed to read current directory")?;
    RepositoryObservation::new(&cwd).repository()
}

fn read_list_request(request_mode: bool) -> Result<Option<String>> {
    if !request_mode {
        return Ok(None);
    }
    match protocol::read_optional_request::<read_only::ListRequest>() {
        Ok(request) if request.schema_version == protocol::SCHEMA_VERSION => Ok(request.request_id),
        Ok(request) => {
            emit_err(
                "list",
                request.request_id,
                "json.unsupported_schema_version",
                "unsupported schema version",
            )?;
            unreachable!()
        }
        Err(error) => {
            emit_err("list", None, "json.invalid_request", error)?;
            unreachable!()
        }
    }
}

/// Emits the structured worktree list.
///
/// # Errors
/// Returns an error when stdout cannot be written.
pub fn list(request_mode: bool) -> Result<()> {
    let id = read_list_request(request_mode)?;
    match read_only::list_worktrees() {
        Ok(outcome) => emit(
            protocol::adapt(
                "list",
                id,
                Ok::<_, read_only::QueryFailure>(outcome.result),
                read_only::QueryContext::default(),
                vec![],
                outcome.diagnostics,
                Vec::<protocol::RecoveryAction<EmptyInput>>::new(),
            )?,
            false,
        ),
        Err(failure) => emit(
            protocol::adapt(
                "list",
                id,
                Err::<read_only::ListResult, _>(failure),
                read_only::QueryContext::default(),
                vec![],
                vec![],
                Vec::<protocol::RecoveryAction<EmptyInput>>::new(),
            )?,
            true,
        ),
    }
}

/// Emits the structured branch list, in `for-each-ref` order.
///
/// # Errors
/// Returns an error when stdout cannot be written.
pub fn list_branches(request_mode: bool) -> Result<()> {
    let id = read_list_request(request_mode)?;
    match read_only::list_branches() {
        Ok(outcome) => emit(
            protocol::adapt(
                "list",
                id,
                Ok::<_, read_only::QueryFailure>(outcome.result),
                read_only::QueryContext::default(),
                vec![],
                outcome.diagnostics,
                Vec::<protocol::RecoveryAction<EmptyInput>>::new(),
            )?,
            false,
        ),
        Err(failure) => emit(
            protocol::adapt(
                "list",
                id,
                Err::<read_only::BranchListResult, _>(failure),
                read_only::QueryContext::default(),
                vec![],
                vec![],
                Vec::<protocol::RecoveryAction<EmptyInput>>::new(),
            )?,
            true,
        ),
    }
}

/// Emits one naturally typed current-worktree property.
///
/// # Errors
/// Returns an error when stdout cannot be written or a path cannot be resolved.
pub fn get(request_mode: bool, argv: Option<&str>) -> Result<()> {
    let (id, property) = if request_mode {
        if argv.is_some() {
            return emit_err(
                "get",
                None,
                "json.invalid_request",
                "command arguments are forbidden with --input-output json",
            );
        }
        match protocol::read_request::<GetRequest>() {
            Ok(request) if request.schema_version == protocol::SCHEMA_VERSION => {
                (request.request_id, request.input.property)
            }
            Ok(request) => {
                return emit_err(
                    "get",
                    request.request_id,
                    "json.unsupported_schema_version",
                    "unsupported schema version",
                );
            }
            Err(error) => return emit_err("get", None, "json.invalid_request", error),
        }
    } else {
        (
            None,
            match argv.unwrap_or("") {
                "branch" => GetProperty::Branch,
                "slug" => GetProperty::Slug,
                "port" => GetProperty::Port,
                "worktree-path" => GetProperty::WorktreePath,
                "primary-worktree-path" => GetProperty::PrimaryWorktreePath,
                "worktree-root" => GetProperty::WorktreeRoot,
                _ => return emit_err("get", None, "get.invalid_property", "invalid property"),
            },
        )
    };
    let result = read_only::get(property);
    let failed = result.is_err();
    emit(
        protocol::adapt(
            "get",
            id,
            result,
            read_only::QueryContext::default(),
            vec![],
            vec![],
            Vec::<protocol::RecoveryAction<EmptyInput>>::new(),
        )?,
        failed,
    )
}

/// Emits trust status, reset, or approval-preview outcomes.
///
/// # Errors
/// Returns an error when configuration or trust storage cannot be inspected or stdout cannot be written.
#[allow(clippy::too_many_lines)]
pub fn trust(command: &str, request_mode: bool, dry_run_flag: bool) -> Result<()> {
    let input = if request_mode {
        if dry_run_flag {
            return emit_err(
                command,
                None,
                "json.invalid_request",
                "command options are forbidden with --input-output json",
            );
        }
        if trust::Command::from_id(command).is_some_and(|leaf| {
            matches!(
                leaf,
                trust::Command::HooksStatus
                    | trust::Command::CommitStatus
                    | trust::Command::PrStatus
                    | trust::Command::MergeStatus
            )
        }) {
            match protocol::read_optional_request::<EmptyInput>() {
                Ok(r) if r.schema_version == 1 => (r.request_id, false),
                Ok(r) => {
                    return emit_err(
                        command,
                        r.request_id,
                        "json.unsupported_schema_version",
                        "unsupported schema version",
                    );
                }
                Err(e) => return emit_err(command, None, "json.invalid_request", e),
            }
        } else {
            match protocol::read_request::<DryRunInput>() {
                Ok(r) if r.schema_version == 1 => (r.request_id, r.input.dry_run),
                Ok(r) => {
                    return emit_err(
                        command,
                        r.request_id,
                        "json.unsupported_schema_version",
                        "unsupported schema version",
                    );
                }
                Err(e) => return emit_err(command, None, "json.invalid_request", e),
            }
        }
    } else {
        (None, dry_run_flag)
    };
    let (id, dry) = input;
    let repo = match repository() {
        Ok(v) => v,
        Err(e) => return emit_err(command, id, "repository.invalid", format!("{e:#}")),
    };
    let Some(leaf) = trust::Command::from_id(command).filter(|leaf| leaf.supports_structured())
    else {
        // PR trust leaves intentionally retain their published version 1 refusal.
        return emit_err(
            command,
            id,
            "trust.json_unsupported",
            format!("{command} does not support structured output; run it interactively"),
        );
    };
    let outcome = match trust::execute(&repo, leaf, dry) {
        Ok(outcome) => outcome,
        Err(error) if trust::is_store_busy(&error) => {
            return emit_err(command, id, "trust.busy", error.to_string());
        }
        Err(error) => return Err(error),
    };
    let failed = outcome.result.is_err();
    let response = protocol::adapt(
        leaf.id(),
        id,
        outcome.result,
        outcome.context,
        outcome.effects,
        Vec::new(),
        outcome.recovery,
    )?;
    emit(response, failed)
}

/// Plans or executes structured worktree removal.
///
/// # Errors
/// Returns an error when repository state cannot be inspected, mutation fails, or stdout cannot be written.
pub fn remove(request_mode: bool, branches: Vec<String>, force: bool, dry_run: bool) -> Result<()> {
    let (id, input) = if request_mode {
        if !branches.is_empty() || dry_run {
            return emit_err(
                "remove",
                None,
                "json.invalid_request",
                "command options are forbidden with --input-output json",
            );
        }
        match protocol::read_request::<crate::lifecycle::RemovalInput>() {
            Ok(request) if request.schema_version == 1 => (request.request_id, request.input),
            Ok(request) => {
                return emit_err(
                    "remove",
                    request.request_id,
                    "json.unsupported_schema_version",
                    "unsupported schema version",
                );
            }
            Err(error) => return emit_err("remove", None, "json.invalid_request", error),
        }
    } else {
        (None, crate::lifecycle::RemovalInput { branches, dry_run })
    };

    let outcome = match crate::lifecycle::execute_removal_request(&input, force) {
        Ok(outcome) => outcome,
        Err(error) => {
            return emit_err(
                "remove",
                id,
                crate::lifecycle::removal_preflight_code(error.kind),
                error.to_string(),
            );
        }
    };
    let failed = outcome.result.is_err();
    let response = protocol::adapt(
        "remove",
        id,
        outcome.result,
        outcome.context,
        outcome.effects,
        outcome.diagnostics,
        outcome.recovery,
    )?;
    emit(response, failed)
}

/// Plans or executes the structured merge lifecycle.
///
/// # Errors
/// Returns an error when repository state cannot be inspected, mutation fails, or stdout cannot be written.
///
/// # Panics
///
/// Panics if a recorded lifecycle phase was not planned, which the effect list
/// above makes impossible.
#[allow(clippy::too_many_lines)]
pub fn merge(request_mode: bool, input: crate::lifecycle::MergeInput) -> Result<()> {
    let (id, input) = if request_mode {
        if input.no_rebase
            || input.no_remove
            || input.no_squash
            || input.dry_run
            || input.into.is_some()
        {
            return emit_err(
                "merge",
                None,
                "json.invalid_request",
                "command options are forbidden with --input-output json",
            );
        }
        match protocol::read_request::<crate::lifecycle::MergeInput>() {
            Ok(r) if r.schema_version == 1 => (r.request_id, r.input),
            Ok(r) => {
                return emit_err(
                    "merge",
                    r.request_id,
                    "json.unsupported_schema_version",
                    "unsupported schema version",
                );
            }
            Err(e) => return emit_err("merge", None, "json.invalid_request", e),
        }
    } else {
        (None, input)
    };
    let outcome = crate::lifecycle::execute_merge_request(&input);
    let failed = outcome.result.is_err();
    let response = protocol::adapt(
        "merge",
        id,
        outcome.result,
        outcome.context,
        outcome.effects,
        outcome.diagnostics,
        outcome.recovery,
    )?;
    emit(response, failed)
}

/// Emits a structured installation plan or approval requirement.
///
/// # Errors
/// Returns an error when installation paths cannot be inspected or stdout cannot be written.
pub fn install(request_mode: bool, dry_flag: bool, no_guide: bool) -> Result<()> {
    let (id, dry) = if request_mode {
        if dry_flag || no_guide {
            return emit_err(
                "install",
                None,
                "json.invalid_request",
                "command options are forbidden with --input-output json",
            );
        }
        match protocol::read_request::<DryRunInput>() {
            Ok(r) if r.schema_version == 1 => (r.request_id, r.input.dry_run),
            Ok(r) => {
                return emit_err(
                    "install",
                    r.request_id,
                    "json.unsupported_schema_version",
                    "unsupported schema version",
                );
            }
            Err(e) => return emit_err("install", None, "json.invalid_request", e),
        }
    } else {
        (None, dry_flag)
    };
    let outcome = install::inspect(&install::InstallInput { dry_run: dry })?;
    let failed = outcome.result.is_err();
    let response = protocol::adapt(
        "install",
        id,
        outcome.result,
        protocol::EmptyInput::default(),
        outcome.effects,
        Vec::new(),
        outcome.recovery,
    )?;
    emit(response, failed)
}
/// Builds exact-leaf JSON help from the runtime request and response types.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn help(command: &str) -> Value {
    let request_schema = match command {
        "list"
        | "trust.status"
        | "trust.commit_status"
        | "trust.pr_status"
        | "trust.merge_status" => {
            json!(schemars::schema_for!(
                protocol::OptionalInputRequest<EmptyInput>
            ))
        }
        "switch" => json!(schemars::schema_for!(protocol::Request<SwitchInput>)),
        "create" => json!(schemars::schema_for!(protocol::Request<CreateInput>)),
        "get" => json!(schemars::schema_for!(protocol::Request<GetRequest>)),
        "remove" => json!(schemars::schema_for!(
            protocol::Request<crate::lifecycle::RemovalInput>
        )),
        "merge" => json!(schemars::schema_for!(
            protocol::Request<crate::lifecycle::MergeInput>
        )),
        "trust.reset"
        | "trust.commit_reset"
        | "trust.commit_approve"
        | "trust.pr_reset"
        | "trust.pr_approve"
        | "trust.merge_reset"
        | "trust.merge_approve" => json!(schemars::schema_for!(protocol::Request<DryRunInput>)),
        "install" => json!(schemars::schema_for!(
            protocol::Request<install::InstallInput>
        )),
        "pr.create" => json!(schemars::schema_for!(pr::RequestEnvelope)),
        _ => Value::Null,
    };
    let (errors, actions): (&[&str], &[&str]) = match command {
        "list" => (read_only::LIST_ERRORS, read_only::ACTIONS),
        id if trust::Command::from_id(id).is_some() => {
            let leaf = trust::Command::from_id(id).unwrap_or(trust::Command::HooksStatus);
            (leaf.errors(), leaf.actions())
        }
        "get" => (read_only::GET_ERRORS, read_only::ACTIONS),
        "switch" => (
            crate::worktree_plan::SWITCH_ERRORS,
            crate::worktree_plan::SWITCH_ACTIONS,
        ),
        "create" => (
            crate::worktree_plan::CREATE_ERRORS,
            crate::worktree_plan::CREATE_ACTIONS,
        ),
        "remove" => (
            crate::lifecycle::REMOVE_ERRORS,
            crate::lifecycle::REMOVE_ACTIONS,
        ),
        "merge" => (
            crate::lifecycle::MERGE_ERRORS,
            crate::lifecycle::MERGE_ACTIONS,
        ),
        "install" => (install::INSTALL_ERRORS, install::INSTALL_ACTIONS),
        "pr.create" => (pr::ERRORS, pr::ACTIONS),
        _ => (&[], &[]),
    };
    let result_schema = match command {
        "list" => json!(schemars::schema_for!(read_only::ListResult)),
        "get" => json!(schemars::schema_for!(read_only::GetResult)),
        "install" => json!(schemars::schema_for!(install::InstallResult)),
        "remove" => json!(schemars::schema_for!(crate::lifecycle::RemovalResult)),
        "merge" => json!(schemars::schema_for!(crate::lifecycle::MergeResult)),
        "switch" | "create" => json!(schemars::schema_for!(OperationResult)),
        "pr.create" => json!(schemars::schema_for!(pr::PrResult)),
        id if trust::Command::from_id(id).is_some_and(trust::Command::supports_structured) => {
            json!(schemars::schema_for!(trust::Success))
        }
        _ => Value::Null,
    };
    let selection_required_context_schema = if command == "switch" {
        json!(schemars::schema_for!(OperationContext))
    } else {
        Value::Null
    };
    let mut result = json!({"outcome":"help","request_schema":request_schema,"response_schema":schemars::schema_for!(protocol::Response),"result_schema":result_schema,"selection_required_context_schema":selection_required_context_schema,"error_codes":errors,"actions":actions});
    if matches!(command, "switch" | "create") {
        result["effect_detail_schemas"] = crate::worktree_plan::effect_detail_schemas();
    }
    result
}

fn emit_err(c: &str, id: Option<String>, code: &str, msg: impl Into<String>) -> Result<()> {
    emit(protocol::failure(c, id, code, msg), true)
}
#[allow(clippy::needless_pass_by_value)]
fn emit(r: protocol::Response, failed: bool) -> Result<()> {
    protocol::write(&r)?;
    if failed {
        std::process::exit(1)
    }
    Ok(())
}
