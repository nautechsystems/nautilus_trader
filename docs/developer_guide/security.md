# Security Architecture

This page defines the release and runtime security models for NautilusTrader. Use it to review
release integrity, assess runtime vulnerabilities, and plan security hardening.

Use this page with:

- [Supply chain policy](https://nautilustrader.io/security/supply-chain/), which states the public
  dependency and release integrity commitments.
- [Releases](releases.md), which documents the release workflow and checklist.
- [Security Policy](https://github.com/nautechsystems/nautilus_trader/blob/develop/SECURITY.md), which gives consumer-facing verification commands.
- [GitHub Actions overview](https://github.com/nautechsystems/nautilus_trader/blob/develop/.github/OVERVIEW.md#security), which documents CI/CD controls.

## Release security

This section explains how release artifacts are built, published, attested, and verified.

### Security goals

The release pipeline has four goals:

- Build every official artifact from a reviewed repository commit.
- Publish Python and Rust packages without long-lived package registry tokens.
- Attach checksums, manifests, and provenance before publishing the GitHub release.
- Give users enough public data to verify that downloaded artifacts match the release.

The GitHub release anchors package integrity. Stable releases attach wheel and
sdist assets to a draft GitHub release before any package index publish starts.
The pipeline publishes package indexes, verifies those indexes against the
GitHub release assets, attaches final integrity assets, then publishes the
GitHub release.

### Threat model

The pipeline defends against:

- Compromised or mutable third-party GitHub Actions, by pinning actions to commit SHAs.
- Accidental release from the wrong workflow, branch, or environment, by binding OIDC publishers
  to `nautechsystems/nautilus_trader`, `build.yml`, and the `release` environment.
- Long-lived package registry token theft, by using PyPI and crates.io Trusted Publishing.
- Registry propagation lag or partial re-runs, by making publish and verify scripts idempotent
  and retry-tolerant.
- Registry substitution or upload drift, by comparing PyPI and crates.io artifacts against
  release manifests and registry metadata.
- Silent manual crate recovery, by requiring explicit `CRATES_IO_MANUAL_PUBLISH_EXCEPTIONS`
  entries and recording those exceptions in `crates-manifest.json`.

The pipeline does not defend against:

- A malicious maintainer with permission to change release workflows and approve releases.
- A compromise of GitHub, PyPI, crates.io, or Sigstore that can forge the trust roots users rely on.
- A compromised end-user machine before verification runs.
- Runtime compromise of an exchange, broker, data provider, or user trading strategy.
- Bit-identical rebuild drift for wheels and sdists. The current guarantee is provenance and
  digest verification, not reproducible builds.

### Trust roots

- GitHub repository rules protect reviewed source, release branches, and release tags.
  Protected `master` and immutable `v*` release tags are the relevant records.
- GitHub Actions OIDC issuer provides short-lived workflow identities from
  `https://token.actions.githubusercontent.com`.
- GitHub `release` environment gates package publishing and release approvals.
  The environment restricts deployment to `master` and requires reviewer approval.
- **PyPI publishing**: Trusted Publishing releases wheels and sdist without a persistent token.
- **PyPI identity**: The publisher binds to repository `nautechsystems/nautilus_trader`, workflow `build.yml`,
  and environment `release`.
- **crates.io publishing**: Trusted Publishing releases Rust crates without a persistent token.
- **crates.io identity**: The publisher binds to owner `nautechsystems`, repository `nautilus_trader`,
  workflow `build.yml`, and environment `release`.
- **Sigstore**: Fulcio, Rekor, and TUF bind artifacts to OIDC identities and the transparency log.
- **Sigstore consumers**: GitHub artifact attestations, PyPI publish attestations, and Docker cosign
  signatures rely on this root.
- GitHub release immutability prevents post-publish asset and tag replacement.
  Published release assets and the release tag become immutable.

### Release flow

```mermaid
flowchart TD
    source["Reviewed commit on master"]
    gates["Release gates<br/>Rust suite + cargo-deny + cargo-vet<br/>Cargo publish + docs/features preflights"]
    wheels["Build wheels"]
    draft["Create tag and draft GitHub release"]
    sdist["Build sdist"]
    assets["Attach wheels and sdist to draft release"]
    registries["Publish PyPI and crates.io<br/>Trusted Publishing"]
    verify["Verify registries against release assets"]
    integrity["Attach SHA256SUMS, manifests,<br/>Sigstore bundles, DSSE envelopes"]
    publish["Publish GitHub release"]
    release_attest["Verify GitHub release attestation"]
    docker["Build, sign, and attest Docker images"]

    source --> gates
    source --> wheels
    gates --> draft
    wheels --> draft
    draft --> sdist
    sdist --> assets
    wheels --> assets
    assets --> registries
    registries --> verify
    verify --> integrity
    integrity --> publish
    publish --> release_attest
    source --> docker
```

The Docker workflow is separate from the package release workflow, but uses the same identity model. Image
signatures and SBOM attestations bind the image digest to the expected GitHub Actions workflow identity.

### Artifact records

| Artifact              | Published to                                                                        | Integrity records                                             | Provenance records                                                                                      |
| --------------------- | ----------------------------------------------------------------------------------- | ------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- |
| Python wheels         | GitHub Releases, PyPI, and the Nautech Systems index (`packages.nautechsystems.io`) | `SHA256SUMS`, per-asset `.sha256` files, `dist-manifest.json` | GitHub artifact attestations, PyPI publish attestations, `.sigstore` bundles, `.intoto.jsonl` envelopes |
| Python sdists         | GitHub Releases and PyPI                                                            | Same as wheels                                                | Same as wheels                                                                                          |
| Rust crates           | crates.io                                                                           | crates.io checksum, `crates-manifest.json`                    | crates.io `trustpub_data`, unless an explicit manual exception is present                               |
| Docker images         | GitHub Container Registry                                                           | Image digest                                                  | Sigstore cosign signatures, SPDX SBOM attestations                                                      |
| GitHub release record | GitHub Releases                                                                     | Published release assets, immutable tag                       | GitHub release attestation                                                                              |

The Nautech Systems package index publishes wheels only. Sdists are not published there.

### Consumer verification map

Detailed commands live in
[Verifying releases](https://github.com/nautechsystems/nautilus_trader/blob/develop/SECURITY.md#verifying-releases).
The checks below show the public data each consumer should verify.

#### Python wheels and sdist

Verify:

- The artifact digest matches `SHA256SUMS`, the per-asset `.sha256` file, or
  `dist-manifest.json`.
- The GitHub artifact attestation identity matches
  `nautechsystems/nautilus_trader/.github/workflows/build.yml` on `master` or `nightly`.
- The PyPI publish attestation reports repository `nautechsystems/nautilus_trader`,
  workflow `build.yml`, and environment `release`.

Example:

```bash
: "${VERSION:?Set VERSION to the Python package version}"
: "${ARTIFACT:?Set ARTIFACT to the release asset filename}"
TAG="v$VERSION"
REPO=nautechsystems/nautilus_trader
ISSUER=https://token.actions.githubusercontent.com
IDENTITY='^https://github\.com/nautechsystems/nautilus_trader/\.github/workflows/build\.yml@refs/heads/(master|nightly)$'

gh release download "$TAG" --repo "$REPO" --pattern "$ARTIFACT" --pattern "$ARTIFACT.sha256"
sha256sum -c "$ARTIFACT.sha256"
gh attestation verify "$ARTIFACT" \
  --repo "$REPO" \
  --cert-identity-regex "$IDENTITY" \
  --cert-oidc-issuer "$ISSUER"
```

For artifacts with publication recovery attestations, use the release notes' verification command with
`--predicate-type`. These attestations record the original build and later publication separately.
See [partial release recovery](releases.md#recovering-a-partial-release) for the recorded identities and
verification requirements.

#### PyPI publish provenance

Verify:

- PyPI file hashes match `dist-manifest.json`.
- PyPI provenance exposes the expected GitHub publisher identity.
- `pypi-attestations verify` accepts the downloaded file URL.

Example:

```bash
: "${VERSION:?Set VERSION to the Python package version}"
: "${ARTIFACT:?Set ARTIFACT to the release asset filename}"
PYPI_URL=$(curl -sS "https://pypi.org/pypi/nautilus_trader/$VERSION/json" | \
  jq -r --arg artifact "$ARTIFACT" '.urls[] | select(.filename == $artifact) | .url')

uv run --no-project --no-build --with pypi-attestations -- \
  pypi-attestations verify pypi \
  --repository https://github.com/nautechsystems/nautilus_trader \
  "$PYPI_URL"
```

#### Rust crates

Verify:

- The crates.io version checksum matches the downloaded `.crate` file.
- `trustpub_data.provider` is `github`.
- `trustpub_data.repository` is `nautechsystems/nautilus_trader`.
- `published_by` is `null`, unless `crates-manifest.json` records an explicit
  `manual_token_publish` exception.

Example:

```bash
CRATE=${CRATE:-nautilus-core}
: "${VERSION:?Set VERSION to the crate version}"
REPO=nautechsystems/nautilus_trader
VERSION_JSON=$(curl -sS "https://crates.io/api/v1/crates/$CRATE/versions" | \
  jq -c --arg version "$VERSION" '.versions[] | select(.num == $version)')
CRATE_SHA256=$(printf '%s\n' "$VERSION_JSON" | jq -r '.checksum')

printf '%s\n' "$VERSION_JSON" | jq -e --arg repo "$REPO" \
  '.trustpub_data.provider == "github" and .trustpub_data.repository == $repo and .published_by == null'
curl -sSL "https://static.crates.io/crates/$CRATE/$CRATE-$VERSION.crate" -o "$CRATE-$VERSION.crate"
test "$(sha256sum "$CRATE-$VERSION.crate" | cut -d ' ' -f 1)" = "$CRATE_SHA256"
```

#### Docker images

Verify:

- The mutable tag resolves to the digest you intend to run.
- The cosign signature identity matches the Docker workflow.
- The SPDX SBOM attestation is bound to the same image digest.

Example:

```bash
export IMAGE_BASE=ghcr.io/nautechsystems/nautilus_trader
export DIGEST=$(crane digest "$IMAGE_BASE:latest")
export IMAGE=$IMAGE_BASE@$DIGEST
export ISSUER=https://token.actions.githubusercontent.com
export IDENTITY='^https://github\.com/nautechsystems/nautilus_trader/\.github/workflows/docker\.yml@refs/heads/(master|nightly)$'

cosign verify "$IMAGE" --certificate-identity-regexp "$IDENTITY" --certificate-oidc-issuer "$ISSUER"
cosign verify-attestation \
  --type https://spdx.dev/Document/v2.3 \
  "$IMAGE" \
  --certificate-identity-regexp "$IDENTITY" \
  --certificate-oidc-issuer "$ISSUER"
```

### Manual recovery posture

Normal releases use Trusted Publishing only. Manual package publishing is a
last-resort recovery path after a partial release.

Rules for manual recovery:

- Prefer re-running the failed job or workflow when a registry or Sigstore verifier fails.
- Do not replace a release tag or GitHub release assets after publication.
- Do not silently accept manually published crates.
- If a crate must be recovered with a token, list each `crate@version` in
  `CRATES_IO_MANUAL_PUBLISH_EXCEPTIONS`.
- Record the exception in release notes and in `crates-manifest.json` with
  `release_status: "manual_token_publish"`.

No routine release path depends on a long-lived PyPI or crates.io token.

### Incident response posture

- PyPI publisher drift is detected by the PyPI provenance verifier. Stop
  publishing, fix the PyPI Trusted Publisher, and rerun verification.
- **crates.io publisher drift**: The trusted-publishing check or registry verifier detects it.
  Fix the settings and rerun. Reserve manual exceptions for partial recovery.
- GitHub release asset mismatch is detected by checksum or manifest verification.
  Stop the release before publication, or publish an advisory if assets already
  shipped.
- Sigstore, Rekor, or TUF lag is detected by retryable transparency errors.
  Retry with bounded backoff, then pause release sealing if lag persists.
- Sigstore trust root concern appears when attestation verification becomes
  ambiguous. Pause releases, verify against registry records, and rotate trust
  roots when supported.
- Workflow identity mismatch is detected by GitHub, PyPI, or cosign identity
  checks. Treat it as configuration drift or compromise until reviewed.
- **Manual crate publication**: When crates.io shows `published_by` instead of `trustpub_data`, record an
  explicit exception, the affected crates, and a preserved audit trail.

### SLSA posture

Python release artifacts carry build provenance through GitHub artifact attestations
and PyPI publish attestations. Docker images carry Sigstore signatures and SPDX SBOM
attestations. Rust crates rely on crates.io Trusted Publishing metadata and the
release `crates-manifest.json`.

This page does not assert a named SLSA level for all artifact classes. A future SLSA level claim must cite
this architecture and name the artifact classes that it covers. It must also include CI validation that the
published provenance parses as the claimed predicate type.

## Security runtime

This section defines the runtime threat model and security requirements for NautilusTrader. Use it to assess
vulnerabilities, plan hardening, and review changes at a runtime trust boundary.

### Scope

This model covers code that can affect a running backtest, sandbox, or live node:

- Trading, risk, execution, portfolio, and live-system components.
- Venue, broker, data, blockchain, and storage adapters.
- Network transports, protocol parsers, serialization, and cryptographic operations.
- Database, event-store, data-catalog, local-file, and object-store access.
- Rust, PyO3, C FFI, and plug-in boundaries.
- Configuration, credentials, logs, errors, and other diagnostic output.

The protected assets are:

- Authority to submit, modify, and cancel orders or blockchain transactions.
- Capital, positions, balances, and the controls that limit their exposure.
- API credentials, private keys, session tokens, signatures, and other authentication material.
- Order, fill, position, account, and reconciliation state.
- Confidential user data, stored market data, and proprietary strategy inputs.
- Availability of live execution, recovery, and risk controls.

### Trust model

| Subject                                 | Trust assumption                                                                | Security boundary                                                                                        |
| --------------------------------------- | ------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| Operator and deployment                 | Trusted to select code, configuration, endpoints, and credentials.              | Unsafe defaults, unintended credential disclosure, and environment confusion remain in scope.            |
| Strategies and Python application       | Trusted but fallible code in the node process.                                  | The process does not isolate a strategy from its own credentials, state, or execution authority.         |
| Native plug-ins                         | Trusted if a deployment loads them with the host's process privileges.          | Manifest checks cover declared ABI, schema, strings, and precision. They do not sandbox the plug-in.     |
| Venue, broker, and data peers           | Trusted only for the service identity and authority configured by the operator. | Their messages, timing, ordering, text, and numeric fields are untrusted inputs.                         |
| `BlockchainExecutionClient` RPC sources | One endpoint is authoritative, and two independent endpoints verify decisions.  | One source cannot authorize signing, rebroadcast, or a durable transition for this client.               |
| External message-bus publisher          | Untrusted unless authorized for the published data class and account scope.     | Registration gates normal republishing. It does not authenticate a publisher or grant account authority. |
| Network                                 | Untrusted, including when TLS protects confidentiality and integrity.           | An attacker can delay or drop traffic or divert a connection attempt. Application retries are separate.  |
| Persistent storage                      | An operator trust root for access control and durability.                       | Stored values can still be malformed, stale, incomplete, or incompatible.                                |
| Rust, PyO3, and C callers               | Safe Rust and typed Python calls follow their language contracts.               | Unsafe Rust and C callers must satisfy explicit memory, ownership, and lifetime requirements.            |

A malicious operator, strategy, Python application, native plug-in, or local process running as the same
operating-system user is outside the isolation model. Safe and fallible interfaces must reject invalid use
without exposing secrets beyond the caller's authority. Memory safety at an unsafe or C FFI boundary still
depends on the caller satisfying its documented contract.

A compromised venue or storage service can lie about its own state or withhold data. NautilusTrader cannot
establish the economic truth that such a service conceals. Its inputs must still remain within the parsing,
memory-safety, resource, state-transition, and diagnostic boundaries defined below.

### Security invariants

#### Execution authority and capital

- **Command authority**: Lower-trust input can create, modify, cancel, or retry a live command only through
  an authorized execution path.
- **Risk controls**: Submit and modify commands must pass configured validation and risk checks before
  reaching a client.
- **Narrower authority**: A recovery or administrative path must define and test its permitted transitions.
- **Reduce-only orders**: The execution client must encode an enforceable equivalent of `reduce_only=true`
  or reject the order. A risk bypass must not remove this restriction.
- **Safe retries**: Retry state changes only when the protocol guarantees safety for the full window.
- **Uncertain delivery**: A timeout, disconnect, or lost response after a write may have started does not
  prove delivery failed.
- **Pre-write failure**: A proven pre-write failure keeps its documented local outcome.
- **Unknown outcomes**: A local terminal result after documented retry or missing-order checks never implies
  venue confirmation.
- **Missing venue evidence**: Never confirms a rejection, cancellation, fill, or flat position.
- **Cancellation evidence**: An event alone may not distinguish local resolution from a venue cancellation.
- **Cancellation records**: Consumers that need this distinction must preserve reconciliation inputs and
  operational logs.
- **Identity binding**: Bind order, account, client, venue, and strategy identities to each command and event.
  Untrusted identifiers cannot select another account or client.
- **Startup identity**: A missing cached client origin warns and reconciles for compatibility. A conflicting
  origin stops node startup before reconciliation applies the reporting client's mass status.
- **Origin preservation**: Preserve an existing origin. Never apply the startup compatibility exception
  to a new command.
- **Recovery**: Preserve command and trade identities. Missing or incomplete local state must not cause a
  state-changing command to replay.
- **Duplicate fills**: With a retained trade ID, a repeat cannot add quantity. A price correction can restate
  economics without quantity.
- **Lost fill evidence**: Without retained state and venue history, prior quantity application is unknown.
- **Startup barrier**: With startup reconciliation enabled, an unresolved in-scope explicit position report
  must prevent actors and strategies from starting.
- **Environment selection**: Configuration, examples, and tests must select node mode and venue environment
  separately and explicitly.
- **Execution examples**: Examples intended to simulate execution must use non-live routing. A live-data tool
  must not build an execution client or state-changing path.

The [execution policies](../concepts/execution/policies.md) define command outcomes, retry safety,
persistence timing, and reconciliation authority in detail.

#### Credentials and cryptography

- **Diagnostic output**: Never expose secret material. Redact credential identity by default; use a masked
  API key only when operational correlation requires it.
- **Diagnostic surfaces**: Apply this policy to logs, errors, `Debug`, `Display`, Python representations,
  metrics, and serialized diagnostics.
- **Diagnostic URLs**: Show only a public origin; omit user information, paths, queries, and fragments. Redact
  a sensitive origin fully.
- **Wire authentication**: Requests can carry the authentication required by the protocol.
- **Secret lifetime**: Use a redacting, zeroizing owner where supported. Expose plaintext only to its consumer
  and avoid unnecessary copies.
- **Signing input**: Sign the exact canonical bytes required by the protocol. These can include the method,
  path, query, headers, body, time, nonce, domain, and network identity.
- **Signing normalization**: Protocol normalization must not change the signed meaning.
- **Replay protection**: Apply protocol-specific nonce, time, expiry, and request-identity rules. Generate
  security-sensitive randomness with a cryptographically secure source.
- **Fail-closed behavior**: Authentication, signature and certificate verification, and key parsing must fail
  closed without an unauthenticated fallback.
- **Redirects**: Requests carrying credentials or signed payloads must reject redirects. Errors must omit
  user information, paths, queries, and fragments.
- **Blockchain verification**: Each authorizing read must pass its rule across all three sources. The rule can
  require unanimity or a documented conservative aggregation.
- **Signed transactions**: Only the authoritative endpoint can receive signed transaction bytes.
- **Signer ownership**: One live `BlockchainExecutionClient` at a time owns the signing key.
- **Signer restore**: A restored database can resume only after the original deployment is offline.
- **Restore identity**: A restored database needs the original deployment ID and complete key inventory.
  Never share the signer with another database copy.
- **Test vectors**: Preserve deterministic vectors where signatures are deterministic and verification vectors
  where valid signatures can vary.

The [adapter credential policy](adapters.md#credentials-and-secret-handling) defines the shared secret types,
redaction rules, and transport requirements.

#### Network and protocol input

- **Protected transport**: Across every untrusted hop, sensitive traffic must authenticate the peer and
  protect confidentiality and integrity.
- **Sensitive traffic**: Includes credentials, signatures, private account data, and live commands.
- **Plaintext transport**: Use only behind a boundary that supplies the missing protections.
- **Loopback exception**: A canonical loopback URL is allowed only for a direct connection to a trusted local
  listener.
- **Transport availability**: No transport boundary guarantees availability.
- **Untrusted input**: Treat every remote byte and field as untrusted.
- **Invalid input**: Parsers, decoders, decompressors, and state machines must reject invalid records or
  transitions without panic, undefined behavior, or partial application.
- **Sibling records**: Preserve independent valid records after rejecting one. Emit a valid fill even when
  its sibling order classification is unknown.
- **Resource budgets**: Bound messages, frames, bodies, decompression, queues, retries, history, and work.
  Count bytes when size varies and define safe exhaustion behavior.
- **Exhaustion**: Never silently lose a required state transition or let replenishing input monopolize the
  runtime.
- **Reconnect authentication**: Invalidate the old session. Buffered authenticated messages must wait for
  the new session or fail without sending.
- **Reconnect replay**: Subscription intent can survive reconnect. Adapters must choose command send semantics
  that do not replay uncertain delivery.
- **Deferred commands**: A command whose write never started can make its first send after reauthentication.
  Frames bound to a retired connection epoch must not replay.
- **Remote text**: Bound text sent to strategies, logs, metrics, or terminals. Exclude control characters,
  markup, secrets, and false local reason codes.
- **Endpoint selection**: Operator endpoints and proxies are trusted. Remote data needs an explicit,
  constrained capability to select a URL, proxy, local service, or file path.
- **External publishers**: Authorize message-bus publishers for the data class and account scope they can
  update. Registration and successful decoding do not establish authority.

See [Networking](../concepts/networking.md) for transport behavior and
[bounded resource use](design_principles.md#bounded-resource-use) for overload requirements. The
[blockchain execution contract](../integrations/blockchain.md#execution) defines its three-source trust model,
and [external egress and ingress](../concepts/message_bus.md#external-egress-and-ingress) defines the external
message-bus wire boundary.

#### Databases, files, and object storage

- **SQL scalars**: Encode untrusted values with bound parameters or a typed form that cannot alter syntax.
- **SQL expressions**: A caller-authored expression grants that caller SQL authority. Lower-trust text must
  not reach it.
- **SQL identifiers**: Use a closed set or dialect-correct validation and quoting.
- **Database permissions**: Grant roles and credentials only the access their lifecycle needs. Preserve those
  grants through initialization, migration, operation, and teardown.
- **Path containment**: For operations confined to a configured base, normalize lower-trust paths and keys,
  then reject any result outside that base.
- **Explicit files**: An API that accepts caller-selected query files grants that trusted caller path-selection
  authority.
- **Path escapes**: Within contained operations, reject encoded traversal and symlink or scheme escapes after
  normalization.
- **Loaded data**: Validate type, size, schema, version, and identity before mutation.
- **Partial records**: Invalid or partial data cannot become a complete order, fill, position, catalog, or
  recovery record.
- **Durability**: Never report a failed write, migration, or transaction as committed. Distinguish durable
  evidence from queued or in-memory state.
- **Blockchain intent**: Before broadcast, `BlockchainExecutionClient` persists the intent, nonce,
  authenticated payload, and local hash in contract order.
- **Blockchain broadcast record**: `BlockchainExecutionClient` must persist the attempt before sending.
  An asynchronous cache write is insufficient.
- **Storage diagnostics**: Displayed URLs, connection strings, errors, and diagnostics must redact passwords,
  tokens, credential identity, paths, and query parameters.
- **Storage connections**: The connection API can receive the real credential-bearing value.
- **Destructive targets**: Resolve the exact target before deletion or replacement. Reject empty values, root
  paths, unresolved variables, and unvalidated prefixes.

#### Native and language boundaries

- **Unsafe Rust**: State and preserve every memory- and thread-safety invariant. An assertion alone cannot
  make untrusted input satisfy an unsafe precondition.
- **C FFI**: Preserve layout, allocation provenance, ownership, alignment, lifetime, and exactly-once release.
  Panics must not unwind across `extern "C"`.
- **PyO3**: Convert invalid input and operational failures into Python exceptions. Panics must not cross the
  Python boundary.
- **Plug-in manifests**: Validate manifests and boundary values before use. Compatibility does not establish
  trust.
- **Native plug-ins**: Manifest validation is not a security control. Never load an untrusted native library.
- **Cross-language data**: Preserve native domain validation, state-transition rules, and resource limits
  during deserialization and callback dispatch.

See the [FFI memory contract](ffi.md) and [plug-in artifact contract](plugins.md) for the caller obligations
at those boundaries.

#### Configuration and diagnostics

- **Defaults**: Missing, malformed, or ignored configuration must choose the lower-authority behavior unless
  a documented compatibility contract requires another result.
- **Environment fallback**: Never mix credential namespaces, accounts, deployments, or networks.
- **Diagnostic context**: Keep enough context to identify the failed boundary without exposing secrets or
  repeating unbounded attacker-controlled content.
- **Swallowed failures**: Diagnose possible data loss, stale protection, or unknown execution state. Do not
  re-log a secret-bearing failure at a less protected layer.
- **Redaction coverage**: Apply the successful path's policy to debug, trace, serialization, and exceptions.

### Known limitations

The runtime has known limits that reviews and hardening work must preserve accurately:

- **Command delivery**: Live commands are not exactly once. Some adapters can retry commands that fail the
  shared safety test.
- **Persistence timing**: Cache and event-store writes can lag venue transport. A process can fail after the
  venue receives a command but before local state becomes durable.
- **Blockchain exception**: `BlockchainExecutionClient` uses a stricter
  [persist-before-broadcast](../integrations/blockchain.md#persist-before-broadcast) contract.
- **Resource bounds**: Some live channels and retained paths remain unbounded. Limits vary by component and
  transport.
- **Adapter backpressure**: Some live event channels are intentionally unbounded under the
  [adapter contract](adapters.md#backpressure).
- **Bounding changes**: Require a shared design, not an adapter-local limit.
- **Blockchain readiness**: `BlockchainExecutionClient` is not production-ready. Unsupported order operations
  fail closed.
- **Production defaults**: Some live-node and adapter configurations default to production. Omission does not
  mean testnet or sandbox.
- **Process isolation**: Strategies, Python applications, and native plug-ins share the trusted process and
  its operating-system permissions. The runtime does not sandbox them.
- **C FFI callers**: Memory safety depends on callers meeting the ownership and lifetime contract.
- **Duplicate fills**: Protection depends on retained trade identities. Without them and venue history,
  recovery cannot infer exactly-once quantity application.
- **External evidence**: A trusted store or venue can provide false or incomplete data. Reconciliation can
  use only available protocol evidence.
- **External publishers**: Type registration does not authenticate publishers, and Redis ingress supplies no
  provenance. Deployments must control stream writers.
- **HTTP diagnostics**: Shared-client redaction omits its own origin context. Lower-layer TLS errors and
  dependency logs can still include the hostname.
- **PostgreSQL CLI diagnostics**: The masked connection string hides the password but retains the username,
  host, port, and database path.

These limits are not blanket accepted risks. A change that increases exposure, removes a compensating
control, or makes a lower-trust input reach a known limit can still introduce a reportable vulnerability.

### Reportable findings and severity context

A security finding requires a realistic boundary violation. This can start with a lower-trust actor or input,
or with protected data reaching a lower-trust recipient during ordinary operation. A correctness defect
becomes security-relevant when it exceeds intended authority, affects capital or protected state, exposes
confidential data, corrupts memory, or causes material loss of availability.

| Finding class                  | Reportable effect                                                                               | Severity increases when                                                             |
| ------------------------------ | ----------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| Execution authorization        | Creates or changes a live command without the intended authority or risk decision.              | The path is remote, uses default configuration, or can affect real capital.         |
| Replay or duplicate execution  | Repeats a state-changing request without a protocol-level safety guarantee.                     | An attacker can induce retries or the duplicate is difficult to reconcile.          |
| Credential exposure            | Reveals a key, token, secret-bearing URL, or signed payload with remaining broadcast authority. | The material permits trading, withdrawal, signing, broadcast, or cross-account use. |
| Authentication or cryptography | Accepts a forged identity, invalid signature, replay, downgrade, or wrong domain.               | The failure grants transaction authority or exposes private account data.           |
| Memory safety                  | Lets untrusted input cause undefined behavior across Rust, FFI, PyO3, or a plug-in.             | The input is remotely reachable or can produce code execution.                      |
| Storage or path isolation      | Injects a query or reads, writes, replaces, or deletes outside the intended target.             | The target contains credentials, executable code, or live recovery state.           |
| State integrity                | Applies malformed, stale, or misbound data as authoritative trading state.                      | Recovery or risk controls consume the corrupted state without failing closed.       |
| Availability                   | Lets bounded attacker input exhaust resources or stop a live protection indefinitely.           | The path is unauthenticated, low-cost, persistent, or blocks safe recovery.         |

The following cases do not establish a vulnerability by themselves:

- **Trusted code**: A strategy or plug-in deliberately uses authority already granted to the process.
- **Operator configuration**: A trusted operator supplies an unsafe endpoint, credential, permission, or
  deployment setting.
- **Venue facts**: A venue reports false economic facts that NautilusTrader cannot verify independently.
- **Development paths**: A test, example, or tool fails without a path to production assets or users.
- **Correctness**: A defect has no lower-trust trigger and does not weaken a security control.

An unsafe default, accidental disclosure to a lower-trust recipient, misleading configuration contract,
cross-boundary data leak, or failure to contain malformed input can make any of these cases reportable.

### Hardening priorities

Review boundaries in this order unless evidence shows a more urgent reachable risk:

| Priority | Boundary                         | First checks                                                                                   |
| -------: | -------------------------------- | ---------------------------------------------------------------------------------------------- |
|        1 | Execution authority and recovery | Risk bypass, retry safety, command identity, unknown outcomes, and reconciliation authority.   |
|        2 | Credentials and signing          | Secret lifetime, redaction, canonical payloads, nonce and expiry rules, and redirect policy.   |
|        3 | Network and protocol input       | Peer authentication, parser failure, size limits, decompression, queues, and reconnect state.  |
|        4 | Databases and file operations    | Query construction, grants, path containment, schema validation, durability, and deletion.     |
|        5 | FFI, PyO3, plug-ins, and unsafe  | Ownership, lifetime, panic containment, ABI validation, and attacker-controlled preconditions. |
|        6 | Configuration and diagnostics    | Environment selection, credential fallback, unsafe defaults, log injection, and redaction.     |

Supply-chain controls remain important, but the existing
[security policy](https://github.com/nautechsystems/nautilus_trader/blob/develop/SECURITY.md) and
[release security](#release-security) already define their threat model and verification paths.

### Assurance requirements

A security fix must name the invariant it restores and add the smallest test that proves the reachable
failure no longer crosses that boundary. Use the test type that matches the risk:

- **Unit and property tests**: Validation, state transitions, path rules, redaction, and exact signing input.
- **Cryptographic vectors**: Deterministic hashes and signatures, plus verification of randomized signatures.
- **Boundary tests**: Malformed input and limit values for parsers, decoders, serializers, and FFI metadata.
- **Fuzzing**: Remote byte streams, complex decoders, signing payloads, and path normalization.
- **Integration tests**: Transport policy, redirect rejection, database permissions, transactions, persistence
  recovery, and process-boundary failures.
- **Conformance tests**: Invariants shared by every venue implementation.

Tests must assert the protected outcome, not only that the operation returns an error or avoids a panic. Do
not add production flags, branches, accessors, or weaker defaults only to make a security test possible.
