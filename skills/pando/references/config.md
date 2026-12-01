# Config format — three-layer YAML

All three files are strict YAML (`deny_unknown_fields` on every struct):
malformed files, duplicate/unknown keys, wrong types, empty `command`
strings, and empty `name` strings are all hard errors with file context.

| Layer | Path | Can set placement (`worktrees.root`) | Can set `worktrees.default-sort` | Can set `worktrees.base` and `worktrees.include` | Can set `install.command` | Can set hooks | Can set `commit.generation.*` | Can set `merge.*` | Can set `pr.*` |
|---|---|---|---|---|---|---|---|---|---|
| Global | `${XDG_CONFIG_HOME:-$HOME/.config}/pando/config.yaml` | yes | yes | yes | yes | **no** | yes | yes | yes |
| Shared | `.pando.yaml` in the **invoking** worktree | **no** (only `target-branch`, `base`, and `include`) | **no** | yes | **no** | yes | yes (untrusted, needs `pando trust commit-approve`) | yes (untrusted, needs `pando trust merge-approve`) | yes |
| Local | `.pando.local.yaml` in the **primary** worktree | yes | yes | yes | **no** | yes | yes | yes | yes |

`pando install` adds a commented scaffold to the global YAML file. It
never enables a setting or edits existing user configuration. The scaffold is
idempotent and documents the required placement root, the optional target
branch fallback, and the optional PR metadata generator. Guided installation
also saves the selected interactive agent command in its own managed block:

```yaml
# >>> pando guided installer >>>
install:
  command: pi
# <<< pando guided installer <<<
```

`install.command` is global-only, must not be empty, and is offered as the
first choice on the next `pando install`. Pando invokes it through `/bin/sh -c`
and appends the guided configuration prompt as one quoted positional argument,
so the value may include ordinary agent flags. Commands with shell operators
must include one `{prompt}` placeholder at the intended argument position.
Preserve the marker block.

## 1. Global placement

```yaml
# ${XDG_CONFIG_HOME:-$HOME/.config}/pando/config.yaml
worktrees:
  root: ../worktrees
  default-sort: last-commit-at
```

`default-sort` accepts only `git`, `branch`, `last-commit-at`, or `path`.
It controls the initial human `list` and interactive `switch` order, defaults
to `git` when omitted, and never changes structured JSON ordering. Absolute
roots are used directly; relative roots are anchored at Git's
**primary** worktree, never the current nested/linked worktree. No
configured root at all is an error (across all layers) when `switch` needs
to create a worktree.

May also set the commit generator globally:

```yaml
commit:
  generation:
    command: pi --no-session --no-tools
```

May also set the merge squash policy and its message generator:

```yaml
merge:
  # Collapse the topic into one commit before merging. Defaults to true.
  squash: true
  generation:
    # Falls back to commit.generation.command when omitted.
    command: pi --no-session --no-tools
```

For PR creation, `pr.generation.command` is required only when the title or
description is omitted. Supplying both values explicitly bypasses this
configuration. `pando install` includes this as commented guidance:

```yaml
# pr:
#   # auto, github, or tea
#   provider: auto
#   generation:
#     command: pi --no-session --no-tools
```

## 2. Shared project setup

```yaml
# .pando.yaml (committed; read from the invoking worktree)
hooks:
  post-create:
    - name: Install dependencies
      command: npm install
    - command: echo "PORT=$(pando get port)" > .env.local
```

Each hook step runs sequentially from the new worktree root through
`/bin/sh -c`, inherits the ordinary environment/`PATH`, stops at the first
failure, and streams stdout+stderr to the CLI's stderr. If a hook invokes
`pando` itself, the binary must be on `PATH`.

Hook phase keys: `post-create`, `pre-merge`, `pre-remove`.

May contribute a commit-generation template (untrusted — needs approval if
it wins):

```yaml
commit:
  generation:
    template: "Use this repository's established commit style."
```

May also set the merge target branch (the only placement-adjacent key
available at this layer):

```yaml
worktrees:
  target-branch: main
```

`target-branch` supplies the target for `pando merge` and PR creation when
neither an explicit argument nor a recorded parent applies. When it is
omitted, those operations fall back to the local branch pointed to by
`origin/HEAD`, then local `main`, then local `master`. The local config value
wins over shared, then global. Parent records live in Git branch config,
not in these Pando configuration layers.

May also set where new branches are cut from, which, like `target-branch`,
is legal in all three layers:

```yaml
worktrees:
  base: fresh
```

## New-branch base

`worktrees.base` accepts only `head` or `fresh`; anything else is a hard
error naming the file. It resolves local, then shared, then global, and
defaults to `head`.

| Value | Where a genuinely new branch starts |
|---|---|
| `head` (default) | The invoking worktree's committed `HEAD` — today's behavior |
| `fresh` | The remote-tracking ref of `target-branch`, or of the branch named by the remote's `origin/HEAD` when no target branch is set |

`fresh` reads local refs only. If neither `target-branch` nor `origin/HEAD`
names a branch, or the resolved `origin/<branch>` was never fetched into the
clone, creation fails with guidance (`git fetch`,
`git remote set-head origin -a`, or configure `target-branch`) rather than
branching from the wrong point. `pando switch --fetch` and
`pando create --fetch` refresh exactly that one base ref first; see
`commands/switch.md`. The base only changes the start point of a genuinely
new branch — resolution of existing worktrees, local branches, and remote
matches is unchanged.

## Copying ignored files with `.worktreeinclude`

When `switch` or `create` makes a new worktree, Pando copies the files a
`.worktreeinclude` in the **invoking** worktree selects. The file uses
gitignore syntax, and only untracked files that Git also ignores are copied,
so tracked files are never duplicated:

```gitignore
# .worktreeinclude
.env*
config/local.yaml
```

The copy runs after the worktree is created and before post-create hooks, so
hooks such as `npm install` see the copied files. Files that already exist in
the new worktree are never overwritten, and symbolic links are recreated
rather than followed. Copying is not hook execution and needs no trust
approval. Without a `.worktreeinclude` nothing happens. Plain selected files are copied as before. A selected wholly ignored directory is cloned as a single copy-on-write unit on macOS when the destination volume supports cloning; otherwise it is skipped and reported as `clone_unsupported` (never byte-copied). Tracked-containing directories continue to be included file by file. Nested repositories are excluded.

It is on by default. `worktrees.include: false` turns it off; the key is
legal in all three layers and resolves local, then shared, then global:

```yaml
worktrees:
  include: false
```

## 3. Personal per-clone overlay

```yaml
# .pando.local.yaml (in the primary worktree)
worktrees:
  root: /Volumes/fast/worktrees
  default-sort: path
hooks:
  post-create:
    - name: Personal editor setup
      command: ./scripts/configure-editor.sh
```

**Must be Git-ignored**, or `EffectiveConfig::load` hard-errors:

```gitignore
/.pando.local.yaml
```

May also contribute a generator command:

```yaml
commit:
  generation:
    command: my-local-generator
```

If a configured root lands inside the primary checkout (e.g.
`root: .worktrees`), that destination must also be Git-ignored before
creation:

```gitignore
/.worktrees/
```

## Pull-request provider

`pr.provider` accepts `auto` (the default), `github`, or `tea` in every layer. It resolves local, then shared, then global. `auto` selects `gh` for a github.com base remote. Other hosts select `tea` only when `tea login list --output json` contains a login whose HTTP or SSH host matches the remote.

```yaml
pr:
  provider: auto
```

Use an explicit value to enforce the expected forge and fail when the remote host does not match. The `github` adapter requires `gh auth login`. The `tea` adapter requires a configured `tea login` for the Gitea or Forgejo instance.

## Pull-request templates

`pr.pull-request-template` is a body-template value, separate from the
`pr.generation.template` prompt. Its precedence is local configuration,
shared project configuration, the committed repository template, then global
configuration. Repository lookup prefers `.github/pull_request_template.md`,
then `.github/PULL_REQUEST_TEMPLATE.md` (with root-level casing fallbacks),
and reads only from committed `HEAD`. The resolved value is exposed to the
MiniJinja prompt as `pull_request_template`; a custom generation prompt must
place it explicitly, while the built-in prompt always includes it.

```yaml
pr:
  pull-request-template: |
    ## Summary
    ## Testing
```

## Layering rules

- **Hooks**: shared (`.pando.yaml`) steps run before local
  (`.pando.local.yaml`) steps, concatenated per phase.
- **Root**: local root overrides global root. There is no intermediate
  "shared root" — the shared file cannot set `worktrees.root` at all, only
  `worktrees.target-branch`, `worktrees.base`, and `worktrees.include`.
- **Base, target branch, and include** (`worktrees.base`,
  `worktrees.target-branch`, `worktrees.include`, each resolving
  independently): local, then shared, then global. `worktrees.include`
  defaults to `true`.
- **Default sort**: the ignored local value overrides the global value. The
  committed shared file cannot set this personal interface preference.
- **Commit generation** (`command` and `template` resolve independently):
  local, then shared, then global; the first layer that sets the value wins.
- **Merge squash and generation** (`merge.squash`, `merge.generation.command`,
  `merge.generation.template`, each resolving independently): local, then
  shared, then global. `merge.squash` defaults to `true`.
  `merge.generation.command` falls back to the resolved
  `commit.generation.command` when no layer sets it.
- **PR provider**: local, then shared, then global, defaulting to `auto`.

## Commit-generation MiniJinja template

Available variables: `git_diff`, `git_diff_stat`, `branch`, `repo`,
`recent_commits` (up to ten newest subjects). See
`commands/commit.md` for the full behavior and a worked template.

## Squash-generation MiniJinja template

`merge.generation.template` is a separate prompt with its own variables, all
scoped to the range between the target branch and the topic's `HEAD`:
`branch`, `target`, `repo`, `commit_count`, `commits` (the full messages of
the commits being collapsed, oldest first), `git_diff`, and `git_diff_stat`.
The built-in prompt asks for a conventional-commit message describing the
branch as one coherent change. See `commands/lifecycle.md`.
