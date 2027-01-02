# Agent Instructions

Read [AI_POLICY.md](AI_POLICY.md) and [CONTRIBUTING.md](CONTRIBUTING.md) before making changes.
Follow the [coding standards](docs/developer_guide/coding_standards.md) and the relevant developer
guide for the area you change.

## Working rules

**NautilusTrader can execute live trades involving real capital. Hold every change to a very high
standard for correctness, reliability, testing, clarity, and maintainability.**

### Environment

- Use the uv-managed Python project environment at its default location, `python/.venv`. Do not
  create or use a root `.venv`; run direct uv project commands from `python/` or pass
  `--project python` from the repository root.

### Scope and style

- Read the affected code and search for existing patterns before proposing or making changes.
- Keep each change focused on the requested outcome with the minimum public API. Note unrelated
  issues instead of fixing them, and avoid drive-by refactors, renames, and abstractions
  unrelated to the contribution.
- Match the existing style and use established functions, types, names, and dependencies.
- When naming domain concepts in code or docs, check the [Glossary](docs/concepts/glossary.md).
  For recurring adapter fields, use the [adapter state naming conventions](docs/developer_guide/adapters.md#common-state-names).

### Correctness

- Preserve exact arithmetic for prices, quantities, money, fees, and other discrete values. Use the
  project domain types or `Decimal`.
- Keep scripts and paths portable across Linux, macOS, and Windows. Normalize path separators with
  the shared helpers (for example `normalize_path_separators` in
  `nautilus_persistence::common::paths`) before splitting or joining; never split a raw path on
  `/` alone.

### Tests

- Follow nearby test patterns and reuse existing fixtures where they fit. Identify the
  [failure each new test catches](docs/developer_guide/testing.md#high-value-tests). Extend or
  parametrize existing tests to avoid duplicate coverage.
- Avoid bare sleeps. [Wait for asynchronous effects](docs/developer_guide/testing.md#waiting-for-asynchronous-effects)
  on a channel, event, future, or task handle. If no suitable signal exists, use bounded polling.
  Use `wait_until` in synchronous Rust tests, `wait_until_async` in async Rust tests with
  `nautilus-common/live` enabled, and `eventually` in async Python tests.
- Use controllable clocks or short configured intervals for timers, retries, and expiry. Avoid
  assertions on elapsed wall time. Sleep for a fixed duration only when the interval itself is under test.
- Fix intermittent failures at their source. Do not mask them with longer sleeps, weaker assertions,
  or test retries.
- Do not add test-only behavior, branches, attributes, or interfaces to production code.
- Do not weaken, remove, bypass, or rewrite tests or required behavior merely to obtain a passing
  result. Fix the underlying problem and preserve the behavior the tests are intended to protect.
  Change a test only when the task intentionally changes the required behavior or when you can
  independently verify that the test is wrong.
- Do not let tests depend on adapter environment variables; `make pre-flight` runs with all of
  them unset via `scripts/strip-adapter-env.bash`. Register new adapter environment variables there.

### Change mechanics

- Change generated artifacts through their source and generator. Never edit them by hand.
- Do not modify `RELEASES.md`. Maintainers keep it current.
- Do not modify `.github/workflows` or `.github/actions` for an external contribution. These paths
  are maintainer-only.

### Commit messages

- Do not use Conventional Commits syntax for commit messages or pull request titles.
- Do not put an issue or pull request number in a commit subject or pull request title. A squash
  merge appends the number; reference issues from the commit body instead.

## Pull request readiness

**Prepare a complete, review-ready change before opening a pull request.**

Run the smallest relevant test while developing. Before opening or updating a pull request,
establish the development environment described in `CONTRIBUTING.md`. Run `make format`,
`make pre-commit`, and all tests relevant to the change locally, and confirm they pass. If a
required check cannot run, report the limitation and do not claim the change is ready. Follow the
pull request template when preparing the pull request description.

Treat validation as evidence for the exact tested change. After a later edit or rebase, rerun the
affected checks.

For higher assurance, run `make pre-flight`, which performs the project's broad local validation
suite.

Treat project CI as confirmation of a locally validated change, not as a development loop or a
substitute for local compute. If a maintainer asks for an early draft, agree on its scope before
opening it. After review feedback, batch related fixes and rerun the relevant local checks so the
contributor can push one coherent update.

## Git and public interaction

- Base contributor work on `develop` and target `develop` when preparing a pull request.
- Do not commit, amend, push, or change remote state unless the user explicitly asks.
- Do not open, edit, comment on, review, or otherwise interact with GitHub issues or pull requests
  unless the user explicitly asks. The human contributor controls every public interaction and
  remains responsible for the final communication.
- AI may assist with drafting, but the contributor must understand the text and verify its accuracy.
  When drafting, help preserve the contributor's choices and voice rather than replacing them with
  generic prose.

## Disclosure and attribution

- NautilusTrader does not require disclosure of AI assistance.
- The [AI Policy](AI_POLICY.md) does not override any legal, contractual, or license obligation that
  applies to the contributor or submitted material.
- If the contributor chooses to disclose AI assistance in a commit message, keep the wording
  general, such as `Developed with assistance from AI.`
- The project is neutral among AI labs, vendors, models, and tools, so do not name or promote a
  specific one as attribution in commit messages, pull request titles, or pull request descriptions.
- Do not add an AI tool or model as an author, co-author, or contributor.
- Do not add `Co-authored-by:` trailers for AI tools or models.
- Do not add branded footers such as `Generated with ...` to commit messages or pull request text.
