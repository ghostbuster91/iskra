---
name: merge
description: Commit this iskra worktree (e.g. one made by `iskra fork --wt`), merge it back into its base branch the way the user's `[worktree] merge_strategy` says (rebase, squash or a merge commit), then clean it up.
disable-model-invocation: true
allowed-tools: Read, Bash, Glob, Grep
---

**Arguments:** `$ARGUMENTS`

Flags in the arguments:

- `--keep`, `-k` → pass `--keep` to `iskra wt merge` (keep the worktree, branch and tab after merging)

Finish the work on the current branch: commit it, bring it up to date with its base branch, and let
`iskra wt merge` merge it and clean up.

How the branch is merged is the user's choice, `[worktree] merge_strategy` in their iskra config:
`rebase`, `squash` or `merge`. `iskra wt merge` reads it. Never pass `--rebase`, `--squash` or
`--merge` yourself, and do not rebase unless step 2 says the strategy is `rebase`.

Work only inside this worktree (`git rev-parse --show-toplevel`). Never edit, stash, reset or
check out anything in another checkout, including the one this worktree was forked from: another
agent may be working there. `iskra wt merge` handles the target checkout itself.

## Step 1: Commit

Check `git status --porcelain`. If there are staged, unstaged or untracked changes, stage them all
with `git add -A`, review the staged diff, and commit with a short message in lowercase imperative
mood that says what the change does. Skip this step if the tree is clean.

## Step 2: Ask what the merge will do

```
iskra wt merge --dry-run
```

It changes nothing. When the merge can go ahead it prints one line:

```
would merge `<branch>` into `<base-branch>` (<strategy>) in <checkout>
```

Take the base branch and the strategy from that line.

If it refuses instead:

- It says that the branch this one was made from is already merged, or no longer exists, and tells
  you to say where to merge with `--into`. Do not choose yourself: ask the user which branch to merge
  into, offering the ones it names, the first one as the likely answer. Then run
  `iskra wt merge --dry-run --into <their-choice>`, and pass the same `--into` every time you run
  `iskra wt merge` below. Without this refusal, never pass `--into`.
- It says that merging conflicts in some files and tells you to merge the base branch into this
  one. The strategy is then `squash` or `merge`: do that in step 3, with the base branch it names.
- Anything else: report its message to the user and stop. In particular, if it says the target
  checkout has uncommitted changes that differ from this branch, do not try to fix that yourself:
  those changes belong to whoever works in that checkout.

## Step 3: Bring the branch up to date

Use the **local** base branch. Do NOT run `git fetch` and do NOT use `origin/...`. Name it
`refs/heads/<base-branch>` in every git command, as below: git takes the bare name for a tag when
there is a tag of that name.

- Strategy `rebase`: `git rebase refs/heads/<base-branch>`.
- Strategy `squash` or `merge`: nothing to do when step 2 printed its line. When it reported
  conflicts, run `git merge refs/heads/<base-branch>`, resolve them, finish with
  `git commit --no-edit`, and run step 2 again. Do not rebase: with these strategies the commits of
  the branch stay as they are.

If there are conflicts:

- Before resolving a conflicting file, look at what the base branch did to it:
  `git log -p -n 3 refs/heads/<base-branch> -- <file>`
- Keep both the base branch's changes and this branch's changes.
- Stage each resolved file, then run `git rebase --continue` (or `git commit --no-edit` after a
  `git merge`).
- If a conflict is unclear, stop and ask the user instead of guessing.

## Step 4: Merge

Before this step, tell the user in one or two sentences what is being merged and how (the strategy).
`iskra wt merge` closes this tab when it removes the worktree, so this session ends with it (unless
`--keep`).

Run:

```
iskra wt merge [--into <branch>] [--keep]
```

`--into` only if the user chose the branch in step 2.

If it refuses, report its message to the user and stop.

If `iskra` cannot reach its socket from the Bash sandbox, ask the user to allow it
(`sandbox.excludedCommands: ["iskra"]`) or to run the command themselves.
