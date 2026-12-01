# `list`, `switch`, `create`, `get` — navigation

**Never create or switch worktrees with raw `git worktree add` /
`git checkout -b`.** Use `pando switch` or `pando create` so branch
resolution, the configured root, and post-create hooks/trust all apply.

## `pando list`

```
Usage: pando list [OPTIONS]
```

No positional args, no subcommands. Prints aligned `BRANCH`, `LAST COMMIT AT`,
and `PATH` columns with the current `*` marker, dirty state, and exceptional
detached, bare, locked, prunable, missing, inaccessible, or unknown states.
Once a full parent path is shown, consecutive descendant rows reuse it as an
anchor and render the shared prefix as `.../`. The timestamp is the HEAD commit's committer time, rendered in local
`YYYY-MM-DD HH:MM` form or as `unknown`. Human output starts in the configured
Git, branch A-Z, last-commit newest-first, or path A-Z order and marks the
active order in its heading or column header.

Both JSON modes are supported; agents use versioned request mode.

```sh
pando list
```

### `pando list -b` / `pando list --branches`

Lists local branches (`refs/heads`) instead of worktrees — including a
branch that has never been checked out anywhere. Remote-tracking branches
are never listed and no fetch happens. Each row shows the branch name, the
tip commit's committer timestamp, and the worktree path where the branch is
checked out; the `PATH` cell is blank for a branch with no worktree. A
checked-out branch keeps its current `*` and dirty markers; an unattached
branch shows no condition marker, since there is no working tree to
inspect. Detached and bare worktrees have no branch and so never appear in
this view — it is not a superset of `pando list`. Sorting behaves as it
does for worktrees, with unattached branches ordering last under path sort.

```sh
pando list --branches
```

## `pando switch [BRANCH]`

```
Usage: pando switch [OPTIONS] [BRANCH]
```

| Arg | Required | Purpose |
|---|---|---|
| `[BRANCH]` | no | Branch to switch to; omit for the interactive picker |

| Flag | Purpose |
|---|---|
| `-b`, `--branches` | Open the picker in branch view |
| `--from <REF>` | Start a genuinely new branch at this ref; requires `BRANCH` |
| `--fetch` | Refresh the resolved base ref before creating a genuinely new branch |
| `--dry-run` | Validate and preview without mutation |

The global `--verbose` flag disables animated progress and writes nested phase and Git subprocess timings to stderr. It can appear before or after the subcommand, for example `pd switch main --verbose`.

The binary writes **only** the successful destination path to stdout, with a
trailing newline. Prompts, warnings, hook output, and explicitly enabled verbose diagnostics go to stderr. This is
load-bearing: the installed zsh function captures stdout and `cd`s to it.

Picker behavior: lists navigable worktrees with the same branch,
last-commit, and path columns, including the anchored `.../` path abbreviation
used by human `pando list` output. It starts in `worktrees.default-sort`, defaults
to the current worktree, and ends with "Create or switch branch…". Ctrl-S
cycles Git order, branch A-Z, last commit newest-first, and path A-Z for the
current invocation only. Re-sorting preserves the active filter and selected
worktree identity; the create action stays pinned last. Escape cancels
without changing directory.

`pando switch -b` / `pando switch --branches` opens the picker in
branch view instead of worktree view — the same columns as `pando list
--branches`, with the heading and no-matches hint reading "branch" instead
of "worktree". The flag only sets the picker's initial view: `pando
switch -b <branch>` behaves exactly like `pando switch <branch>` since
no picker opens. Inside the picker, Ctrl-B toggles between worktree view and
branch view for the current invocation only — nothing is persisted, and
there is no configuration key for the default view. Toggling never touches
Git, preserves the typed filter, and keeps the highlighted selection
whenever it exists in both views (a checked-out branch is the same choice
either way); otherwise the selection falls back to the top of the list.
Selecting an already-checked-out branch navigates to its worktree exactly as
worktree view does. Selecting a branch with no worktree creates one for it
through the same resolver `pando switch <branch>` uses, including the
post-create hook trust prompt — no new switching or creation path is
introduced.

```zsh
pando switch --branches
```

Branch resolution order (no implicit fetch):

1. existing registered worktree for an exact local branch
2. existing local branch → create a worktree for it
3. single already-fetched remote branch of the same name → create a local
   tracking branch
4. multiple matching remotes → prompt which to use
5. genuinely new branch → confirm creation

New branches start where `worktrees.base` says (see `../config.md`). Under
the default `head` that is the invoking worktree's committed `HEAD`
(including detached HEAD); under `fresh` it is the remote-tracking ref of
the configured `target-branch`, or of the branch named by the remote's
`origin/HEAD` when no target branch is set. The confirmation, the `create`
announcement, and both dry runs name the resolved base and its commit, for
example `from branch "origin/main" at <commit>`.

`--from <REF>` overrides `worktrees.base` for a genuinely new branch.
An existing remote-tracking branch wins over a same-named local branch or
tag. Both `<remote>/<branch>` and `refs/remotes/<remote>/<branch>` require a
configured remote. An orphaned tracking ref returns `switch.base_unavailable`
or `create.base_unavailable` rather than selecting a same-named local branch.
Use `refs/heads/<branch>` to explicitly select that local branch. Without a matching tracking ref, an
exact local branch wins over a same-named tag. Pando otherwise accepts any Git
revision that resolves to a commit, such as an annotated tag, a commit ID,
`HEAD`, or `HEAD~1`. Only an unresolved `<remote>/<branch>` on a configured
remote is treated as unfetched. When configured remote names overlap, the
longest match wins. With `--from`, `switch` requires a branch argument; it
does not open the picker. Both commands complete local branches and
remote-qualified branch names for `--from`.

Only a local branch selected with `--from` becomes the **parent branch** of a
new topic. After creation (and any requested description), Pando writes
`branch.<topic>.pando-parent-tip` with the pinned start commit, then
`branch.<topic>.pando-parent` with the parent's name. These are
repository-local Git config keys, separate from Git upstreams. Git moves both
keys when you rename the topic with `git branch -m` and removes them when you
delete it with `git branch -D`. The human rail announces the recorded parent
on stderr; it becomes the default for `merge` and `pr create`. Use `--into` or
`--base` to override it, respectively.

Nothing is fetched implicitly. `--fetch` refreshes only the selected
remote-tracking ref, after any required post-create hook approval. It
works with `--from <remote>/<branch>` regardless of the configured base
mode, or with the default start selected by `worktrees.base: fresh` when
`--from` is omitted. Local branches and revisions passed to `--from` are
never fetched. A remote-tracking start on a configured remote that has not
been fetched is an error with guidance to use `--fetch`. Human mode shows
timed progress for the fetch after any required approval. Dry runs use the current
local commit and report the fetch without attempting it.

Staged/unstaged/untracked changes stay in the source
worktree and only produce a warning — they are never copied. Created
worktrees use the full branch name below the configured root
(`feature/login` → `<root>/feature/login`). Existing destinations and broken
registered worktrees are rejected; the tool never adopts, repairs, prunes,
moves, backs up, or deletes them. Bare repositories can switch among
existing linked worktrees but cannot create new ones.

Both JSON modes are supported; agents use versioned request mode.

```zsh
pando switch feature/login
pando switch
```

## `pando create <BRANCH>`

```
Usage: pando create [OPTIONS] <BRANCH>
```

| Arg | Required | Purpose |
|---|---|---|
| `<BRANCH>` | yes | Branch to create a worktree for; there is no picker |

| Flag | Purpose |
|---|---|
| `--from <REF>` | Start a genuinely new branch at this ref |
| `--fetch` | Refresh the resolved base ref before creating a genuinely new branch |
| `--dry-run` | Validate and preview without mutation |

Same resolution, destination, stdout contract, and post-create hooks as
`switch`, with two differences:

- step 5 does **not** confirm. The branch, start point, and destination are
  reported on stderr and creation proceeds, so `create` works without a
  terminal.
- an already-registered branch is a hard error instead of being entered. Use
  `switch` to enter one.

Post-create hook approval is unchanged: untrusted hooks still require an
interactive human, and `create` fails rather than running them unattended.

`--dry-run` previews the destination and the resolved base without creating
anything, refuses an already-registered branch, and reports a requested
`--fetch` as something it would have done.

With no post-create commands configured, the terminal rail closes with a
single `Created worktree` outro that keeps its elapsed suffix. With hooks,
that line stays a mid-rail step and `Post-create setup complete` closes the
sequence instead. Only the destination path reaches stdout either way.

Both JSON modes are supported; agents use versioned request mode. This is
the one machine entry point permitted to create a genuinely new branch
unattended. `switch` still answers `switch.approval_required`.

Versioned create requests may include an optional `input.description` string:

```sh
printf '%s\n' '{"schema_version":1,"input":{"branch":"feature/login","description":"Add the login flow"}}' \
  | pando create --input-output json
```

Pando stores the exact string in repository-local Git configuration as
`branch.<name>.description` after worktree creation and before post-create
hooks. It applies to genuinely new branches, existing unattached local
branches, and newly created tracking branches, replacing an existing
branch description when supplied. Omitting the field leaves existing
configuration unchanged. The field is request-only; human argv and
`--output json` mode have no description flag.

Dry runs add an unattempted `set_branch_description` effect without changing
configuration. A real write reports the effect as completed. If Git rejects
the configuration update after the worktree is created,
`create.description_failed` preserves the worktree, reports the partial
effects, and returns an executable `git.set_branch_description` recovery
step. Pando does not roll back a created worktree or branch.

```zsh
pando create feature/login
```

## `pando get <PROPERTY>`

```
Usage: pando get [OPTIONS] <PROPERTY>
```

`<PROPERTY>` is required, one of:

| Value | Meaning |
|---|---|
| `branch` | Full name of the branch checked out in the containing worktree |
| `slug` | Lowercase branch name with runs of characters outside `[a-z0-9]` replaced by `-` and trimmed at both ends |
| `port` | Deterministic branch-only port in `10000..=19999` (pinned `SipHasher13`, compatible with Worktrunk v0.66.0 — golden values are asserted in tests; treat as a compatibility contract) |
| `worktree-path` | Resolved absolute path of the containing worktree |
| `primary-worktree-path` | Resolved absolute path of the primary worktree |
| `worktree-root` | Resolved absolute effective configured creation root |

Each successful call writes exactly one value plus a trailing newline.
Branch-dependent properties fail in detached worktrees; `worktree-root`
fails when no root is configured. Works from nested directories.

Both JSON modes are supported; agents use versioned request mode.

```sh
branch=$(pando get branch)
slug=$(pando get slug)
path=$(pando get worktree-path)
primary=$(pando get primary-worktree-path)
root=$(pando get worktree-root)
port=$(pando get port)
```

A common use is inside a `post-create` hook (see `../config.md`):

```sh
echo "PORT=$(pando get port)" > .env.local
```

## Structured JSON contract

Agents use `--input-output json`. `list` accepts `{"schema_version":1,"request_id":"…"}` with omitted `input`, or an empty `input` object. `get` requires `input.property`; JSON names are `branch`, `slug`, `port`, `worktree_path`, `primary_worktree_path`, and `worktree_root`. `switch` accepts `input.branch`, `input.remote`, `input.from`, `input.fetch`, and `input.dry_run`. `create` accepts those fields plus optional `input.description`; `input.branch` is required (`create.branch_required`) and its error codes are namespaced `create.*`. Request mode rejects simultaneous command arguments or flags.

Responses identify as `list`, `get`, `switch`, or `create`; paths are UTF-8/base64 tagged objects. JSON help derives the `list` and `get` result schemas and their error catalogs from the same typed query contracts used at runtime. Every structured `list` worktree and `switch.selection_required` choice includes nullable `last_commit_at`, an RFC 3339 HEAD committer timestamp with an explicit offset. These arrays retain Git discovery order under every personal default sort. A systemic metadata failure leaves timestamps null and adds one bounded diagnostic without ordinary stderr. Switch may return an existing destination, a creation plan, or typed selection/remote/approval errors with retry context. A registered worktree whose post-create setup is incomplete returns `switch.setup_incomplete`, no successful destination result, and a human-only `switch.recover_setup` next step identifying that worktree; human switching retains its retry/enter/complete recovery menu. Create returns a `created` or `creation_plan` result carrying `kind`, `start_point`, a `base_ref` when the start is remote-tracking, `from` when supplied, and both `create_branch` and `create_worktree` effects for a genuinely new branch, or fails with `create.branch_registered` plus a `switch` next step. `input.description` adds a `set_branch_description` effect and may fail after creation with `create.description_failed`, which returns the completed creation effects and a `git.set_branch_description` recovery step. When the effective `worktrees.include` is true and the invoking worktree has a `.worktreeinclude`, creation adds a `copy_included_files` effect whose details name the `include_file`; on execution, `copied` counts copied files, `cloned` contains byte-safe relative directory paths cloned as copy-on-write units, and `skipped` reports directories with reason `clone_unsupported`, `destination_exists` (existing destination preserved), or `contains_worktree` (source contains a registered worktree). These skips produce a warning. A directory containing an embedded `.git` marker is omitted rather than copied because the atomic clone cannot filter nested repository data; Pando checks directory entries without opening leaf-file contents, after registered-worktree detection so that its explicit skip reason is preserved. Directories containing `pyvenv.cfg` or `CMakeCache.txt` are cloned but warn that they may reference the source worktree path. Publication refuses concurrent destination collisions without replacing them. Dry runs report all three detail fields as null. A copy/clone failure after creation is `switch.include_failed` / `create.include_failed`. `input.fetch` adds a `fetch_base_ref` effect naming the single refreshed ref; it is rejected as `switch.fetch_not_applicable` / `create.fetch_not_applicable` when the start is not remote-tracking or when the destination branch is not genuinely new, and an unresolvable or never-fetched base is `switch.base_unavailable` / `create.base_unavailable`. `switch.from_not_applicable` / `create.from_not_applicable` refuse `from` for existing branches. `switch.from_not_applicable` also covers a `from` request without a branch name. A switch dry run with `from` includes the requested `from`, the pinned `start_point`, and `base_ref` for a remote-tracking start. A moved source is `switch.plan_stale` / `create.plan_stale`. Dry runs perform no creation, configuration, or hooks and report unattempted effects. When a parent is selected, switch and create creation results include `parent` alongside `from`, and the `record_parent` effect has details `{branch, parent, tip}`. Dry runs leave the effect unattempted. A parent-record failure reports `switch.parent_record_failed` or `create.parent_record_failed` and preserves the worktree. The `git.set_branch_parent` recovery action writes both keys in order and is offered if the checked write failed. If another Pando operation holds the lineage lease or the fresh lineage could not be verified, inspect it before writing a parent manually; no config write is offered. If post-create hooks were pending, setup remains incomplete; reconcile the record before recovering setup. Exact-leaf `--help --output json` returns runtime request, response, and operation-result schemas plus the complete switch/create error and action catalogs. Switch and create help also expose `effect_detail_schemas.record_parent` and `effect_detail_schemas.copy_included_files`, including the stable `skipped[].reason` enum (`clone_unsupported`, `destination_exists`, `contains_worktree`). JSON writes one document to stdout and no ordinary stderr unless `--verbose` explicitly enables diagnostics; every `status:"error"` response exits nonzero.

`pando list --branches --output json` emits a distinct payload: `result.branches` (not `result.worktrees`), each record carrying `branch`, `head`, nullable `last_commit_at`, nullable `path`, nullable `condition`, and `current`; `path`/`condition` are `null` for a branch with no worktree. `result.summary` reports `total`, `checked_out`, and `dirty`. Branch records are always in `for-each-ref` order — never the caller's personal default sort — regardless of `input-output` mode. `pando list --output json` without `--branches` is unchanged.
