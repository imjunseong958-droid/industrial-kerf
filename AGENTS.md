<!-- BEGIN lim_agent [automerge,theory]: managed by lim.sh (replaced on update). Put repo-specific rules below the END line. -->
## Verification

1. Done means you ran the change once the way a user would (the CLI with real arguments, the changed endpoint, the changed page) and saw it do what the task asked. Passing unit tests alone is not done.
2. While iterating, run only the tests related to the change. When CI runs on PRs, let CI run the full suite, build, and linter; otherwise run them once on the final code before finishing.
3. Never change tests, snapshots, golden files, lint settings, or CI config to get a pass. Change a test, or regenerate a snapshot or golden file, only when the task changes the behavior it checks: confirm every changed line is intended and list the files in your reply or PR.
4. Fix warnings your change introduces. Do not silence them.
5. Flaky test: no rerunning until green, sleeps, longer timeouts, or skips. Find the cause. If you can't, delete the test, explain which one and why in your reply or PR, and do not merge that PR yourself.
6. If a check still fails after 3 fix attempts, stop and report what fails, what you tried, and your best guess why.

## Tests

1. Add a test only for behavior the task adds or changes, or to reproduce a bug you fixed. Not for coverage or to show work.
2. A new test must be able to fail: break the behavior (undo the fix or change the code under test), see it fail, restore. Delete it if it passes either way.
3. Cover new or changed behavior with end-to-end or golden tests through the public interface (CLI, HTTP endpoint, public API) where practical. Unit tests only for logic hard to reach that way.
4. No tests that mirror the implementation, check only your own mocks, check that a constructor stores its arguments, cover trivial getters or setters, or test the language, a framework, or a library.
5. Extend existing test files before adding new ones. Do not repeat a case already covered.
6. One-off checks are scratch commands or programs, deleted afterwards, not tests.
7. Parsing and encoding: property tests (round-trip, idempotency) where practical. Behavior-preserving refactors and optimizations: compare old and new output on the same inputs instead of adding tests, and list intended differences in your reply or PR.
8. State machines, concurrency, permission checks, and anything that must never happen (data loss, a double charge, a skipped check): state each invariant in one sentence in your reply or PR and check it mechanically. Enumerate every combination when inputs are few. Otherwise run random operation sequences against a simple reference model (a stateful property test). Use a model checker only if the repo already has one.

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
2. Then go beyond the domain. Look for advanced mathematics or physics that this domain does not normally reach for and that could restructure the problem rather than tune it. Find candidates from the problem's structure, not its subject matter: identify its objects and the maps between them, its symmetries, invariants and conserved quantities, constraints, scales, and randomness, then ask which theory studies that structure, in whatever field it lives.
3. All of mathematics and physics is in range: algebra, analysis, geometry and topology, probability and information, combinatorics, dynamics and control, optimization, and classical, statistical, and quantum physics. These are whole branches, not a checklist: choose by structural fit, and go as deep into a branch as the problem needs.
4. Propose before filtering. In your reply or PR, present the strongest candidates from outside the domain: for each, the structure it matches, what it would change in the design, and what must hold for it to work. Do not drop a candidate without mention because it is unfamiliar, indirect, or untried. If nothing fits, say which structures you examined.
5. Verify at adoption, not at proposal. Before building on a theory, state its key assumptions, check whether they hold in the real system, and verify the concrete gain by running it (Verification 1). A theory that renames things without changing what the code computes is decoration: do not adopt it.
6. If an exact formulation is unavailable or intractable, ship a principled approximation whenever it produces a measurable gain, and state the approximation gap and limits in your reply or PR.
7. What still cannot be solved because the needed theory does not exist yet is an open problem: an unproven guarantee, a missing tractable formulation, or a foundational limit that no current math, physics, or domain theory closes. File it (rule 9). Never file bugs, tuning issues, engineering or compute constraints, or gaps you have not checked against existing theory.
8. Open-problem filing is strictly write-only: never list, read, or search existing `[Open Problem]` issues during normal tasks so unrelated problems do not pollute context (ordinary issues are unaffected). Duplicate filings are fine — frequency signals priority and is triaged separately.
9. File genuine open problems to this repo's GitHub Issues with a single command (keep the formulation self-contained and abstract; omit secrets, customer data, and unnecessary proprietary internals):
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
   Cite the issue URL in your reply or PR. If `gh issue create` is refused (some cloud agent sessions allow only the REST API), send the same title and body with `gh api repos/{owner}/{repo}/issues -f title="<title>" -F body=@-`. If no issue can be created, include the formatted entry and command in your reply or PR instead of a repo file.

## Autonomous PRs and merging

1. Order of work: implement while running related tests, verify the change once (Verification 1), then commit, push, open or update the PR, and merge it without asking. For follow-up fixes on an open PR, make the change, run the related tests, commit, and push.
2. Merge only the PRs you opened for the task and those the user asks you to merge. No others.
3. Merge once CI on the PR has passed (without CI, once the PR is open). If the default branch moved on since, do not merge it into the PR branch or wait for CI again: merge as long as the host shows no conflicts.
4. On a conflict, merge the latest default branch into the PR branch (do not rebase: that needs a force-push), keep what both sides meant, run the tests related to the conflicting files, push, and merge. Never drop a side to make a conflict go away. If both changed the same behavior differently and you cannot tell which is right, ask the user.
5. If the host will not merge until required checks pass on the new commit, or until the branch is up to date, do what it asks, then merge. Never bypass branch protection or required checks.
6. If CI fails, fix it on the PR branch and push (Verification 6).
7. Do not merge, and tell the user instead, if a person requested changes or left unresolved comments, or the PR deletes a flaky test.
8. Use the repo's merge method (squash, merge commit, or rebase).
<!-- END lim_agent -->

## Editor

`apps/kerf-editor` is a Cargo workspace of its own (its manifest says why), so the
workspace-wide commands above leave it out: check, test and lint it with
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
