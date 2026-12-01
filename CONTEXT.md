# Pando

Worktrees manages navigation and lifecycle operations for the worktrees and branches of the repository containing the current directory.

## Language

**Primary worktree**:
Git’s first non-bare worktree for a repository, used as the stable repository home.
_Avoid_: Main worktree

**Target branch**:
The branch into which topic work is integrated. Merge and pull request creation select it from an explicit argument, the recorded parent, configuration, or the repository fallback, in that order.
_Avoid_: Main branch, default branch

**Parent branch**:
The local branch selected with `--from` when creating a genuinely new topic branch. The topic's Git branch configuration records its parent and the commit it started from. The parent is the topic's default merge target and pull request base.
_Avoid_: Upstream, base branch

**Topic worktree**:
A non-primary worktree attached to a named branch that may be integrated into the target branch and removed.
_Avoid_: Secondary worktree, non-main worktree

**Removal**:
Unregistering and deleting a topic worktree while retaining its branch.
_Avoid_: Branch deletion, cleanup
