---
name: pando
description: 'Kickstart usage of the `pando` CLI — inspecting, creating, and navigating Git worktrees. Triggers on "pando", "worktrees", "pando switch", "pando create", "pando commit", "pando get", "pando trust", "pando clean", "pando merge", "pando install", ".pando.yaml", ".pando.local.yaml", "pando config.yaml".'
allowed-tools: Bash, Read
effort: medium
---

# pando

`pando` is a Rust CLI for inspecting, creating, and navigating the Git
worktrees of the repository containing the current directory. Git is the
source of truth — every fact comes from invoking the installed `git`
executable; there is no libgit2, no cached registry, and no implicit fetch.

## Use the CLI, not raw git — this is the point of the skill

In a repository that uses `pando`, four operations are wrapped by a
`pando` subcommand instead of being done with plain `git`. Use the
subcommand, never the raw git equivalent, even though the raw command would
often "work":

| Don't | Do | Why the wrapper matters |
|---|---|---|
| `git worktree add ...` / `git checkout -b ...` | `pando switch [--dry-run] [branch]`, or `pando create [--dry-run] <branch>` to skip the new-branch confirmation | Applies the branch-resolution order, the configured root, and post-create hooks/trust |
| `git commit -m "<message you wrote>"` | `pando commit --input-output json` (omit a message in the request to let the **configured generator** write it) | If the user didn't give you a message, do not invent one yourself — let the generator write it. Only supply a literal message when the user gave you that exact text |
| `git worktree remove ...` | `pando remove [--force] [--dry-run] [branch...]`, or `pando clean` to pick interactively | Keeps the local branch ref; runs `pre-remove` hooks |
| `git merge ...` / `git rebase ...` onto the target | `pando merge [--into <branch>] [--no-rebase] [--no-remove] [--no-squash] [--yolo] [--dry-run]` | Resolves the explicit target, recorded parent, configured target, or fallback without fetching, squashes the topic into one generated-message commit by default, runs `pre-merge` hooks, and is crash-recoverable |

`git add`/`git add --patch` are still the right tool for **staging** — only
the four operations above must go through `pando`, not `git`.

## Local setup

- Binaries: install `pando` and its `pd` symlink with Homebrew, `just install`, or `nix profile add .` from a checkout. The Nix package supports Apple Silicon macOS and x86-64 Linux and requires Git on `PATH`.
- Runtime support: Linux and macOS; macOS is supported but is not currently CI-verified while the repository is private. Source builds require Rust 1.85 or newer, and CI checks 1.85 explicitly.
- The installed zsh integration wraps both `pando` and `pd` so
  `switch`/`create`/`remove`/`clean`/`merge` can `cd` to the destination the selected binary
  prints. A shell whose integration predates `clean` needs one `pando install`
  re-run before `clean` can `cd` out of a worktree it removed. `command pando ...` and `command pd ...` bypass the wrappers.
- Config files the CLI reads (see `references/config.md`):
  `${XDG_CONFIG_HOME:-$HOME/.config}/pando/config.yaml`,
  `.pando.yaml`, `.pando.local.yaml`.

## Global flags

| Flag | Values | Purpose |
|---|---|---|
| `--output <OUTPUT>` | `human` (default), `json` | Human terminal output or one structured JSON document |
| `--input-output <INPUT_OUTPUT>` | `json` only | Read a versioned JSON request from stdin, emit JSON. `human` is a hard error |
| `--verbose` | — | Disable animated progress and write elapsed phase and Git subprocess diagnostics to stderr |
| `-h`, `--help` | — | Print help (combine with `--output json` for generated JSON Schemas) |
| `-V`, `--version` | — | Print version |

| Env var | Purpose |
|---|---|
| `XDG_CONFIG_HOME` | Base for `pando/config.yaml`, `trust.json`, generated zsh integration. Falls back to `$HOME/.config` |
| `ZDOTDIR` | Where `pando install` writes/edits `.zshrc`. Falls back to `$HOME` |

**Agents must use `--input-output json` for every normal operation.** Put the
leaf command (and trust subcommand) in argv and the complete command input in
the strict version-1 stdin envelope. No-input status leaves may omit the
otherwise empty document. Do not parse human tables, messages, or scalar
stdout. Read `status`, typed `result`/`error`, `effects`, bounded `diagnostics`,
and executable `next_steps` instead. Use human commands only when a returned
next step explicitly requires a person's approval.

Requests reject unknown fields, trailing data, unsupported versions, and
mixed command flags. Every response with `status:"error"` exits nonzero.
Generated exact-leaf help uses the leaf identity (`pr.create`, not `create`)
and returns runtime-derived request and response schemas, successful-result
schemas where published, plus complete stable `error_codes` and `actions`
catalogs. The schemas restrict
request and response `schema_version` to the literal `1`, and response `status`
to `"success"` or `"error"`. Dry-run mutating requests use
`input.dry_run:true`. Merge requests may set `input.into` to an existing local target branch; retries must repeat it exactly. Merge `target_source` can be `argument` or `parent`; consumers should tolerate additional values. `context.parent_branch` can be present even when the parent was overridden.
`switch` and `create` requests accept `input.from` for a genuinely new
branch. A local branch passed in `from` becomes the recorded parent and adds
`result.parent` and a `record_parent` effect. On `*.parent_record_failed`,
the worktree remains. Follow `git.set_branch_parent` if offered; otherwise
inspect the lineage before setting a parent manually.
`switch` still requires human approval to create a new branch.
`create` requests may include `input.description` to set the repository-local
Git branch description as part of creation, so do not follow a successful
request with a separate `git config branch.<name>.description` call.
Force is argv-only authorization for removal. Pass `--force` only with explicit user approval; never put `force` in a remove request document. Structured removal evaluates every target's `pre-remove` hook trust before any hook or destructive work; `trust.approval_required` identifies the blocked target and includes the shared approval context plus an interactive recovery invocation. JSON cannot grant hook or generator trust or authorize installer
writes. Structured read-only command help derives result schemas and error catalogs from the runtime query contracts. Structured worktree records expose nullable RFC 3339
`last_commit_at` values and always retain Git discovery order, regardless of
the human `worktrees.default-sort` preference. `pando list --branches
--output json` emits a distinct `result.branches` payload (branch, head,
nullable `last_commit_at`/`path`/`condition`, `current`) in `for-each-ref`
order, also independent of the personal default sort; `path`/`condition`
are `null` for a branch with no worktree. See the command references
for leaf contracts and approval rules.

## Anatomy

`pando [--output human|json] [--verbose] <command> [command flags]`

## Commands

| Command | Purpose | Reference |
|---|---|---|
| `list [-b\|--branches]` | List worktrees belonging to the current repository, or local branches (including unattached ones) with `--branches` | [`references/commands/switch.md` (navigation)](references/commands/switch.md) |
| `switch [-b\|--branches] [--from REF] [--fetch] [--dry-run] [branch]` | Choose, create, or switch to a worktree and print its path; `--from` selects the start of a genuinely new branch | [`references/commands/switch.md` (navigation)](references/commands/switch.md) |
| `create [--from REF] [--fetch] [--dry-run] <branch>` | Create a worktree and print its path, without confirming a new branch | [`references/commands/switch.md` (navigation)](references/commands/switch.md) |
| `get <property>` | Print one current-worktree property | [`references/commands/switch.md` (navigation)](references/commands/switch.md) |
| `remove [--force] [--dry-run] [branches...]` | Remove one or more topic worktrees while retaining their branches, reporting each one's size as it goes | [`references/commands/lifecycle.md`](references/commands/lifecycle.md) |
| `clean [--dry-run]` | Interactively select branch or detached worktrees to remove, showing the disk each occupies. Human output only | [`references/commands/lifecycle.md`](references/commands/lifecycle.md) |
| `merge [--into <branch>] [--no-rebase] [--no-remove] [--no-squash] [--yolo] [--dry-run]` | Integrate the current topic into its selected target branch, squashing it into one commit by default | [`references/commands/lifecycle.md`](references/commands/lifecycle.md) |
| `commit [-m MSG] [--stage-all] [--dry-run]` | Commit the existing index, optionally staging every change first | [`references/commands/commit.md`](references/commands/commit.md) |
| `trust [--dry-run] <subcommand>` | Inspect, approve, or revoke hook-phase, commit-generation, squash-message-generation, or PR-generation trust. Subcommands: `status`, `reset`, `commit-status`, `commit-reset`, `commit-approve`, `merge-status`, `merge-reset`, `merge-approve`, `pr-status`, `pr-reset`, `pr-approve` | [`references/commands/trust.md`](references/commands/trust.md) |
| `install [--dry-run] [--no-guide]` | Install the managed zsh integration, then configure Pando interactively with a connected agent | [`references/commands/install.md`](references/commands/install.md) |
| `pr create [--base <branch>]` | Publish the current topic and create a draft or ready pull request against the selected base | [`references/commands/pr.md`](references/commands/pr.md) |

## Common workflows

### Install and enable the zsh integration
```sh
brew install wyattjoh/stable/pando
pando install
source ${ZDOTDIR:-$HOME}/.zshrc
```
To build from source, run `just install` before `pando install` instead. Homebrew and `just install` both provide `pando` plus its `pd` symlink. After the deterministic shell changes, `pando install` detects Pi, Claude Code, Codex, and Gemini CLI, asks which connected agent to use, offers its launch command for editing, saves the choice as global `install.command`, and launches an interactive full-configuration session. Use `--no-guide` for only the shell integration or `--dry-run` for a noninteractive preview. The scaffold remains idempotent and does not enable or overwrite the other user settings.
Source: README.md ("Install")

### Configure a root before creating any worktrees
No root is ever created automatically — this is required before the first `switch` that creates a worktree.
```yaml
# ${XDG_CONFIG_HOME:-$HOME/.config}/pando/config.yaml
worktrees:
  root: ../worktrees
  default-sort: last-commit-at # git, branch, last-commit-at, or path
  base: head                   # head (default) or fresh
```
The ignored `.pando.local.yaml` overlay may override all three values and
`target-branch`;
committed `.pando.yaml` cannot set the personal `default-sort` preference,
though it may set `base` and `target-branch`.
Source: README.md ("Global placement")

### Switch to / create a branch worktree
```zsh
pando switch feature/login   # exact branch
pando switch                 # interactive picker
pando switch --branches      # interactive picker, starting in branch view
pd switch main --verbose     # diagnose elapsed phases on stderr
pando create feature/login   # create without confirming; fails if it exists
pando create feature/session --from feature/login # record feature/login as the parent
pando create topic --from origin/release --fetch  # refresh only origin/release first

# Agents create and describe a branch in one request
printf '%s\n' '{"schema_version":1,"input":{"branch":"feature/login","description":"Add the login flow"}}' \
  | pando create --input-output json
```
Without `--from`, new branches start at the invoking `HEAD` or the
remote-tracking ref selected by `worktrees.base: fresh`. An existing tracking
ref wins a short-name collision. Explicit tracking starts require a configured
remote, even for `refs/remotes/<remote>/<branch>`. Use
`--from refs/heads/<branch>` to select the local branch and record it as the
parent. See [`switch` and
`create`](references/commands/switch.md) for explicit start points and fetch
rules.
The picker shows local HEAD committer timestamps and uses the same anchored
`.../` path abbreviation as human `pando list` output. It starts in the
configured sort mode. Ctrl-S cycles Git order, branch A-Z, last commit newest-first, and
path A-Z without persisting the change or losing the filter/selection. Ctrl-B
toggles between worktree view and branch view (local branches, including
ones with no worktree yet) for the current invocation only — selecting an
unattached branch creates a worktree for it through the same resolver
`pando switch <branch>` uses.
Source: README.md ("Switching and creating")

### Stage deliberately, then commit as an agent — `--input-output json`
```sh
git add README.md src/commit.rs   # selected paths, or:
git add --patch                   # selected hunks

# no message given: let the configured generator write it
printf '%s\n' '{"schema_version":1,"input":{"selection":"staged","message":{"source":"configured_generator"},"dry_run":false}}' \
  | pando commit --input-output json

# user gave you this exact message
printf '%s\n' '{"schema_version":1,"input":{"selection":"staged","message":{"source":"provided","value":"feat: add commit support"},"dry_run":false}}' \
  | pando commit --input-output json
```
Bare `pando commit` (`"selection":"staged"`) only commits what is
already staged in the index — it never stages for you. If the user asked
you to "commit" without giving an exact message, **do not compose one
yourself** — send `{"source":"configured_generator"}` so the configured
generator (or the CLI's own built-in prompt, if none is configured) writes
it. Only send `{"source":"provided","value":"..."}` when the user gave you
that literal text.
Source: README.md ("Committing"); request schema confirmed against
`src/commit.rs`'s `CommitRequest`/`MessageSource` types

### Stage everything and commit, with or without a generated message
```sh
# generator writes the message
printf '%s\n' '{"schema_version":1,"input":{"selection":"stage_all","message":{"source":"configured_generator"},"dry_run":false}}' \
  | pando commit --input-output json

# user gave you this exact message
printf '%s\n' '{"schema_version":1,"input":{"selection":"stage_all","message":{"source":"provided","value":"chore: commit every change"},"dry_run":false}}' \
  | pando commit --input-output json
```
Source: README.md; `Selection::StageAll` in `src/commit.rs`

### Preview a commit before running it (dry run)
```sh
printf '%s\n' '{"schema_version":1,"input":{"selection":"staged","message":{"source":"configured_generator"},"dry_run":true}}' \
  | pando commit --input-output json
```
On success, `result` is `{"outcome":"dry_run","ready":true,"selection":"staged"}` —
nothing is staged, generated, or committed.
Source: `src/commit.rs` (`run_json`'s `invocation.dry_run` branch)

### Add a shared post-create hook
```yaml
# .pando.yaml (committed, read from the invoking worktree)
hooks:
  post-create:
    - name: Install dependencies
      command: npm install
    - command: echo "PORT=$(pando get port)" > .env.local
```
New shared hook commands are untrusted until approved:
```sh
pando trust status
pando trust reset
```
Source: README.md ("Shared project setup", "Trust")

### Query current-worktree properties (e.g. from a hook script)
```sh
branch=$(pando get branch)
slug=$(pando get slug)
path=$(pando get worktree-path)
primary=$(pando get primary-worktree-path)
root=$(pando get worktree-root)
port=$(pando get port)
```
`slug` is the lowercase branch name with runs of characters outside `[a-z0-9]` replaced by `-` and trimmed at both ends.
Source: README.md ("get")

### Handle a `commit` JSON error response
```sh
printf '%s\n' '{"schema_version":1,"input":{"selection":"staged","message":{"source":"configured_generator"},"dry_run":false}}' \
  | pando commit --input-output json
# {"status":"error","error":{"code":"commit.nothing_staged","message":"nothing is staged"},"next_steps":[...]}
```
On `"status":"error"`, read `error.code` and, when present, `next_steps[]` —
each entry is a ready-to-run `{"action","description","invocation":{"argv","stdin"}}`
recovery option (e.g. `commit.nothing_staged` suggests staging paths, staging
a patch, or retrying with `"selection":"stage_all"`). Don't guess a recovery
step; use the one the response gives you. Full error-code table in
`references/commands/commit.md`.
Source: `src/commit.rs` (`recovery_steps`, `emit_failure_with_context`); design
rationale in `docs/adr/0002-render-typed-command-outcomes.md`

### Create a pull request on GitHub, Gitea, or Forgejo

Set `input.base` (`--base <branch>` in human mode) to override the recorded
parent or configured target. A dry run reports `base_branch`, `base_source`,
and `parent_branch` if recorded. `pr.parent_unavailable` requires an
explicit base or a repaired or unset record.
The base repository comes from the fetch URL of the base branch's upstream
remote, or of the head remote if the base has no remote upstream. The head
repository comes from its push URL. A real run checks the exact remote branch
before publishing the head; local tracking refs do not prove publication.
Dry runs make no Git or forge network calls and report
`base_publication_checked: false`. See the [PR reference](references/commands/pr.md)
for typed failures and `input.remote` for publishing to a fork.

`pr.provider` defaults to `auto`: github.com uses `gh`, while another host uses
`tea` when `tea login list --output json` has a matching Gitea or Forgejo login.
The setting is legal in global, shared, and local configuration, with local
winning over shared, then global. Set it to `github` or `tea` to require one
adapter. Pando represents Tea draft status by adding the default `WIP:` title
prefix for compatibility across Tea versions.

### Reclaim disk by removing finished worktrees
```zsh
pando clean            # pick worktrees to remove, sorted and sized
pando clean --dry-run  # same selection, printed as a plan
```
`clean` is `remove` with a multi-select picker: Space checks a worktree, Enter
removes the checked set, `Ctrl-S` cycles the sort (including size,
largest-first), and `Ctrl-A` checks everything matching the filter. The `SIZE`
column fills in as background measurement completes; it counts allocated
blocks, excludes nested registered worktrees, and never follows symlinks.
Detached worktrees are selectable too. Branches are always retained and
`pre-remove` hooks still run. Checked worktrees with uncommitted changes or
initialized submodules are named in the confirmation before their contents
are discarded. Interactive human `remove` also prompts for force-required
worktrees; JSON and noninteractive removal still require explicit `--force`. Human output only — agents use `remove` with explicit
branch names.
Source: `src/clean.rs`; removal contract in `src/lifecycle.rs`

### Merge a topic back into the target (squashes by default)
```sh
pando merge --dry-run             # preview, including how many commits collapse

# agents: squashing is the default in JSON too
printf '%s\n' '{"schema_version":1,"input":{}}' | pando merge --input-output json

pando merge --no-squash           # keep the topic's individual commits
```
Without `--into`, `merge` uses a recorded parent before configuration or
fallback. `merge.parent_unavailable` tells you how to override or unset a
broken record. When merging into a rewritten parent, Pando restacks only the
topic's own commits. See the [merge reference](references/commands/lifecycle.md#restacking)
for the dry-run preview and recovery from `merge.parent_tip_diverged`.
A parent landed by `pando merge` re-points its direct children to the landing
target (`reparent_children` in JSON), without moving a valid replay boundary
backward. Fresh merges into recorded descendants fail with
`merge.target_descendant`; `git.inspect_branch_parent` is a read-only next
step. Pick a target outside the topic's descendants. On a pinned retry,
reconcile the lineage and repeat the original flags instead. Pando serializes
lineage changes within one repository: `merge.busy` can block integration,
while `merge.cleanup_failed` can block reparenting after landing. Wait for the
other operation and follow `merge.retry` with the pinned input. The retry
reuses completed validation only for the exact journaled source and target,
including after an in-place merge has switched the primary worktree to the
target. If the parent was squash-merged on the forge, Pando cannot detect it;
use `--into <target>`
to choose the landing branch explicitly.

`merge` collapses the topic into one commit after any rebase and before the
fast-forward, generating that commit's message. Human mode prints the message
on the rail before collapsing; JSON callers find it in the captured `merge`
stderr diagnostic, not in `result`. A topic that is already one
commit is left alone. This needs `merge.generation.command`, or
`commit.generation.command` as a fallback: a multi-commit topic with neither
is refused in preflight (`merge.squash_generator_missing`) rather than merged
unsquashed. A generator set in committed `.pando.yaml` is untrusted until
`pando trust merge-approve`; until then JSON answers
`merge.squash_approval_required`. Turn it off with `--no-squash` or
`merge.squash: false`.
Source: README.md ("Lifecycle commands" / "Squashing")

### Inspect the JSON request/response schema and schema version
```sh
pando commit --help --output json   # generated request/response JSON Schemas
```
The exact-leaf response includes runtime-derived `request_schema` and
`response_schema`, complete `error_codes` and `actions`, and a `result_schema`
for leaves that publish a successful result type (including remove and every
supported trust leaf). Switch and create also expose action-specific
`effect_detail_schemas` for `record_parent` and `copy_included_files`,
including the latter's stable skip-reason enum. The schemas express the version 1 wire exactly:
request and response `schema_version` accept only the integer `1`, and response
`status` accepts only `"success"` or `"error"`. A typed error response exits
nonzero even though its JSON document was emitted successfully.
Source: README.md ("Structured JSON")

## References

- [`references/commands/switch.md`](references/commands/switch.md) — navigation commands: `list`, `switch`, `create`, `get`
- [`references/commands/lifecycle.md`](references/commands/lifecycle.md) — `remove`, `clean`, `merge`
- [`references/commands/commit.md`](references/commands/commit.md) — `commit`, including the JSON request/response contract
- [`references/commands/trust.md`](references/commands/trust.md) — `trust` and its subcommands
- [`references/commands/install.md`](references/commands/install.md) — `install`
- [`references/config.md`](references/config.md) — the three-layer YAML config format
