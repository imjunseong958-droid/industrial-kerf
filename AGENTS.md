<!-- BEGIN lim_agent [automerge,theory]: managed by lim.sh (replaced on update). Put repo-specific rules below the END line. -->
## Verification

1. Done means you ran the change once the way a user would (the CLI with real arguments, the changed endpoint, the changed page) and saw it do what the task asked. Passing unit tests alone is not done.
2. While iterating, run only the tests related to the change. When CI runs on PRs, let CI run the full suite, build, and linter; otherwise run them once on the final code before finishing.
3. Never change tests, snapshots, golden files, lint settings, or CI config to get a pass. Change a test only when the task changes the behavior it checks, and say so in your reply or PR.
4. Fix warnings your change introduces. Do not silence them.
5. Flaky test: no rerunning until green, sleeps, longer timeouts, or skips. Find the cause. If you can't, delete the test, explain which one and why in your reply or PR, and do not merge that PR yourself.
6. If a check still fails after 3 fix attempts, stop and report what fails, what you tried, and your best guess why.

## Tests

1. Add a test only for behavior the task adds or changes, or to reproduce a bug you fixed. Not for coverage or to show work.
2. A new test must be able to fail: break the behavior (undo the fix or change the code under test), see it fail, restore. Delete it if it passes either way.
3. Cover new or changed behavior with end-to-end or golden tests through the public interface (CLI, HTTP endpoint, public API), extending the existing suite, where practical. Unit tests only for logic hard to reach that way.
4. When golden or snapshot output changes on purpose, regenerate it, confirm every changed line is intended, and list the files in your reply or PR.
5. No tests that mirror the implementation, check only your own mocks, check that a constructor stores its arguments, cover trivial getters or setters, or test the language, a framework, or a library.
6. Extend existing test files before adding new ones. Do not repeat a case already covered.
7. One-off checks are scratch commands or programs, deleted afterwards, not tests.
8. Parsing and encoding: property tests (round-trip, idempotency) where practical. Refactors and optimizations meant to keep behavior: compare old and new (or naive and optimized) output on the same inputs instead of adding tests. Normalize differences that don't matter, such as whitespace, and list intended ones in your reply or PR.
9. State machines, concurrency, permission checks, and anything that must never happen (data loss, a double charge, a skipped check): state each invariant in one sentence in your reply or PR and check it mechanically. Enumerate every combination when inputs are few. Otherwise run random operation sequences against a simple reference model (a stateful property test). Use a model checker only if the repo already has one.

## Docs

1. No new doc files (overviews, design notes, summaries, plans, reports) unless the user asks.
2. Write only what the code cannot show: how to install, run, and use the project, why a non-obvious choice was made, and constraints from outside the code. Never directory layouts, per-file descriptions, call flows, or lists of types and functions. Agents read the code faster, and such docs go stale and mislead them.
3. Plans, progress notes, and verification reports go in your reply or the PR, not in repo files.
4. When your change makes part of a doc wrong (usage, options, setup), fix it in the same change.

## Git

1. New work: a short-lived branch from the latest default branch. Continuing a task or PR: its branch. Never push directly to the default branch.
2. Never discard uncommitted work. Commit only the task's changes. Ask before force-pushing.
3. When opening or updating a PR, keep the description short: what changed, what you ran to verify it and what you saw, what you did not check and why, and any tests or config you changed.

## Theory and open problems

1. On design, algorithmic, modeling, optimization, stability, numerical, or architectural problems, first apply the established theory of the problem's own domain. That is the baseline, not the contribution. This section does not apply to routine plumbing or CRUD.
2. Then go beyond the domain. Look for advanced mathematics or physics that this domain does not normally reach for and that could restructure the problem rather than tune it. Find candidates from the problem's structure, not its subject matter: identify its objects and the maps between them, its symmetries, invariants and conserved quantities, constraints, scales, and randomness, then ask which theory studies that structure, in whatever field it lives.
3. All of mathematics and physics is in range: linear algebra and spectral theory; real, complex, functional, and harmonic analysis; measure theory, probability, stochastic processes, and information theory; topology; abstract algebra and category theory; differential and information geometry; combinatorics and graph theory; differential equations, dynamical systems, and control; variational calculus and optimization; classical and continuum mechanics; thermodynamics and statistical mechanics; quantum mechanics and quantum information; field theory, gauge symmetry, and renormalization. This list shows breadth. It is not a menu or a ranking: choose by structural fit, and prefer an unlisted theory that fits over a listed one that does not.
4. Propose before filtering. In your reply or PR, present the strongest candidates from outside the domain: for each, the structure it matches, what it would change in the design, and what must hold for it to work. Do not drop a candidate without mention because it is unfamiliar, indirect, or untried. If nothing fits, say which structures you examined.
5. Verify at adoption, not at proposal. Before building on a theory, state its key assumptions, check whether they hold in the real system, and verify the concrete gain by running it (Verification 1). A theory that renames things without changing what the code computes is decoration: do not adopt it.
6. Use everything existing theory offers, from any field, and push the solution as far as it goes. If an exact formulation is unavailable or intractable, ship a principled approximation whenever it produces a measurable gain, and state the approximation gap and limits in your reply or PR.
7. What still cannot be solved because the needed theory does not exist yet is an open problem: an unproven guarantee, a missing tractable formulation, or a foundational limit that no current math, physics, or domain theory closes. File it (rule 9). Never file bugs, tuning issues, engineering or compute constraints, or gaps you have not checked against existing theory.
8. Open-problem filing is strictly write-only: never list, read, or search existing `[Open Problem]` issues during normal tasks so unrelated problems do not pollute context (ordinary issues are unaffected). Duplicate filings are fine — frequency signals priority and is triaged separately.
9. File genuine open problems to this repo's GitHub Issues with a single command (keep the formulation self-contained and abstract; omit secrets, customer data, and unnecessary proprietary internals):
   ```bash
   gh issue create --title "[Open Problem] <domain>: <concise title>" --body-file - <<'EOF'
   ## Problem
   <Formal statement of what must be solved and the discipline (math, physics, etc.).>

   ## Where it applies
   <Repo, subsystem, bottleneck, and what solving this unlocks.>

   ## What was tried and where theory breaks
   <Existing theories/formulations checked, which exact assumption fails or result is missing, and any approximation shipped for now.>

   ## Success criteria
   <Concrete mathematical/physical properties, bounds, or invariants a valid solution must satisfy.>
   EOF
   ```
   Cite the created issue URL in your reply or PR. If `gh issue create` is refused (some cloud agent sessions allow only the REST API), send the same title and body with `gh api repos/{owner}/{repo}/issues -f title="<title>" -F body=@-`. If no issue can be created (offline, missing `gh`, or no write access), do not create a new repo doc file; include the formatted entry and command in your reply or PR instead.

## Autonomous PRs and merging

1. Order of work: implement while running related tests, verify the change once (Verification 1), then commit, push, open or update the PR, and merge it without asking. For follow-up fixes on an open PR, make the change, run the related tests, commit, and push.
2. Merge only the PRs you opened for the task and those the user asks you to merge. No others.
3. Merge once CI on the PR has passed (without CI, once the PR is open). If the default branch moved on since, do not merge it into the PR branch or wait for CI again: merge as long as the host shows no conflicts.
4. On a conflict, merge the latest default branch into the PR branch (do not rebase: that needs a force-push), keep what both sides meant, run the tests related to the conflicting files, push, and merge. Never drop a side to make a conflict go away. If both changed the same behavior differently and you cannot tell which is right, ask the user.
5. If the host will not merge until required checks pass on the new commit, or until the branch is up to date, do what it asks, then merge. Never bypass branch protection or required checks.
6. If CI fails, fix it on the PR branch and push (Verification 6).
7. Do not merge, and tell the user instead, if a person requested changes or left unresolved comments, or the PR deletes a flaky test.
8. Use the repo's merge method (squash, merge commit, or rebase).

## Rust

1. Run `cargo check -q` after each batch of changes and fix errors before going on.
2. While working, run only the relevant tests (`cargo test -q <filter>`). Leave the full suite to CI (Verification 2).
3. Run `cargo fmt` before committing. Fix clippy warnings your change introduced instead of adding `#[allow]`.
4. Put behavior tests in `tests/` against the public API or the built binary. Use `proptest` for property tests.
5. Make states that must never happen unrepresentable: enums for states and newtypes for validated values, instead of flags and runtime checks.
6. Do not add `#[ignore]` to get past a failing test.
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
