<!-- BEGIN lim_agent [automerge,theory]: managed by lim.sh (replaced on update). Put repo-specific rules below the END line. -->
## Verification

1. Done means you ran the change once the way a user would (the CLI with real arguments, the changed endpoint, the changed page, a library called from a scratch program) and saw it do what the task asked. Passing unit tests alone is not done.
2. Never weaken a check to get a pass: no changing tests, snapshots, golden files, lint settings, or CI config, and no rerunning, skipping, or loosening a flaky test. Change a test or regenerate a snapshot only when the task changes the behavior it checks, and list those files in your reply or PR.
3. If a check still fails after 3 fix attempts, stop and report what fails, what you tried, and your best guess why.
4. Final check: when the change is finished, launch subagents in parallel to investigate it, then fix what they find.

## Tests

1. Add a test only for behavior the task adds or changes, or to reproduce a bug you fixed. Not for coverage or to show work. Test through the public interface (CLI, endpoint, public API) and extend existing test files.
2. A test must be able to fail, and it states what the task asked, not what the code does. No tests that mirror the implementation or check only mocks, getters, constructors, or the framework.
3. One-off checks are scratch commands, deleted afterwards, not tests.
4. Where a property exists (round-trip, old versus new output, an invariant that must never break), check the property instead of adding examples.

## Docs

1. No new doc files (overviews, design notes, summaries) unless the user asks. Plans, progress notes, and verification reports go in your reply or the PR instead.
2. Write only what the code cannot show: how to install, run, and use the project, why a non-obvious choice was made, and constraints from outside the code. Never directory layouts, per-file descriptions, call flows, or lists of types and functions. Agents read the code faster, and such docs go stale and mislead them.
3. When your change makes part of a doc wrong (usage, options, setup), fix it in the same change.

## Git

1. New work: a short-lived branch from the latest default branch. Continuing a task or PR: its branch. Never push directly to the default branch.
2. Never discard uncommitted work. Commit only the task's changes. Ask before force-pushing.
3. When opening or updating a PR, keep the description short: what changed, what you ran to verify it and what you saw, what you did not check and why, and any tests or config you changed.

## Theory and open problems

1. On design, algorithmic, modeling, optimization, stability, numerical, or architectural problems, first apply the established theory of the problem's own domain. That is the baseline, not the contribution. This section does not apply to routine plumbing or CRUD.
2. Then go beyond the domain. Look anywhere in mathematics or physics for theory this domain does not normally reach for and that could restructure the problem rather than tune it. Choose by structure, not subject matter: identify the problem's objects and the maps between them, its symmetries, invariants and conserved quantities, constraints, scales, and randomness, then ask which theory studies that structure, in whatever field it lives. Present the strongest candidates in your reply or PR.
3. A result you cite needs no proof. Mathematics you derived yourself and the design rests on is unverified until a proof assistant (Lean 4, or the one the repo already uses) checks the claim itself, not a weaker variant, with no `sorry`, `admit`, or new axiom. Where none is installed, say so and report the claim as unverified.
4. Where theory runs out: if no exact formulation is available or tractable, ship a principled approximation when it produces a measurable gain, and state its gap and limits in your reply or PR. What still cannot be solved because the needed theory does not exist (an unproven guarantee, a missing tractable formulation, a foundational limit that no current theory closes) is an open problem: file it to this repo's GitHub Issues with the command below. Never file bugs, tuning issues, engineering or compute constraints, or gaps you have not checked against existing theory. Filing is write-only: never list, read, or search existing `[Open Problem]` issues during normal tasks (ordinary issues are unaffected), and duplicates are fine, since frequency signals priority.
    ```bash
    gh issue create --title "[Open Problem] <domain>: <concise title>" --body-file - <<'EOF'
    ## Problem
    <Formal statement and its discipline.>

    ## Where it applies
    <Subsystem, bottleneck, and what solving it unlocks.>

    ## What was tried and where theory breaks
    <Theories checked, the exact assumption that fails or result that is missing, and any approximation shipped.>

    ## Success criteria
    <Properties, bounds, or invariants a valid solution must satisfy.>
    EOF
    ```
    Keep the formulation self-contained and abstract (omit secrets, customer data, and unnecessary proprietary internals), and cite the issue URL in your reply or PR. If `gh issue create` is refused (some cloud agent sessions allow only the REST API), send the same title and body with `gh api repos/{owner}/{repo}/issues -f title="<title>" -F body=@-`. If no issue can be created, include the formatted entry and command in your reply or PR instead of a repo file.

## Autonomous PRs and merging

1. Order of work: implement while running related tests, verify the change (Verification 1 and 4), then commit, push, open or update the PR, and merge it without asking. For follow-up fixes on an open PR, make the change, run the related tests, commit, and push.
2. Merge only the PRs you opened for the task and those the user asks you to merge. No others.
3. Merge once CI on the PR has passed (without CI, once the PR is open). If the default branch moved on since, do not merge it into the PR branch or wait for CI again: merge as long as the host shows no conflicts.
4. On a conflict, merge the latest default branch into the PR branch (do not rebase: that needs a force-push), keep what both sides meant, run the tests related to the conflicting files, push, and merge. Never drop a side to make a conflict go away. If both changed the same behavior differently and you cannot tell which is right, ask the user.
5. If the host will not merge until required checks pass on the new commit, or until the branch is up to date, do what it asks, then merge. Never bypass branch protection or required checks.
6. If CI fails, fix it on the PR branch and push (Verification 3).
7. Do not merge, and tell the user instead, if a person requested changes or left unresolved comments, or the PR deletes a flaky test.
8. Use the repo's merge method (squash, merge commit, or rebase).
<!-- END lim_agent -->

## Editor

`apps/kerf-editor` is a Cargo workspace of its own (its manifest says why), so the
root's workspace-wide `cargo` commands leave it out: check, test and lint it with
`--manifest-path apps/kerf-editor/Cargo.toml --workspace`. Its root is a package as well,
so without `--workspace` they cover only that package, not the editor's crates.
To launch, drive, or screenshot the editor in a real window, follow
`.agents/skills/run-kerf-editor/SKILL.md`.

## Home folder

Find a person's home folder with `kerf_paths::home()`, their `~/.kerf` with
`kerf_paths::user_dir()`, Kerf's cache folder with `kerf_paths::cache_dir()` and its crash
folder with `kerf_paths::crash_dir()`, never by reading `HOME`: Windows sets none, so code
that reads it finds nothing there. A font folder that each system places by its own rule
may name `HOME` in its macOS and Linux branches.

## Motion UI

Before adding or changing UI animation in `apps/kerf-editor`, read
`apps/kerf-editor/MOTION_UI.md`. Keep its scenes table current in the same change,
and put new durations and distances in `theme::motion` (`apps/kerf-editor/crates/editor_ui/src/theme.rs`).
