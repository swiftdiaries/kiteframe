---
name: shipping-kiteframe
description: "Ships kiteframe changes to main end to end: adversarial edge-case review, full verification and a live deploy on the orb, a pull request merged after green CI, then the same verification and deploy again on the merge commit. Use when asked to ship, \"ship it\", land, or merge work to main in kiteframe, or when the Ship button runs. Not for opening a draft PR without merging, or for releasing packages."
---

# Shipping kiteframe

Ship means: the thread's work reaches `origin/main` through a merged pull request, and the merge commit itself is proven on this orb and in CI. Work through the stages in order. Each stage has a gate; when a gate fails, fix the cause and rerun that stage, or stop and report. Never skip a gate to finish.

## What Ship authorizes

Running this skill authorizes pushing a feature branch, opening a pull request, and merging it with a merge commit once every gate below has passed. It does not authorize pushing directly to `main`, force-pushing any branch that is already on the remote, bypassing branch protection or failing checks, reverting commits on `main`, or deleting branches. Ask for any of those.

## 1. Prepare the branch

- Fetch history if the checkout is shallow (`git fetch --quiet --unshallow origin main`).
- Commit uncommitted work in logical commits. Subjects follow the repository's style: `type(scope): plain sentence`, such as `fix(ai): drop thinking blocks from Anthropic replies`.
- If the work sits on local `main`, move it to a new branch named `<type>/<short-slug>` (such as `feat/anthropic-messages`) and reset local `main` to `origin/main`.
- Bring the branch up to date with `origin/main`: rebase while it is unpushed; once it is on the remote, merge `origin/main` into it instead, so no force-push is needed.
- If the work implements a ticket under `.scratch/`, read it now: its acceptance criteria are part of what the review and verification must cover.

Gate: a clean worktree on a feature branch that contains `origin/main`.

## 2. Review adversarially

Start two reviewing subagents with Task in the same turn. Give each the commit range (`origin/main..HEAD`), what the change is meant to do in the user's words, and its lens. Tell them not to edit files. Do not tell them the change works.

- Edge cases and failure paths: inputs at and past every boundary, empty and maximal values, unknown or malformed input (kiteframe fails closed: unknown input must be an error), partial failure inside transactions, retries and idempotency keys, concurrent callers racing for the same authority, restart and recovery of pending, claimed, and terminal work, and principal isolation. Ask for each finding as a concrete input or interleaving, the wrong result it causes, and a test that would expose it.
- Contracts and design: the rules and checklist in `docs/agents/rust-style.md`, the test-layer table and durable-outcome rules in `docs/guides/testing-kiteframe.md`, the ADRs in `docs/adr/`, persisted strings, lock and statement order, deleted replaced code, and whether each new test fails when its fix is reverted.

For each finding, try to prove it before you act: write the failing test or reproduce it. Fix what reproduces, and keep the test when it guards behavior callers rely on. Dismiss what does not reproduce, and record the evidence. When fixes changed behavior, send the changed range to the same reviewers once more (use their `id`). Stop after two rounds and list what remains.

Gate: no reproduced finding is left unfixed. Findings you judge out of scope go in the pull request under "Known gaps".

## 3. Verify and deploy on the orb

Both scripts need a clean worktree, because the harness embeds `KITEFRAME_SOURCE_REVISION` as its provenance, and that commit must name exactly the tree that was built. They print their progress; run them with shell_command and follow with shell_command_status.

1. Run `.agents/skills/shipping-kiteframe/scripts/verify.sh`. It runs CI's Rust job here: fmt, clippy, the full test suite, the Slice 4 release gate, the Python and TypeScript clients against the compiled harness, and the connectors' ruff, pyright and pytest, each database step on its own isolated PostgreSQL 16 database. It also fails when a live client test was skipped or never defined.
2. Run `.agents/skills/shipping-kiteframe/scripts/deploy.sh`. It builds the release harness with `--locked`, as `.amp/box.yaml` does, runs it as the supervised orb service `kiteframe-harness` in remote ACP mode behind a portal, and smoke-tests the live server: health, readiness, an unauthenticated request that must be refused, and the TypeScript remote integration suite. It checks that the process serving the port is the binary it just built, and prints the portal URL. It deploys only to the orb; Ship never runs `amp boxes deploy`.

When the change adds behavior a client or operator can reach, also exercise that behavior against the deployed harness, not only through the suites.

When a step fails, read the failure and decide whether the change caused it: check out `origin/main` in a scratch worktree under `.worktrees/` and run this branch's copy of `verify.sh` from inside it (the script works on the checkout it runs in), so the comparison also gets fresh isolated databases. A failure the change caused gets a fix, a new commit, and a rerun of both scripts. A failure that also happens on `origin/main` stops the ship: report it and ask how to proceed. A skipped database test is not evidence; the scripts must run against PostgreSQL.

If `cargo` or `psql` is missing, the orb was not prepared: run `.agents/setup`, then continue.

Gate: both scripts end with `PASS` and the commit they name is the branch head.

## 4. Open the pull request and wait for CI

- Push the branch and open a pull request with `gh pr create --base main`. Write the body like the repository's recent pull requests: one paragraph on what changes and why, a "What changes" table, "Behaviour change" when users see one, "Verification" naming the orb gates, the deploy, and each reproduced review finding with its test, and "Known gaps".
- Subscribe this thread to CI for the pushed head commit and to the pull request's comments, as the GitHub follow-up instructions describe, then end the turn with a status naming the commit you are waiting on. Resume when the CI event arrives.
- Every job must pass, including the wheel and platform-package matrices that do not run on the orb. A failure the change caused, or a review comment that needs a change, gets a fix, a new commit, a rerun of stage 3, then a push and a new subscription for the new head.

Gate: all checks green on the current head, with no unanswered review comment, and that head is the verified SHA: the commit both scripts last printed `PASS` for, equal to `gh pr view <number> --json headRefOid`.

## 5. Merge

- Fetch. If `origin/main` moved since the last verification, merge it into the branch, rerun stage 3, push, and wait for CI again.
- Merge with `gh pr merge <number> --merge --match-head-commit <verified-sha>`. The repository lands work as merge commits, and `--match-head-commit` refuses the merge if the head changed after you verified it. If the command queues the merge or enables auto-merge instead of merging, end the turn and check `gh pr view <number> --json state,mergeCommit` when the next CI or pull request event arrives. If the pull request leaves the queue unmerged, stop and report.

## 6. Verify after the merge

- Read the merge commit with `gh pr view <number> --json mergeCommit`, fetch, and check it out detached.
- Run `verify.sh` and `deploy.sh` again on the merge commit. The deployment on the orb now runs `main`.
- Subscribe to CI for the merge commit on `main` and wait for it to finish green.
- Return to `main` and fast-forward it to `origin/main`, whether or not these checks passed.
- If the work implements a `.scratch/` ticket and every post-merge check passed, append the verification evidence, set it to `resolved`, and validate the board as `docs/agents/issue-tracker.md` describes. If a check failed, append the failure as a comment and leave the ticket `claimed`.

If anything fails after the merge, `main` is broken: say so first in your report. Diagnose it, then fix forward with a new pull request through this same skill, or offer a revert pull request. Do not push to `main` or revert without the user's approval.

## 7. Report

Lead with the outcome: merged and verified on `main`, or where the ship stopped and why. Then give the pull request link, the merge commit link, the deployed portal link, each review finding with what happened to it (fixed with test, dismissed with evidence, or known gap), and anything that could not run. Never paste the bearer token or anything from `~/.cache/kiteframe-ship/`.
