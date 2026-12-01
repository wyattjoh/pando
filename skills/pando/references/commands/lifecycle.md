# `remove`, `clean`, `merge` — topic worktree lifecycle

**Never use raw `git worktree remove` or `git merge`/`git rebase` for these
operations.** `pando remove` keeps the local branch ref and runs
`pre-remove` hooks; `pando clean` is its interactive front end;
`pando merge` resolves the target branch, runs `pre-merge` hooks, and is crash-recoverable across
invocations — a plain `git merge` skips all of that.

## `pando remove [OPTIONS] [BRANCHES...]`

```
Usage: pando remove [OPTIONS] [BRANCHES]...
```

| Flag/Arg | Purpose |
|---|---|
| `[BRANCHES]...` | Variadic; selects registered topic worktrees to remove. Omit to remove the current topic |
| `--force` | Authorize removal of dirty worktrees or initialized submodules; required in JSON/noninteractive mode, offered as a default-no confirmation in interactive human mode |

Removes registered topic worktrees but **never** deletes their local branch
refs. When the current worktree is among the removed targets, stdout contains
only the primary worktree's byte-preserving path plus a trailing newline, so
the zsh wrapper can `cd` there. Removing only other worktrees emits no stdout
destination.

Human runs measure every target in one timed step before mutating, then show a
timed step per removal naming the worktree and how much data is going, and
close with the total reclaimed up to the displayed upper bound. Shared clone or
reflink blocks count in every tree, so every displayed size and total is an
upper bound, not a promise of reclaimed space. Sizes count allocated blocks,
count a hard-linked file once, never follow symlinks, and exclude nested
registered worktrees; `~` marks a total that skipped an unreadable subtree. JSON removal
measures nothing and its contract is unchanged.

Both JSON modes are supported; agents use versioned request mode.

```sh
pando remove                          # (inferred) removes the current topic
pando remove --force feature/login    # (inferred) force-remove a dirty topic
```
No literal example ships in README.md for `remove` — only prose describing
the flags and no-argument behavior; the invocations above combine the
documented flag/positional spellings and are marked **(inferred)**.

## `pando clean [--dry-run]`

```
Usage: pando clean [OPTIONS]
```

| Flag | Purpose |
|---|---|
| `--dry-run` | Open the picker and confirmation as usual, then print the plan instead of mutating |

An interactive multi-select front end over the same removal `pando remove`
performs: same `pre-remove` hooks, same branch retention, same destination on
stdout when the current worktree is among the targets. Human output only —
`--output json` is a hard error, because agents should call `remove` with
explicit branch names instead.

The picker lists every registered worktree except the primary, with a `SIZE`
column giving an upper bound on the disk its removal may reclaim (`up to` each
value). Sizes are measured in the
background and appear as they land; they count allocated blocks, count a file
reached through a second hard link once, never follow symlinks, and exclude
any nested registered worktree, so shared clone or reflink blocks count in every tree and each value is an
upper bound, not the space the removal will necessarily reclaim. `~` marks a total that skipped an unreadable subtree.

Each row carries one state glyph — `◼` checked, `◻` unchecked, `✕` not
removable — and the cursor rides the rail as `❯`, so both stay legible with
color disabled.

| Key | Action |
|---|---|
| `↑`/`↓` | Move the cursor |
| `Space` | Toggle the highlighted worktree |
| `Ctrl-A` | Toggle every worktree matching the current filter |
| `Ctrl-S` | Cycle Git order, branch A-Z, last commit newest-first, path A-Z, size largest-first. Size ordering is recomputed only on this key, never as a background measurement lands |
| *(typing)* | Filter by branch, state, or path |
| `Enter` | Remove the checked worktrees; with none checked it exits without removing anything |
| `Esc`/`Ctrl-C` | Cancel |

Detached worktrees can be checked and are identified by path, so multiple
detached worktrees remain distinct. Locked, prunable, missing, and inaccessible
worktrees are listed with their state but cannot be checked. Worktrees with
uncommitted changes or initialized submodules can be checked; the confirmation
names every affected worktree before discarding its contents, and defaults to
"no". Force authorization applies only to those named paths, not the entire batch.

Removal then reports a timed step per worktree naming its size as `up to`, and
the outro reports the total reclaimed up to its displayed upper bound. The picker's measurements are handed to the
removal, so `clean` never walks the same trees twice. Removal is fail-fast, so
a batch that stops partway reports each target as removed, failed, or not
attempted, and suggests rerunning.

```sh
pando clean            # (inferred) pick worktrees to remove
pando clean --dry-run  # (inferred) preview the same selection
```

## `pando merge [OPTIONS]`

```
Usage: pando merge [OPTIONS]
```

| Flag | Purpose |
|---|---|
| `--into <branch>` | Override the default target for this invocation with an existing local branch other than the topic |
| `--no-rebase` | Disable the default rebase when the topic has diverged from its target |
| `--no-remove` | Keep the topic worktree/branch after a successful merge |
| `--no-squash` | Merge the topic's commits as they are instead of collapsing them into one |
| `--yolo` | Stage every change and include it in the generated squash commit |

Integrates the current clean topic into the resolved target branch via
`git merge --ff-only`, run in whichever registered worktree has the target
checked out (the primary worktree or a linked one). A diverged
topic rebases onto the target by default. `--yolo` stages every local change
and, when squashing (the default), includes it directly in the generated
squash commit without invoking the commit generator. With `--no-squash`, it
runs the equivalent of `pando commit --stage-all` and continues only if that
configured-generator commit succeeds. It supports human output only and conflicts with `--dry-run`. Phase-specific
`pre-merge` and `pre-remove` hooks run at their lifecycle boundaries (see
`../config.md`).

### Squashing (default)

`merge` collapses the topic into one commit **after** any rebase and
**before** the fast-forward, and generates that commit's message. A topic that
is already a single commit is left untouched, message included. `--no-squash`
opts out for one invocation; `merge.squash: false` opts out by default.

The message generator resolves from `merge.generation.command`, falling back
to `commit.generation.command`. Squashing a multi-commit topic with neither
configured fails rather than merging unsquashed; JSON reports
`merge.squash_generator_missing`. A generator that comes from committed
`.pando.yaml` must be approved first (`pando trust merge-approve`); until then
JSON answers `merge.squash_approval_required`. Both refusals are **preflight**:
they happen before the journal, the rebase, and every other mutation, so a
blocked squash never leaves a rebased topic to recover. See `../config.md`
for the template variables.

The lifecycle journal pins `no_squash` alongside the other policy flags and
records the collapse, so a retry after a later failure never squashes twice.

### In-place merges from the primary worktree

`merge` also runs from the primary worktree when a topic branch is checked
out there directly, with no linked worktree of its own. It rebases as usual,
switches the primary worktree to the target branch for the fast-forward, and
**keeps** the topic branch. Nothing is removed, so
`pre-remove` hooks do not run, `--no-remove` has no additional effect, and no
destination is written to stdout. The plan/context reports `in_place: true`.
Starting a new merge with the target already checked out fails with
`merge.nothing_to_merge`. If an interrupted merge already switched this primary
worktree to the target, use `merge.retry` or repeat the original flags there.
Both validated branch tips must still match, and the checkout must name the
target, not just point to the same commit. If another worktree already has the
target checked out, the primary worktree cannot switch to it and the merge
fails with `merge.target_unavailable` (`problem: checked_out_elsewhere`).

### Target worktree

The fast-forward runs in the one registered worktree that has the target
branch checked out, and a removing merge writes that worktree's path as its
destination. The dry run reports it as `target_worktree` in the context and
names it in human output. Before any mutation, merge refuses with
`merge.target_unavailable` when that worktree cannot be used. The error's
context is typed:

```json
{
  "problem": "not_checked_out",
  "target_branch": "main",
  "target_source": "fallback",
  "primary_worktree": {"encoding": "utf8", "value": "/repo"},
  "primary_branch": "develop",
  "topic_worktree": {"encoding": "utf8", "value": "/repo-feature"},
  "target_worktrees": []
}
```

`problem` is one of `not_checked_out`, `ambiguous`, `checked_out_elsewhere`,
`dirty` (tracked changes; untracked files do not block), `locked`, or
`inaccessible`. `target_source` is `argument`, `parent`, `journal`, `local`, `shared`, `global`, or
`fallback`. Clients should tolerate additional values. When present, `parent_branch` reports the recorded parent even when `--into` selected a different target. `next_steps` offers `worktree.create_target`
(`pando switch <target>`) and `worktree.switch_primary` (`git switch
<target>` in the primary worktree) for a target checked out nowhere, and
`worktree.enter_target` for a dirty, locked, or conflicting one. Merge never
creates, switches, or cleans a target worktree itself.

Merge selects its target in this order: `--into`, the topic's recorded parent,
`worktrees.target-branch` (local, shared, then global config), then the local
branch pointed to by `origin/HEAD`, `main`, or `master`. A missing, remote-only,
or self `--into` target fails with `merge.invalid_target`.

A record with no pinned tip or no matching local parent fails with
`merge.parent_unavailable`, not a fallback. Use `--into <branch>` to bypass
the record for one merge, or follow the error's Git config commands to unset
it. Pando does not detect a parent squash-merged on the forge; if its local
branch still exists, use `--into <target>` to select the branch it landed in.

```yaml
# .pando.local.yaml, .pando.yaml, or global config.yaml
worktrees:
  target-branch: main
```

### Restacking

When the selected target is the recorded parent (including an explicit
`--into` naming that parent), Pando checks the recorded parent tip:

- If both branches still contain it, the ordinary rebase applies.
- If only the topic contains it, Pando restacks with
  `git rebase --onto <target> <recorded-tip>`, replaying only the topic's own
  commits. `--yolo` autostashes local edits during that rebase.
- If the topic does not contain it, `merge.parent_tip_diverged` refuses the
  merge before changing refs, worktrees, or the journal. Rebase manually,
  or correct or unset the record as directed by the error.

Choosing a different target uses the ordinary rebase, preserving unlanded
parent commits instead of dropping them. The human dry run names the restack
upstream; JSON reports it as `context.rebase_upstream` when present. The
pre-rebase squash count excludes the old parent commits. The journal pins the
upstream, original topic commit, and exact target commit even if the parent
record changes. After a conflict, stage the resolution and repeat the same
`pando merge` command so Pando can continue the pinned replay.

Pando uses Git's merge backend for restacks and disables `rebase.rebaseMerges`
and `rebase.updateRefs`: it replays a flat pick sequence without rewriting
other branches. It keeps commits that become empty so retry can verify one
commit per pick. These commits count toward squash and are kept with
`--no-squash`. Ordinary rebases still honor Git configuration. On a conflict
retry, Pando checks the reflog, the completed picks, the stopped commit, and the remaining picks
against the pinned replay. Stage the resolution without editing the replay
commands or running `git rebase --skip` or `git rebase --continue` yourself.

A moved target or an unverified replay returns `merge.stale_plan` rather than
landing unverified history. This includes changed picks, a missing reflog,
a replay finished outside Pando, and active state that Pando cannot verify
(for example, an older apply-backend restack, a non-pick todo, or a completed
pick with no resulting commit). An older V3 journal without replay evidence
still decodes, but an unvalidated restack needs manual reconciliation. V1
and V2 journals keep the ordinary rebase.

### Re-pointing children after landing

After a proven fast-forward and before removal, Pando re-points direct local
children of the landed topic to its target, including with `--no-remove` and
in-place merges. The journaled pre-rebase topic tip must be an ancestor of
the child to replace its recorded tip. If the recorded tip is already a
valid replay boundary, the replacement must also descend from it. A parent
rewind therefore cannot move the child's replay boundary backward. V1 and
V2 journals re-point names but do not refine tips.

A fresh merge or dry run to a recorded descendant of the topic (direct or
indirect) fails before journaling with `merge.target_descendant`: re-pointing
the child on that path would create a cycle. The read-only
`git.inspect_branch_parent` action shows the child's recorded parent; choose
an `--into` target outside the topic's descendants. If lineage changes during
execution and would create a cycle, the guard returns `merge.stale_plan`
before fast-forward or, if integration already happened, before cleanup.
Reconcile the lineage and repeat the original target and policy on a journaled
retry; changing `into` is still `merge.policy_conflict`.

`reparent_children` reports `details.children` as `{branch, from, to}` entries:
planned changes in a dry run, successful rewrites in an execution (including
a partially failed one). A write failure is `merge.cleanup_failed`; the topic
remains. Use `merge.retry` or repeat the same command and flags. The retry
skips children that already point away from the landed topic and does not
repeat integration.

### Retry and recovery

Crash-recoverable and safe to re-invoke: before its first Git mutation,
`merge` records the topic worktree/branch, target branch, and initial
rebase/squash/cleanup policy under Git's common state directory. A per-topic
lease returns `merge.busy` before hooks when another process already owns the
same lifecycle. A separate repository-wide lineage lease serializes the
final check, fast-forward, and reparenting with other Pando merges and parent
record writes. Contention before fast-forward returns `merge.busy`; if the
merge already landed, it returns `merge.cleanup_failed` without removing the
topic or its journal. Wait for the other operation and use `merge.retry`.
Pando approvals and configured hooks run outside the repository lease; native
Git commands do not honor it. A retry must repeat `--into` exactly, including
whether it was omitted; a mismatch returns `merge.policy_conflict`. A later
invocation resumes the pinned target and policy with source `journal`, even
if the parent record changes. If validation already succeeded, the retry
reuses the exact source and target checkpoint without rerunning the hooks.
It continues with the fast-forward, or with cleanup if integration already
completed. Source or target drift returns `merge.stale_plan` rather than
replanning.

Human mode prints the generated squash message on the rail before the collapse
runs, using the same bold-subject styling `pando commit` gives its generated
message. Git's own transcript for the squash commit is not echoed; the message
and the fast-forward's diffstat already report it.

Human mode runs the rebase, rebase continuation, message generation, squash,
and fast-forward merge under timed progress indicators and renders Git's own output as terminal UI steps on
stderr rather than streaming it raw. A failure folds the same Git output into
the reported error, so rebase conflicts stay readable. The continuation
neutralizes `GIT_EDITOR`, keeping the commit message Git already recorded.

After the default successful cleanup, stdout contains only the target
worktree's byte-preserving path plus a trailing newline, so the zsh wrapper
can `cd` there. With `--no-remove`, the topic is retained and no destination is
written to stdout. See `docs/adr/0001-journal-merge-lifecycle.md`.

Both JSON modes are supported; agents use versioned request mode.

```sh
pando merge                    # (inferred)
pando merge --into integration # target one existing local branch
pando merge --no-rebase        # (inferred)
pando merge --no-remove        # (inferred)
pando merge --no-squash        # (inferred) keep the topic's individual commits
pando merge --yolo             # stage every change into one generated squash commit
```
No literal example ships in README.md for `merge` — only prose; flag
spellings are confirmed from the compiled binary's `--help`, but the
invocations above are marked **(inferred)**.

## Structured JSON contract

Agents use request mode. `remove` input contains `branches` and `dry_run`. Force is an argv-only authorization: pass `--force` explicitly after user approval. Never put `force` in the request document. Before any selected target is mutated, `remove` evaluates every target's `pre-remove` hooks through the shared trust policy. An untrusted target returns `trust.approval_required` with `context.approval` (`phase`, ordered named `commands`, repository identity, and command identity), the target branch/path, and an interactive `pando remove <branch>` recovery step. `merge` input contains optional `into`, `no_rebase`, `no_remove`, `no_squash`, and `dry_run`; squashing is on by default in JSON exactly as it is for humans. Request mode rejects mixed command arguments and flags. Exact-leaf removal help includes the runtime `dry_run`/`removed` result schema. Results distinguish dry runs, no-ops, removals, retained topics, in-place merges (`plan: "in_place"`, context `in_place: true`), and completed cleanup. Effects identify hook, Git, destination, and journal actions. Merge cleanup reports `reparent_children`, `pre_remove_hooks`, `remove_worktree`, `destination`, and `journal_cleanup` independently, while the `squash` effect details carry `applicable`, `commits`, and `trusted`; failures use stable codes with diagnostics and recovery context. Squash-generator stdout and stderr are independently bounded at 64 KiB; overflow fails before validation hooks, fast-forward integration, or removal. **The generated squash message is not part of `result`** — the structured response reports the lifecycle outcome, not the commit's content. It reaches JSON only through the captured `merge` stderr diagnostic. When you need the message itself, read it back from Git with `git log -1 --format=%B <target-branch>`. Dry runs execute no hooks or mutations. Exact-leaf JSON help exposes runtime schemas and the error/action catalogs.
