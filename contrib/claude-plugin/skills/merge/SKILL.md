---
name: merge
description: Commit, rebase and merge this iskra worktree (e.g. one made by `iskra fork --wt`) back into its base branch, then clean it up.
disable-model-invocation: true
allowed-tools: Read, Bash, Glob, Grep
---

**Arguments:** `$ARGUMENTS`

Flags in the arguments:

- `--keep`, `-k` → pass `--keep` to `iskra wt merge` (keep the worktree, branch and tab after merging)

Finish the work on the current branch: commit it, rebase it onto its base branch, and let
`iskra wt merge` merge it and clean up.

Work only inside this worktree (`git rev-parse --show-toplevel`). Never edit, stash, reset or
check out anything in another checkout, including the one this worktree was forked from: another
agent may be working there. `iskra wt merge` handles the target checkout itself.

## Step 1: Commit

Check `git status --porcelain`. If there are staged, unstaged or untracked changes, stage them all
with `git add -A`, review the staged diff, and commit with a short message in lowercase imperative
mood that says what the change does. Skip this step if the tree is clean.

## Step 2: Rebase

Get the base branch:

```
git config --get "branch.$(git branch --show-current).iskra-base"
```

If it is empty, leave the base to `iskra wt merge` and skip this step.

Rebase onto the **local** base branch. Do NOT run `git fetch` and do NOT rebase onto `origin/...`:

```
git rebase <base-branch>
```

If there are conflicts:

- Before resolving a conflicting file, look at what the base branch did to it:
  `git log -p -n 3 <base-branch> -- <file>`
- Keep both the base branch's changes and this branch's changes.
- Stage each resolved file and run `git rebase --continue`.
- If a conflict is unclear, stop and ask the user instead of guessing.

## Step 3: Merge

Before this step, tell the user in one or two sentences what is being merged. `iskra wt merge`
closes this tab when it removes the worktree, so this session ends with it (unless `--keep`).

Run:

```
iskra wt merge --rebase [--keep]
```

If it refuses, report its message to the user and stop. In particular, if it says the target
checkout has uncommitted changes that differ from this branch, do not try to fix that yourself:
those changes belong to whoever works in that checkout.

If `iskra` cannot reach its socket from the Bash sandbox, ask the user to allow it
(`sandbox.excludedCommands: ["iskra"]`) or to run the command themselves.
