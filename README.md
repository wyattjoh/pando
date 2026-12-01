# pando

<img src="icons/pando-logo.png" alt="Pando logo" width="160">

`pando` is a small Rust CLI for inspecting, creating, and navigating the worktrees of the Git repository containing the current directory. Git remains the source of truth: the tool calls the installed `git` executable and never fetches or maintains a repository registry.

## Why pando?

[Pando](https://en.wikipedia.org/wiki/Pando_(tree)) is a grove of quaking aspens in Utah that looks like a forest but is really one organism, with thousands of trunks sharing a single root system. Git worktrees feel much the same: many working directories, one repository underneath.

## Requirements

- Linux, or macOS (supported but not currently CI-verified while hosted macOS runners carry private-repository billing)
- Git
- zsh for parent-shell directory switching
- Pi, Claude Code, Codex, Gemini CLI, or another interactive agent command for guided configuration
- Rust 1.85 or newer when building from source; CI checks the declared 1.85 minimum explicitly

## Install

Install `pando` and its `pd` alias with Homebrew, then explicitly install the zsh integration:

```sh
brew install wyattjoh/stable/pando
pando install
```

With Nix flakes enabled, install `pando` and `pd` from a checkout on Apple Silicon macOS or x86-64 Linux:

```sh
nix profile add .
```

On older Nix versions, use `nix profile install .`. To try it without adding it to your profile, run `nix run . -- --version`. Keep Git on `PATH` for repository commands. For zsh directory switching and completion, run `pando install` after installation; Nix does not edit your shell configuration.

To build from source with Cargo instead, run:

```sh
just install
pando install
```

`just install` installs `pando` with Cargo and creates `pd` as a relative symlink beside it. The installer previews every deterministic shell mutation and asks for confirmation. It writes a commented configuration scaffold to `${XDG_CONFIG_HOME:-$HOME/.config}/pando/config.yaml`, writes `${XDG_CONFIG_HOME:-$HOME/.config}/pando/pando.zsh`, and adds one marked source block to `${ZDOTDIR:-$HOME}/.zshrc`. Existing configuration and shell settings are preserved, and rerunning it safely updates only the managed blocks.

After the shell integration is current, `pando install` detects Pi, Claude Code, Codex, and Gemini CLI on `PATH`. It first asks which connected agent to use, then offers an editable command such as `pi` or `claude`. Pando saves that command as `install.command` in a managed block of the global config and launches the agent with a purpose-built initial prompt. The agent continues as an interactive session, inspects the environment, asks about the full Pando configuration surface, and edits the strict YAML only with the user's approval. Agent stdout is routed to the terminal UI stream so Pando's stdout remains empty.

Use `pando install --no-guide` to install only the deterministic shell integration, or `pando install --dry-run` to preview it without prompting, writing, or launching an agent. Commands with shell operators must include `{prompt}` where the generated initial prompt belongs, for example `claude {prompt} | tee transcript.log`.

Restart zsh or run:

```zsh
source ${ZDOTDIR:-$HOME}/.zshrc
```

### Tab completion

The zsh integration also registers tab completion for `pando` and `pd`.
Branch arguments complete from the current repository: `switch` offers local and
remote-tracking branches, `create` offers branches without a worktree, and
`remove` offers only branches that have one.

Completion arrives with the integration, so restart zsh or re-source your
`.zshrc` after installing.

## Structured JSON

Automation should use versioned request mode, keeping the command in argv and placing command-specific input on stdin:

```sh
printf '%s\n' '{"schema_version":1,"request_id":"example","input":{}}' \
  | pando list --input-output json
printf '%s\n' '{"schema_version":1,"input":{"property":"primary_worktree_path"}}' \
  | pando get --input-output json
printf '%s\n' '{"schema_version":1,"input":{"branch":"feature/login","description":"Add the login flow"}}' \
  | pando create --input-output json
```

`--output json` instead uses ordinary argv flags as input. Both modes emit exactly one newline-terminated JSON document on stdout and no ordinary stderr on typed success or failure unless `--verbose` explicitly enables diagnostics. Every response with `status: "error"` exits nonzero. Generated exact-leaf help uses the leaf command identity (for example `pr.create`) and exposes runtime-derived request and response schemas, successful-result schemas where published, plus the complete stable error and action catalogs. Its schemas restrict request and response `schema_version` to the literal `1`, and response `status` to `"success"` or `"error"`. Requests reject unknown fields, unsupported versions, trailing data, and mixed stdin/argv command input. Paths use tagged UTF-8 or base64 objects; responses carry typed results or errors plus context, effects, bounded diagnostics, and recovery steps. Structured `list` worktrees and `switch.selection_required` choices include nullable `last_commit_at` values as RFC 3339 committer timestamps with explicit offsets. These records stay in Git order regardless of personal sort configuration; metadata lookup failures use `null` values and a bounded diagnostic.

JSON execution is deterministic and noninteractive. Mutating commands support dry-run planning, while shared trust approval and installer writes remain manual human operations. The canonical property is `primary-worktree-path` (`primary_worktree_path` in JSON); the former Main spelling is not an alias. The installed zsh wrappers for `pando` and `pd` pass JSON invocations and all noninteractive-shell invocations through byte-for-byte without destination capture or `cd`.

## Switching and creating

Switch directly to a branch or open the interactive picker:

```zsh
pando switch feature/login
pando switch
```

Pass the global `--verbose` flag when diagnosing a slow command. Pando disables animated progress and writes nested phase and Git subprocess timings to stderr while keeping the successful destination path alone on stdout, so the installed shell integration continues to switch directories correctly:

```zsh
pd switch main --verbose
```

The picker lists navigable worktrees with aligned branch, last-commit, and path columns, defaults to the current worktree, and ends with **Create or switch branch…**. Path abbreviation matches `pando list`: once a full parent path is shown, consecutive descendant rows render its shared prefix as `.../`. Last commit means the HEAD commit's committer time and is shown in local time as `YYYY-MM-DD HH:MM`, or `unknown` when it cannot be resolved. The initial order comes from `worktrees.default-sort` and falls back to Git order. Ctrl-S cycles temporarily through Git order, branch A-Z, last commit newest-first, and path A-Z while preserving the filter and selected worktree. Escape cancels without changing directory.

`pando switch --branches` (or `-b`) opens the picker in **branch view**: local branches instead of worktrees, including ones that have never been checked out anywhere. Ctrl-B toggles between worktree view and branch view for the current invocation only — nothing persists, and there is no configuration key for the default view. Toggling never touches Git, keeps the typed filter, and keeps the highlighted selection whenever it exists in both views; a highlighted worktree or branch with no counterpart in the other view falls back to the top of the list. Selecting an already-checked-out branch in branch view navigates to its worktree exactly as worktree view does. Selecting a branch with no worktree runs the same resolution below, creating a worktree for it.

Branch resolution is local and has no implicit fetch:

1. enter the registered worktree for an exact local branch;
2. create a worktree for an existing local branch;
3. create a local tracking branch for one same-named, already-fetched remote branch;
4. ask which remote to use when several match;
5. confirm creation of a genuinely new branch.

New branches start where `worktrees.base` says. Under the default `head` that is the invoking worktree's committed `HEAD`, including when it is detached. Under `fresh` it is the remote-tracking ref of the configured `worktrees.target-branch`, or of the branch named by the remote's `origin/HEAD` when no target branch is set; the confirmation, the `create` announcement, and both dry runs name that base and its commit. Nothing is fetched implicitly: `fresh` reads the tracking ref exactly as it stands, and a base that resolves to nothing or was never fetched is a hard error naming the fix.

`pando switch <branch> --from <ref>` and `pando create <branch> --from <ref>` override the configured starting point for a genuinely new branch. An existing remote-tracking branch wins over a same-named local branch or tag. Both `<remote>/<branch>` and `refs/remotes/<remote>/<branch>` require a configured remote; an orphaned tracking ref fails rather than falling back to a same-named local branch. Use `refs/heads/<branch>` to select the local branch explicitly. Without a matching tracking ref, an exact local branch wins over a same-named tag, and revisions such as a tag, commit ID, or `HEAD` are accepted before treating an unresolved `<remote>/<branch>` as unfetched.

Starting a new topic from a local branch records that branch as its parent. The repository-local keys `branch.<topic>.pando-parent-tip` and `branch.<topic>.pando-parent` store the start commit and parent name, independently of Git upstream tracking. Git preserves the record when renaming the topic and removes it when deleting the topic. Other start points do not record a parent.

`--fetch` refreshes exactly one remote-tracking start point from a configured remote (`--from <remote>/<branch>` or the configured `fresh` base), after any required post-create hook approval. A dry run reports the fetch without attempting it.

Staged, unstaged, and untracked changes stay in the source worktree and produce a warning; they are not copied. Git validates names before prompting or mutation. Bare repositories may switch among existing linked worktrees, but cannot create new ones.

`pando create` runs the same resolution and setup, but skips step 5's confirmation:

```zsh
pando create feature/login
```

It reports the branch it is about to create instead of asking, so it works without a terminal, and it refuses a branch that already has a registered worktree rather than entering it. Post-create hook approval is unaffected and still requires a human. Unlike `switch`, `create` requires a branch name and has no picker.

Versioned JSON requests may include `input.description`. After creating the worktree, Pando stores that exact value as the repository-local `branch.<name>.description` before running post-create hooks. This also applies when `create` resolves an existing local branch or a fetched remote branch, replacing any prior description. The field is request-only; there is no human `--description` flag. Dry runs report an unattempted `set_branch_description` effect without changing Git configuration. If the configuration write fails, `create.description_failed` reports the already-created worktree and an executable recovery step instead of rolling creation back.

Created worktrees use the complete branch name below the configured root, so `feature/login` becomes `<root>/feature/login`. Existing destinations and broken registered worktrees are rejected; the tool never adopts, repairs, prunes, moves, backs up, or deletes them.

The Rust binary writes only a successful destination to stdout. Setup messages and child output use stderr. The installed zsh function forwards all `switch` and `create` arguments, changes directory whenever a destination is returned, and preserves a nonzero setup status after the directory change.

## Configuration

Configuration is strict YAML: malformed files, duplicate or unknown keys, wrong types, empty commands, and empty names are errors with file context.

### Global placement

Create `${XDG_CONFIG_HOME:-$HOME/.config}/pando/config.yaml` manually:

```yaml
worktrees:
  root: ../worktrees
  default-sort: last-commit-at
  base: head
```

The global file controls placement, the personal default sort, and the personal default new-branch base; it cannot define hooks. `default-sort` accepts `git`, `branch`, `last-commit-at`, or `path`, and defaults to `git` when omitted. `base` accepts `head` or `fresh` and defaults to `head`. `base` and `target-branch` are legal in all three layers, each resolving local over shared over global. Absolute roots are used directly. Relative roots are anchored at Git's primary worktree, not the current nested directory or linked worktree.

### Shared project setup

A committed `.pando.yaml` in the invoking worktree may define setup, the merge target branch, and the team's new-branch base, but cannot control placement or the personal `default-sort` preference:

```yaml
worktrees:
  target-branch: main
  base: fresh
hooks:
  post-create:
    - name: Install dependencies
      command: npm install
    - command: echo "PORT=$(pando get port)" > .env.local
```

Each step runs sequentially from the new worktree root through `/bin/sh -c`. Steps inherit the ordinary environment and `PATH`, stop at the first failure, and stream both stdout and stderr to the CLI's stderr. If a hook invokes `pando`, the installed binary must already be on `PATH`.

### Copying ignored files into new worktrees

When `switch` or `create` makes a new worktree, Pando copies the files that a `.worktreeinclude` in the invoking worktree selects. It uses gitignore syntax, and only untracked files that Git also ignores are copied, which suits `.env` files and local configuration:

```gitignore
.env*
config/local.yaml
```

The copy runs before post-create hooks, never overwrites a file that already exists in the new worktree, recreates symbolic links rather than following them, and needs no trust approval. It is on by default; set `worktrees.include: false` in the global, shared, or local configuration to turn it off.

### Personal per-clone overlay

A `.pando.local.yaml` in the primary worktree can override placement, the merge target branch, and the new-branch base, and append personal hooks:

```yaml
worktrees:
  root: /Volumes/fast/worktrees
  default-sort: path
  target-branch: develop
  base: fresh
hooks:
  post-create:
    - name: Personal editor setup
      command: ./scripts/configure-editor.sh
```

Git must report this file as ignored. Add this to the primary worktree's `.gitignore` or an applicable personal exclude file:

```gitignore
/.pando.local.yaml
```

Shared hooks run before local hooks. The shared file is read from the invoking worktree so setup follows the branch from which creation begins; the local overlay is always read from the primary worktree and is shared by linked worktrees. The local root and default sort override their global values.

If a configured root is inside the primary checkout, that destination must also be ignored before creation. For example, with `root: .worktrees`, add:

```gitignore
/.worktrees/
```

No configured root is an error with a copyable global configuration example. `pando install` adds a commented scaffold for `worktrees.root`, the optional target branch fallback, and the optional PR metadata generator to the global YAML file. The scaffold never enables those settings, preserves existing configuration, and is idempotent. Guided installation separately maintains the selected interactive agent command:

```yaml
# >>> pando guided installer >>>
install:
  command: pi
# <<< pando guided installer <<<
```

Preserve this managed block when editing the global config. On a later run, the saved command is the first agent choice and remains editable before launch.

## Setup trust and recovery

Executable identity consists only of the effective ordered command strings. Before untrusted nonempty setup is allowed to create a worktree, the CLI shows every command and asks for approval. Names, comments, and formatting do not invalidate approval; adding, removing, editing, reordering, or reverting commands does.

Approval is scoped to the canonical byte-preserving path of this repository clone and stored with file-and-directory-durable atomic replacement in `${XDG_CONFIG_HOME:-$HOME/.config}/pando/trust.json`. Concurrent approvals and resets serialize through a bounded trust-store lease instead of overwriting one another. It is never shared automatically across clones and there is no noninteractive bypass.

```sh
pando trust status
pando trust reset
```

`status` distinguishes no commands, trusted commands, and untrusted commands. `reset` idempotently removes only the current clone's record, so the next creation with commands asks again.

For nonempty setup, an incomplete record is written under Git's common directory after worktree creation and before the first step. A failed step preserves the worktree, emits its destination, and returns nonzero. The zsh wrapper enters it so it can be inspected. Ctrl-C preserves the worktree and record but emits no destination, so the shell stays put.

A later human switch to that worktree offers the recovery menu below. Structured switching fails with `switch.setup_incomplete`, returns no successful destination result, and provides a human-only `switch.recover_setup` next step that identifies the existing worktree.

- **Retry setup** — resolve the invoking worktree's current shared configuration and current primary local overlay, rechecking trust if commands changed;
- **Enter once** — preserve the record, enter with a warning, and return nonzero;
- **Mark setup complete and enter** — remove the record without running setup and return success.

If the current effective hook list is empty, an obsolete record is cleared automatically.

## Committing

Bare `pando commit` commits only the existing Git index. Stage a deliberate selection with Git, then commit it:

```sh
git add README.md src/commit.rs       # selected paths
git add --patch                       # selected hunks
pando commit -m "feat: add commit support"
pando commit --message "fix: preserve staged changes"
```

Pando does not select files or hunks. To opt into staging every tracked, deleted, and untracked change, pass `--stage-all`:

```sh
pando commit --stage-all -m "chore: commit every change"
pando commit --stage-all          # use the configured generator
```

When an interactive bare commit finds a dirty worktree but an empty index, it previews the all-change candidate and offers a default-No confirmation. `--dry-run` validates and previews without staging, generating, running hooks, changing trust, or committing. Shared generation is approved separately with `pando trust commit-approve`.

Without a message, `pando commit` renders the staged snapshot into a MiniJinja prompt and sends it on stdin to a configured generator. Its stdout becomes the complete commit message; its stderr remains visible. The generator runs from the worktree root through `/bin/sh -c`, with stdout and stderr independently bounded at 64 KiB while stdin and both output pipes are serviced concurrently. Limit overflow fails generation before commit creation. Git's normal hooks, signing, and failures remain enabled. A generator failure after `--stage-all` leaves the all-changes snapshot staged for inspection or retry.

Configure a personal generator globally:

```yaml
# ${XDG_CONFIG_HOME:-$HOME/.config}/pando/config.yaml
commit:
  generation:
    command: pi --no-session --no-tools
```

A committed `.pando.yaml` and ignored `.pando.local.yaml` can each also contribute `commit.generation.command` and `commit.generation.template`:

```yaml
# .pando.yaml (committed; requires approval if it wins)
commit:
  generation:
    template: "Use this repository's established commit style."
```

```yaml
# .pando.local.yaml (Git-ignored)
commit:
  generation:
    command: my-local-generator
```

Command and template resolve independently: local, then shared, then global. A local file must remain Git-ignored as described above.

The optional template has MiniJinja variables `git_diff`, `git_diff_stat`, `branch`, `repo`, and `recent_commits` (up to ten newest subjects):

```yaml
commit:
  generation:
    template: |
      Repository: {{ repo }}
      Branch: {{ branch }}
      {% for subject in recent_commits %}- {{ subject }}
      {% endfor %}
      {{ git_diff }}
```

When no template is configured, the built-in prompt requests a factual imperative conventional-commit subject under 50 characters, a blank line, and at least two concrete bullets. Empty generation values and invalid YAML or templates fail before staging.

Committed shared generator fields are untrusted executable code or model instructions. Before staging, the CLI displays only the effective shared fields and asks for default-negative, per-clone approval; there is no noninteractive bypass. User-controlled global/local values require no approval. Manage this separately from post-create-hook trust:

```sh
pando trust commit-status
pando trust commit-approve
pando trust commit-reset
```

`commit-approve` is interactive, default-negative, and records trust without staging or committing. `commit-reset` is idempotent and does not alter post-create approval. Supplying `-m`/`--message` bypasses all generator configuration, template validation, and generator trust.

The squash-message generator has its own namespace, so approving one generator never silently approves the other: `pando trust merge-status`, `merge-approve`, and `merge-reset` behave the same way for `merge.generation`.

### Structured commit I/O

Use ordinary argv with a structured response, or a strict versioned request on stdin:

```sh
pando commit --dry-run -m "fix: preview" --output json
printf '%s\n' '{"schema_version":1,"request_id":"job-42","input":{"selection":"staged","message":{"source":"provided","value":"fix: preserve index"},"dry_run":false}}' \
  | pando commit --input-output json
pando commit --help --output json   # generated request/response schemas and catalogs
pando --help --output json          # command support index
```

JSON mode emits exactly one document on stdout and nothing on stderr. Errors are nonzero and include stable codes and typed `next_steps`; for example, `commit.nothing_staged` suggests `git.stage_paths`, `git.stage_patch`, and `commit.stage_all`. JSON requests cannot approve shared generators.

## Lifecycle commands

`pando remove [--force] [branch ...]` removes registered topic worktrees but never deletes their local branch refs. No arguments removes the current topic; explicit branches select registered topics. Dirty worktrees and worktrees with initialized submodules require `--force` in scripted or JSON mode; interactive human runs instead offer a confirmation, defaulting to no, for each affected worktree. Removing the current worktree emits the primary path after deletion. Before deleting anything it measures each target in one timed step, then names the worktree and its size while Git removes it and reports the total reclaimed in the outro. Measurement counts allocated blocks, counts a hard-linked file once, never follows symlinks, and excludes nested registered worktrees; `~` marks a total that skipped an unreadable subtree. Structured JSON removal measures nothing and its contract is unchanged.

`pando clean [--dry-run]` is `remove`'s interactive front end: a multi-select picker over every registered worktree except the primary, with a `SIZE` column showing the disk each one occupies. Space toggles a worktree, `Ctrl-A` toggles everything matching the current filter, `Ctrl-S` cycles the sort (adding size, largest-first, to the shared modes), and `Enter` removes the checked set — with nothing checked it exits having removed nothing. Sizes are measured in the background and fill in as they land; they count allocated blocks, count a file reached through a second hard link once, never follow symlinks, and exclude nested registered worktrees, so a value is the space the removal actually returns. `~` marks a total that skipped an unreadable subtree. Detached worktrees can be checked alongside branch worktrees. Locked, prunable, missing, and inaccessible worktrees are shown with their state but cannot be checked. The confirmation names checked worktrees with uncommitted changes or initialized submodules before discarding their contents, and defaults to no. Removal itself is unchanged: `pre-remove` hooks run, branches are retained, each worktree and its size are named while Git removes it, the space reclaimed is reported in the outro, and removing the current worktree emits the primary path. The picker's measurements are handed to the removal, so `clean` never walks the same trees twice. `clean` supports human output only; use `remove` with explicit branches for scripted removal. A shell whose integration predates `clean` needs one `pando install` re-run before the wrapper will `cd` out of a worktree `clean` removed.

Use `pando pr create --base <branch>` (JSON `input.base`) to override the topic's default base for one request. The base branch's upstream remote selects the base repository; without a remote upstream, Pando uses the head's planned remote. A real run checks for the exact `refs/heads/<base>` at that remote's fetch URL before pushing the head or creating the PR. The head repository comes from its remote's push URL, which can point to a fork. A missing branch (`pr.base_unpublished`) and an unsuccessful check (`pr.base_verification_failed`) both stop publication. Pando never fetches or pushes the base. `--dry-run` is an offline preview: it shows the chosen base and its source without contacting Git remotes or the forge. JSON previews report `base_publication_checked: false`.

`pando pr create` requires `pr.generation.command` only when `--title` or `--description` is omitted. Supplying both explicit values bypasses generator configuration and trust checks. Missing generator configuration is rejected before any dirty-worktree commit, skip, or yolo handling. Generator stdout and stderr are independently bounded at 64 KiB, and overflow fails before push or provider creation. An existing upstream chooses the remote but never substitutes its branch name for the local topic being published. The PR provider defaults to `auto`: GitHub remotes use `gh`, while other forge hosts use a matching `tea` login for Gitea or Forgejo. Set `pr.provider` to `github` or `tea` in global, shared, or local configuration to override detection; local wins over shared, then global. The Tea adapter represents draft PRs with the server-default `WIP:` title prefix for compatibility across Tea versions. Both PR creation and merge prefer the explicit target (`--base` or `--into`), then the recorded parent, then `worktrees.target-branch`. If none is set, they fall back to the local branch named by `origin/HEAD`, then local `main`, then local `master`. A missing or incomplete parent record fails with guidance to override or unset it rather than silently targeting another branch. If the parent was squash-merged on the forge but still exists locally, use `pando merge --into <target>` to select the branch it landed in.

`pando merge [--into <branch>] [--no-rebase] [--no-remove] [--no-squash] [--yolo]` integrates the current clean topic into the target branch using `git merge --ff-only`, in whichever registered worktree has that branch checked out, and lands you there after cleanup. When the target is checked out nowhere, or its worktree is dirty, locked, or missing, it stops before any change with an error naming where the target came from, the primary worktree's branch, and the recovery steps; it never creates or switches a worktree for you. It never fetches a target. A diverged topic rebases by default. `--yolo` stages every local change and, when squashing (the default), incorporates it directly into the generated squash commit, so only the squash generator runs. With `--no-squash`, it instead runs the equivalent of `pando commit --stage-all`, using the configured commit-message generator. It is available only with human output and cannot be combined with `--dry-run`. Phase-specific `pre-merge` and `pre-remove` hooks run at their lifecycle boundaries. The journal pins recovery state through conflicts and cleanup retries, and a per-topic lease rejects overlapping execution as `merge.busy`. Retry recognizes an already-completed fast-forward without rerunning validated hooks; source or target drift fails as `merge.stale_plan` instead of replanning.

After integration, Pando re-points the landed topic's direct children to the target branch, even with `--no-remove`, so a child of a squash-merged topic can replay only its own changes. Re-pointing never moves a valid replay boundary backward, even if the parent was rewound. Pando refuses to merge into a recorded child or deeper descendant (`merge.target_descendant`); choose a target outside the topic's descendants to avoid creating a cycle. Pando serializes the final cycle check, fast-forward, and parent rewrites across worktrees in the same repository. If another Pando operation holds that lease, a merge returns `merge.busy` before fast-forwarding. Contention or a write failure during cleanup of an already-landed merge returns `merge.cleanup_failed` and retains the topic. Resolve the blocker and repeat the original command to finish cleanup without integrating again. Native Git does not honor Pando's advisory lease.

### Squashing

By default `merge` collapses the topic into a single commit before it fast-forwards, after any rebase, and writes that commit's message with a configured generator. A topic that is already one commit is left alone, message included. `--no-squash` merges the commits as they are, and `merge.squash: false` makes that the default. Because the squash runs after the rebase, the generator only ever sees the topic's own replayed changes, never the target's.

In human mode the generated message is printed on the rail before the collapse runs, styled the way `pando commit` renders its own generated message. Git's commit transcript for the squash is not echoed, since the message and the fast-forward's diffstat already cover it.

The message comes from `merge.generation.command`, falling back to `commit.generation.command` so one configured generator serves both. `merge.generation.template` overrides the built-in prompt and receives `branch`, `target`, `repo`, `commit_count`, `commits` (the full messages being collapsed), `git_diff`, and `git_diff_stat`, all scoped to the range between the target and the topic. Squashing a multi-commit topic with no generator configured is an error naming both fixes rather than a silent fall-through.

`merge.squash` and `merge.generation` are legal in all three configuration layers, resolving local over shared over global. A generator that comes from committed `.pando.yaml` needs approval before it runs: check it with `pando trust merge-status` and grant it with `pando trust merge-approve`.

```yaml
merge:
  squash: true
  generation:
    command: my-message-generator
```

`merge` also works from the primary worktree when a topic branch is checked out there directly rather than in a linked worktree. It rebases as usual, switches the primary worktree to the target branch for the fast-forward, and keeps the topic branch. There is nothing to remove, so `pre-remove` hooks do not run and no destination is written to stdout. If fast-forwarding fails after the switch, repeat the original command in that primary worktree. The retry reuses validation only if the source, target, and checkout match the journal. Starting a new merge on the target branch still fails.

## Context queries

Every successful `get` command writes exactly one value and a newline:

```sh
branch=$(pando get branch)
slug=$(pando get slug)
path=$(pando get worktree-path)
main=$(pando get primary-worktree-path)
root=$(pando get worktree-root)
port=$(pando get port)
```

- `branch` — full named branch of the containing worktree;
- `slug` — lowercase branch name with runs of characters outside `[a-z0-9]` replaced by `-` and trimmed at both ends;
- `worktree-path` — resolved absolute containing worktree root;
- `primary-worktree-path` — resolved absolute primary worktree path;
- `worktree-root` — resolved absolute effective configured creation root;
- `port` — deterministic branch-only port in `10000..=19999`, compatible with Worktrunk v0.66.0.

Queries work from nested directories. Branch-dependent properties fail in detached worktrees, and `worktree-root` fails when no root is configured.

## Listing

```sh
pando list
```

The aligned table shows `BRANCH`, `LAST COMMIT AT`, and `PATH`, plus the current `*` marker, dirty state, and exceptional detached, bare, locked, prunable, missing, inaccessible, or unknown states. Once a full parent path is shown, consecutive descendant rows reuse it as an anchor and render the shared prefix as `.../`. Last-commit values use each HEAD commit's committer timestamp in local `YYYY-MM-DD HH:MM` form, or `unknown` when metadata is unavailable. The active branch, last-commit, or path sort has a direction arrow; Git order is named in the heading. Human ordering follows `worktrees.default-sort`, while structured JSON always preserves Git's discovery order.

```sh
pando list --branches
```

`pando list --branches` (or `-b`) lists local branches (`refs/heads`) instead of worktrees, so a branch that has never been checked out anywhere is still visible. Remote-tracking branches never appear and no fetch happens. The `PATH` cell is blank for a branch with no worktree, and an unattached branch shows no condition marker — there is no working tree to call clean or dirty. Detached and bare worktrees have no branch and so are absent from this view; it is not a superset of `pando list`. `pando list --branches --output json` emits a distinct `branches` payload, always in `for-each-ref` order.

## `pd` short name

`just install` creates `pd` as a relative symlink beside the installed `pando` binary, and the generated zsh integration defines a matching `pd` wrapper function and registers completion for it. Both names dispatch through the same binary and behave identically, so `pd switch` and `pando switch` are interchangeable.

## Development

With [Nix](https://nixos.org/) and [devenv](https://devenv.sh/) installed, enter the pinned development environment and install the repository's pre-commit hooks:

```sh
devenv shell
just install-hooks
```

Alternatively, install [Rust](https://www.rust-lang.org/tools/install), [just](https://github.com/casey/just), and [prek](https://prek.j178.dev/installation/) directly. The pre-commit and pre-push hooks always check formatting and linting with the same commands used by CI, even when no Rust files change. Pre-push also runs the test suite.

Run the complete checks with devenv:

```sh
devenv test
```

Or run the underlying recipes directly:

```sh
just lint
just test
```

Behavioral tests use real temporary Git repositories, pseudo-terminals, isolated shell homes, and zsh where available.

## License

MIT
