# `pando pr create`

Create a draft pull request from the current topic branch. The branch is published with an ordinary fast-forward-safe push before the selected forge adapter creates the pull request. Provider selection defaults to `auto`: github.com uses `gh`, while another host uses `tea` when a configured Gitea or Forgejo login matches it. Set `pr.provider` to `github` or `tea` in global, shared, or local configuration to override detection. When either title or description is omitted, `pr.generation.command` must be configured. Supplying both `--title` and `--description` explicitly bypasses generator configuration and trust checks. Missing generator configuration is rejected during initial preflight, before dirty-worktree Commit/Skip/Yolo handling or other local mutation.

```sh
pando pr create --title "Title" --description "Body"
pando pr create --title "Title" --description-file body.md --status ready
pando pr create --base feature-a --dry-run --title "Stacked change" --description "Build on feature-a."
```

When metadata is generated, `pr.pull-request-template` may provide a personal or project template. Template precedence is local configuration, shared project configuration, committed `.github/pull_request_template.md` (then uppercase fallback), and global configuration. Repository templates are read from committed `HEAD`, never from dirty working-tree files. The generator prompt's own `pr.generation.template` precedence is separate; when configured, it controls the complete prompt and the `pull_request_template` variable is inserted only where requested. Without it, the built-in prompt always includes the resolved template and asks the generator to preserve required headings, checklists, and sections while replacing placeholders and comments.

The generator is invoked up to three times per run. Its stdout and stderr are independently bounded at 64 KiB; limit overflow fails before any push or provider creation. Any other failure — a nonzero exit or a document that is not a single level-one heading followed by a non-empty description — is retried, with the previous rejection appended to the prompt so the generator can correct itself. Retries are silent; the failure after the third attempt reports the attempt count. Leading blank lines and a code fence wrapping the whole document are tolerated rather than retried.

Pando selects the base from `--base <branch>` (JSON `input.base`), the topic's
recorded parent, or `worktrees.target-branch` (local, shared, then global).
Otherwise it falls back to the local branch pointed to by `origin/HEAD`, then
local `main`, then local `master`. Results report `base_branch` and
`base_source` (`argument`, `parent`, `local`, `shared`, `global`, or
`fallback`). A dry run also reports `parent_branch` if recorded, even when
`--base` overrides it.

A record with no pinned tip or no matching local parent is
`pr.parent_unavailable`. Pass `--base <branch>` to bypass it for one pull
request, or follow the error's Git config commands to unset the record.

The base branch's upstream remote identifies the base repository. If there is no remote upstream (including when the upstream is local), Pando uses the planned head remote. It uses that remote's fetch URL for the base repository and the head remote's push URL for the head repository. A name with neither a local branch nor a fetched remote-tracking branch fails with `pr.invalid_base`. The current branch cannot be its own base (`pr.invalid_source`).

A real run uses one read-only Git lookup of the exact `refs/heads/<base>` at the selected base repository before pushing the head or creating the PR. Local tracking refs can supply a commit for metadata generation; even a matching ref does not prove publication. An absent branch returns `pr.base_unpublished` with guidance to publish it yourself or select another base. A failed lookup (such as an authentication error or timeout) returns `pr.base_verification_failed` with a bounded `git.ls_remote` diagnostic. Neither failure pushes the head or calls the forge. The check is a point-in-time observation, not a lock on the remote branch. Pando never fetches or pushes the base.

`--dry-run` (JSON `input.dry_run`) previews the local plan. It does not contact Git remotes, authenticate to the forge, check for duplicate PRs, or generate metadata. The human preview says “Base publication not checked”; the JSON result reports `base_publication_checked: false`.

For the head, an explicit remote wins; otherwise Pando uses the upstream remote, `origin`, or the sole configured remote, in that order. The pushed ref is always the requested local topic branch; an upstream such as `origin/main` never changes the publication branch to `main`, and existing upstream tracking is preserved. Ambiguous remote selection prompts in an interactive human invocation and fails in structured or forced operation. Use `--force` for non-interactive human execution. The `--force` option never force-pushes. JSON output returns one typed response document whose result includes `provider`; every typed failure exits nonzero. Exact-leaf help identifies the command as `pr.create` and exposes its runtime request/result schemas and full error/action catalogs. JSON request mode uses the shared version-1 envelope and accepts `title`, `description`, `description_file`, `status`, `dry_run`, `remote`, and `base` under `input`; an optional `request_id` is echoed in the response. Push and provider publication are separate `git.push` and `provider.create` effects. Dry runs leave both unattempted, and partial failures preserve the completed transition. Captured generator, Git, and provider failures are exposed as bounded, source-attributed diagnostics. `description_file: "-"` is supported for human and direct JSON output, but not request mode.

Both adapters reject an already-open pull request for the same base and head before pushing. Fork heads use `owner:branch`; same-repository heads use the branch name. The GitHub adapter maps draft status to `gh pr create --draft`. For compatibility across Tea versions, the Gitea/Forgejo adapter prefixes a draft title with `WIP:` unless it already starts with `WIP:` or `[WIP]`. A ready PR keeps the supplied title unchanged.
