# GitHub Actions Overview

The `.github` directory contains NautilusTrader's composite actions and workflows for continuous
integration, scheduled checks, and publication.

## Composite actions (`.github/actions`)

- [`attest-build-provenance-retry`](actions/attest-build-provenance-retry/action.yml): retries
  GitHub build provenance attestation after transient failures.
- [`attest-sbom-retry`](actions/attest-sbom-retry/action.yml): retries Docker SBOM attestation after
  transient failures.
- [`cargo-tool-install`](actions/cargo-tool-install/action.yml): installs a version-pinned Cargo
  tool with caching.
- [`common-setup`](actions/common-setup/action.yml): configures system packages, Rust and Python
  toolchains, caches, and optional disk or swap preparation.
- [`common-test-data`](actions/common-test-data/action.yml): downloads, verifies, and caches the
  large test data set.
- [`download-artifact-wheel`](actions/download-artifact-wheel/action.yml): downloads wheel artifacts
  from the current workflow run, verifies their digests, and retries failed downloads.
- [`generate-sbom-retry`](actions/generate-sbom-retry/action.yml): retries SPDX SBOM generation
  after transient failures.
- [`publish-wheels`](actions/publish-wheels/action.yml): publishes wheels and maintains the
  Cloudflare R2 package index.
- [`upload-artifact-wheel`](actions/upload-artifact-wheel/action.yml): uploads wheel artifacts to
  GitHub Actions.

## Workflows (`.github/workflows`)

- [`build.yml`](workflows/build.yml): plans CI scope, runs lint and test jobs, builds wheels, and
  publishes Python packages, Rust crates, and stable release assets. Python builds and tests cover
  3.13, 3.14, and 3.15.
- [`build-docs.yml`](workflows/build-docs.yml): dispatches documentation builds from `master` and
  `nightly`.
- [`cli-binaries.yml`](workflows/cli-binaries.yml): builds CLI archives for Linux, macOS, and Windows
  on `nightly` pushes and manual runs. Pushes to `nightly` also publish the archives to R2.
- [`codeql-analysis.yml`](workflows/codeql-analysis.yml): runs CodeQL analysis for Python and Rust.
- [`docker.yml`](workflows/docker.yml): builds, publishes, signs, and attests the multi-platform
  `nautilus_trader` and `jupyterlab` images.
- [`nightly-merge.yml`](workflows/nightly-merge.yml): fast-forwards `nightly` to the latest
  successful `develop` commit.
- [`nightly-tests.yml`](workflows/nightly-tests.yml): runs C ABI checks, Rust doctests, Python memory
  leak tests, standard-precision Clippy, extended network tests, deterministic simulation (DST)
  smoke tests, Cargo publication checks, docs.rs builds, crate feature combinations, Clippy on all
  targets including examples, and Miri.
- [`openssf-scorecard.yml`](workflows/openssf-scorecard.yml): publishes OpenSSF Scorecard results
  and uploads SARIF.
- [`performance.yml`](workflows/performance.yml): runs Rust tests and registered benchmarks on
  `nightly` pushes and selected CodSpeed benchmarks on pushes to `nightly` and `test-performance`.
- [`recover-release.yml`](workflows/recover-release.yml): manually resumes draft publication or
  verifies a published release using its tag and original `master` build run.
- [`security-audit.yml`](workflows/security-audit.yml): provides the change-aware supply-chain audit
  used by `build.yml`, plus non-`develop` pull request, scheduled, manual, and `test-security` runs.
- [`test.yml`](workflows/test.yml): runs script tests, pre-commit, Python tests, and Rust tests on
  Linux x86 for pushes to the protected `test` branch. Python tests cover 3.14 and 3.15. Rust tests
  use Python 3.14.

## Security

The [security architecture](../docs/developer_guide/security.md) covers the release threat model,
artifact integrity records, and verification flow. This section records CI-specific constraints.

### Change and dependency controls

- The `develop` ruleset requires one approving review for pull requests to `develop` and
  `develop_v1`. Core team review applies to workflows, composite actions, dependencies, build
  configuration, and scripts listed in the PR base branch's CODEOWNERS file
  ([`develop`](CODEOWNERS) or
  [`develop_v1`](https://github.com/nautechsystems/nautilus_trader/blob/develop_v1/.github/CODEOWNERS)).
  The `develop`, `master`, and `nightly` rulesets require signed commits. The `develop` and
  `master` rulesets also require status checks. A separate ruleset prevents release tag mutation.
- Pin external actions to a full commit SHA, with the canonical source URL immediately above the
  reference and the matching release tag as an inline comment. Adopt releases at least 14 complete
  days after publication. Run `make check-github-action-pins` to verify the pins before submitting
  changes.
- Docker base images and workflow service containers use immutable digest pins and follow the
  [container image cooldown](../SECURITY.md#dependency-intake-controls).
- Tool and dependency versions are pinned in the repository. Python dependency resolution applies
  the seven-day publication cooldown defined in `python/pyproject.toml`, and Rust crate updates
  observe the three-day cooldown defined in `Cargo.toml`.
- `security-audit.yml` runs `cargo audit`, `cargo-deny`, `cargo-vet`, `pip-audit`, OSV-Scanner, and
  Zizmor. CodeQL and OpenSSF Scorecard run in dedicated workflows.

### Execution boundaries

- Dedicated script tests must pass in CI before pre-commit begins, so important repository scripts
  are tested before pre-commit uses them.
- Workflows declare `contents: read` and `actions: read` by default. Jobs add the permissions
  they need. The CodeQL workflow also grants `security-events: write` for SARIF uploads.
- On pull requests, the script tests, pre-commit, Linux x86 wheel, and Linux x86 Rust jobs in
  `build.yml` use the self-hosted build pool only for same-repository, non-Dependabot pull requests
  with a known author. Fork, Dependabot, or incomplete pull request metadata routes these jobs to
  GitHub-hosted runners with read-only permissions. The workflow passes no configured repository
  secrets to these jobs. The Linux x86 wheel and Rust jobs use the read-only `GITHUB_TOKEN`
  to pull service images.
- `test.yml` accepts only pushes to `test` and uses the self-hosted build pool. The `test`
  ruleset restricts branch creation and requires pull requests and signed commits.
  Organization administrators can bypass that ruleset.
- `build.yml` cancels superseded pull request runs. Push runs use commit-specific workflow
  concurrency groups, so a later commit does not cancel an earlier candidate through that group.
- Jobs that write the stable release tag or GitHub release, including recovery, share a job-level
  concurrency group per tag. New jobs do not cancel a running job. Each group permits one pending
  job; a newer pending job cancels and replaces the earlier one.
- Jobs that publish wheels to R2, merge `nightly`, or dispatch documentation builds declare a GitHub
  Environment with a deployment branch policy: `r2-develop` (`develop`), `r2-nightly` (`nightly`),
  `release` (`master`), `nightly-merge` (`develop`), and `build-docs` (`master` and `nightly`).

### Publication integrity

- PyPI and crates.io publication uses short-lived OpenID Connect identities through Trusted
  Publishing. These jobs are bound to the protected `release` environment.
- Stable releases remain drafts until package indexes have been published and verified against the
  release assets. The workflow then attaches checksums, manifests, and provenance records before
  publishing the GitHub release.
- Recovery runs from `master` in the protected `release` environment. It validates the original
  source run, tag, package provenance, and registry contents before changing a draft. It uploads
  only missing assets, preserves matching assets and manifests, and stops on a mismatch.
  Manifest comparisons ignore only `generated_at`. Verification of a published release leaves
  its assets, notes, and publication state unchanged.
- Release integrity and publication jobs retain diagnostic artifacts for 30 days on failure or
  cancellation. Recovery retains diagnostics for every run. Successful reruns preserve earlier
  diagnostic artifacts.
- Container images receive keyless cosign signatures and SPDX SBOM attestations. The Docker
  workflow verifies both against the published image digest.

See [Releases](../docs/developer_guide/releases.md) for stable release ordering and partial-release
recovery, and [Security Policy](../SECURITY.md) for artifact verification commands.

### Network egress

Supported jobs use `step-security/harden-runner` with `egress-policy: block` by default. Shared
allow lists come from GitHub configuration variables, and workflows declare job-specific endpoints
inline.

- `STEP_SECURITY_EGRESS_POLICY`: selects the egress mode. Use `audit` only as a temporary fallback
  while expanding an allow list.
- `COMMON_ALLOWED_ENDPOINTS`: provides endpoints shared across workflows.
- `CI_ALLOWED_ENDPOINTS`: adds endpoints used by build, documentation, container, and scheduled
  test workflows, plus release recovery.
- `SECURITY_AUDIT_ALLOWED_ENDPOINTS`: adds endpoints used by security audit jobs and the nightly
  publication gate.

Store endpoint variables as single-line, space-delimited values. The pinned Harden Runner version
does not enforce newline-delimited values correctly in `block` mode.

Jobs that declare a GitHub Environment can override the repository or organization egress policy
with an environment-scoped variable. The shared audit's override check uses `r2-develop` for
`develop` pushes and `release` for `master` pushes. The nightly security gate uses `r2-nightly`.
The Zizmor and supply-chain jobs read repository and organization variables directly and do not
use deployment environments or environment secrets.

Fork pull requests and their called security audit jobs in `build.yml` use `audit` mode because they
cannot read the endpoint variables. Other workflows retain the configured policy and default to
`block`.

### Security gate override

The `SECURITY_GATE_OVERRIDE` environment-scoped configuration variable skips security
checks for one reviewed push commit. The shared audit reads it from `r2-develop` on `develop`
and `release` on `master`. The nightly publication gate reads it from `r2-nightly`.
Configure the variable on all three environments and set each to `disabled` during normal
operation. Remove any repository-scoped variable with the same name. Only repository admins
can configure environment variables, while users with write access can configure repository
variables.

An active value uses `<UTC expiry>@<full commit SHA>`, for example:

```text
2026-08-08T12:00:00Z@0123456789abcdef0123456789abcdef01234567
```

The expiry must use the exact `YYYY-MM-DDTHH:MM:SSZ` format and be no more than two hours in the
future when the gate checks it. The SHA must match the build commit. Missing, malformed, expired,
overlong, or mismatched values leave the normal audit rules in effect. An accepted override emits
a warning, skips the shared audit jobs or nightly scan steps, and passes that gate. On `master`,
if the release `cargo-deny` job accepts the override, it skips advisories and still checks
licenses, sources, and bans. The separate release `cargo-vet` job must still pass before tagging.
A canceled run or a failure in a required job, such as a stable release preflight check,
still blocks publication.

Security audits run as part of `build.yml`. The Zizmor and supply-chain jobs remain path-scoped for
ordinary pull requests and branch pushes, while `test-ci` and `test-pre-commit` force both jobs. The
development publication and stable release tag gate depend directly on the same build's audit
result. Nightly builds do not repeat the full audit; the nightly security gate runs its scans
before publication unless an override is active. Scheduled and manual audits run independently,
so the repository is still audited when no build runs. Pull request, scheduled, and manual audits
ignore the override.

A successful overridden development build is eligible for automatic promotion to `nightly`.
Nightly publication still requires its own security scans or a valid override on `r2-nightly`.

To approve a publication blocked by the shared audit or nightly security gate:

1. Review the failed audit and confirm that publishing the affected commit is acceptable.
1. Set `SECURITY_GATE_OVERRIDE` on the environment for the affected branch.
1. Re-run all build jobs for the same commit so the audit plan reads the override again.
1. Reset the environment variable to `disabled` after the publication completes.
