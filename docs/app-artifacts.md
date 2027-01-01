# Identity-addressed app artifacts

This API stores integrity-checked bytes under canonical identities in the
existing `app_packages` Object Store. A signed publication additionally requires
a currently authorized publisher to sign the exact identity, size, and digest
(see SPEC §2.13.4.3). Neither publication nor readback authorizes deployment.
The API does not infer host platform, inspect embedded package identity, or
promote legacy records.

Agents never read this store. Approved artifacts reach them through the
dedicated, opt-in `deployment_artifacts` store; see
[deployment artifact delivery](deployment-artifact-delivery.md).

## Authorization and enabling publication

All routes require normal backend HTTP authentication and the Apps feature.
Publication additionally requires operator (or admin). Metadata and downloads
allow viewers with Apps. Publication is disabled by default (503).

Before setting backend environment `KANADE_APP_ARTIFACT_PUBLICATION=backend-exclusive`,
the operator must provision and verify broker authorization: only the backend
service principal and trusted administrators may publish `$O.app_packages.>` or
mutate/purge/delete/update `OBJ_app_packages`. No other service or operator client
may hold those credentials or equivalent wildcard JetStream administration grants.
The existing role-based `configs/nats-server.users.conf` gives those operations to
the backend; the shared-token configuration cannot enforce this boundary and must
not enable publication. This environment value is an explicit deployment
attestation, **not** automatic discovery or proof of broker permissions. Credential
isolation/provisioning is external to this slice. Compromised backend/admin
credentials remain outside the immutability guarantee. CAS alone cannot prevent
an unconditional Object Store put, rollup, stream purge, or broker administrator.

Publication also checks that the backing stream has no expiry/message eviction
and uses discard-new. Capacity exhaustion fails the upload; it never evicts a
committed artifact. Existing storage capacity settings still apply. Do not change
retention or broker grants while publication is enabled.

The backend's cap reconcile (boot and `server_settings` save) treats
`app_packages` as non-evicting: it sets the stream to discard-new, and refuses a
cap below the bytes already stored. The settings save is rejected with 409
before anything is persisted; the boot reconcile logs the refusal and leaves the
stream unchanged. A full bucket rejects new uploads instead of dropping stored
artifacts, including those pinned by pending or approved deployment plans. This
cannot stop a broker administrator or an out-of-band stream update.

To admit signed uploads, also set `KANADE_APP_ARTIFACT_PUBLISHER_TRUST_DIR` at
backend startup to an absolute, protected local directory with the pinned root
and applied root-signed state from the existing `kanade app trust-store-*`
commands (see [the trust contract](package-manifest.md)). Use the backend service
identity for that store. Missing, expired, corrupt, or unsupported storage fails
closed for signed uploads; the generic path-based store is unavailable on
Windows. This API does not deliver trust or change the unsigned path.

## Producers and consumers

- `kanade app publish-artifact` publishes by explicit identity.
  `release-extras.yml` can additionally publish the Windows client under
  `client/<version>/windows-x86_64-msvc.exe` next to its legacy upload; it is off
  unless the repository variable `KANADE_ARTIFACT_PUBLICATION` is `true`. This
  is publication only, not delivery.
- `kanade app fetch-artifact --identity id.json --output file` reads the
  committed metadata, requires the identity to match, streams the bytes, and keeps
  the output only when size and SHA-256 match. It never overwrites a file.

## HTTP contract

`POST /api/app-artifacts` accepts multipart in this order:

1. `metadata`: JSON, at most 4096 bytes, containing exactly `identity` and
   `integrity` as below. Shared validators reject unknown fields, unsupported
   combinations, noncanonical versions/digests, and agent app-package identities.
2. Optional `manifest`: exact bytes of the signed v1 manifest, at most 8192 bytes.
3. `file`: raw bytes (filename has no identity meaning). Nonempty, within the
   existing app-package body limit, with the declared size and SHA-256.

```json
{"identity":{"role":"cli","version":"1.2.3","os":"linux","arch":"aarch64","distro_abi":"musl","format":"tar_gz"},"integrity":{"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","size_bytes":3}}
```

CLI opt-in: `kanade app publish-artifact --identity identity.json package.tar.gz`
reads the explicit shared `ArtifactIdentity` JSON, computes size/SHA-256 by streaming
the file, uploads metadata first, and verifies both metadata and downloaded bytes.
It does not infer a version/platform or change `kanade app publish` behavior.

Example using a metadata file and the existing API authentication token:

```sh
curl --fail-with-body -H "Authorization: Bearer $TOKEN" \
  -F metadata=@metadata.json -F file=@package.tar.gz "$BACKEND/api/app-artifacts"
curl --fail-with-body -H "Authorization: Bearer $TOKEN" \
  "$BACKEND/api/app-artifacts/cli/1.2.3/linux-aarch64-musl.tar_gz/metadata"
curl --fail-with-body -H "Authorization: Bearer $TOKEN" \
  "$BACKEND/api/app-artifacts/cli/1.2.3/linux-aarch64-musl.tar_gz" -o retrieved.tar.gz
```

Success returns 200 with the accepted metadata, plus
`signed: {manifest_sha256, publisher_key_id}` for a signed record. Send
`-F manifest=@package.manifest.json` between the metadata and file fields to
submit a signed upload; the existing CLI publication command remains unsigned.
Exact replay requires the same body, metadata, and manifest presence and raw bytes
(including the optional newline). It verifies the body and reauthorizes the signed
request without another Object Store write. A conflicting valid publication
returns 409. Malformed multipart, invalid signatures, or size/digest mismatches
return 400. A revoked, unknown, or out-of-window publisher returns 403. Unusable
trust or storage returns 503. If the broker definitively rejects the commit
message as oversized, the backend still checks for a concurrent winner. If the
lookup finds no winner or fails, and no earlier send remains unresolved, the API
returns 413. Do not retry unchanged unless the broker's message-size limit has
been corrected. No force overwrite or delete API exists.

`GET /api/app-artifacts/{role}/{version}/{package}/metadata` reads the committed
record directly. All reads check canonical identity, Object Store digest, size,
and non-link/nondeleted metadata and, for signed records, reverify the stored
manifest digest, signature, and binding to that record. `GET` at the same
artifact path with `/manifest` returns the exact committed manifest as JSON.
An absent artifact or an unsigned record's `/manifest` returns 404.
Metadata and manifest reads do not read package bytes or authorize the publisher
against current trust; they report historical publication evidence.
`GET /api/app-artifacts/{role}/{version}/{package}` additionally performs a bounded
memory full read-back verification before streaming a second read. Corruption
fails before HTTP success; the streamed read verifies size/digest too, with a 30-second per-chunk inactivity timeout.
These routes do not support Range. Clients should still validate downloaded size
and SHA-256 before use. Backend traffic is twice the object size per download.

## Commit, interruption, retry, and maintenance

Each upload uses a unique four-segment staging object
`__uploads/app/<uuid>/bytes`; legacy two-segment API routes cannot address it.
The backend compares Object Store's streamed size/digest with the declaration and
reads the staged bytes back through a SHA-256/size verifier. It then publishes one
standard Object Store `ObjectInfo`, embedding the accepted metadata in
`metadata["kanade.artifact.v1"]`, to the canonical metadata subject using
`Nats-Expected-Last-Subject-Sequence: 0`. The first accepted message is the
only discovery/commit point, even if its acknowledgement is lost. Its nuid
references only that upload's chunks.
For signed uploads the record includes the original manifest, its digest, and
the public key used to verify it. Authorization and signature checks run before
staging and again before each CAS send. Trust updates are not atomic with
JetStream: a revocation cannot undo a CAS already sent. After a lost
acknowledgement, a lookup that confirms the same upload and publication recovers
success. For signed records, the audit uses the authorization of the attempt
identified by the committed record, not the retry's authorization. If that
attempt cannot be identified, the API returns 503 and retains staging and chunks.
A matching record committed by a different upload still requires current
authorization.
Standard Object Store get/list and the metadata projector remain compatible.
Readers cannot discover an unfinished upload through the identity API.

Concurrent losers reconcile against the winning record: identical publications
succeed and conflicting publications fail. Only a loser's known unreferenced
chunks are deleted. Success purges only the private staging metadata, never its
now-committed chunks. A lost or uncertain commit acknowledgement triggers a
lookup. If no commit is visible after an uncertain send, the backend retries the
conditional write once with the same publication and chunks. A definitive
message-size rejection with no earlier unresolved send allows best-effort cleanup
of unreferenced staging and chunks, even if the winner lookup fails. If an
earlier send remains unresolved, neither a size rejection on the retry nor an
empty or failed lookup proves the first send failed. Unresolved outcomes retain
staging and chunks and return 503. Retry the entire request with the same metadata
and bytes: a committed result becomes an idempotent success after reauthorization.
Validation failures clean up staged objects best effort.
Cancellation/crash during upload can leave chunks without metadata; cancellation
at commit can leave staging metadata sharing chunks with a committed object.

There is deliberately **no live sweeper**: age is not proof that an upload cannot
still commit. For reclamation, disable publication and stop **all** backend writers,
ensure outstanding broker requests have completed, snapshot the stream, enumerate
all committed canonical ObjectInfo nuid references, and remove only unreferenced
staging/chunk subjects. Never use ObjectStore delete on a staging object whose
nuid is referenced by a committed record. Clean stale staging metadata separately.
No reclamation command is supplied here. Restore capacity before retrying uploads.

All HTTP app-package mutations remain limited to validated two-segment legacy
keys. The legacy list hides canonical and staging records; legacy publish still
overwrites and legacy download/list/delete semantics are preserved. Other backend
Object Store APIs operate on different buckets. Agent release/rollout keys,
fleet scripts, bootstrap flows, and shell jobs are unchanged.

Deployment plan registration, approval, and the backend execution gate each
check a single committed ObjectInfo. Its identity, artifact SHA-256 and byte
count must match the plan. The record must also carry a valid signed manifest
whose exact committed bytes (including any final newline) hash to the plan's
`manifest_sha256`. An unsigned record, an inconsistent signed record, and a
valid record with a different manifest digest produce distinct refusals:
HTTP 422 at registration or the gate, 409 at approval. A store lookup failure
returns 503. A match is historical evidence about the signed publication, not
current publisher authorization, verification of the package bytes at execution,
or permission to deliver. Current trust requires Agent-side package admission;
even a matching plan still stops at the handler-unavailable barrier.

Unsigned publications remain readable. Existing plans that reference them can
still be listed, read, and revoked, but cannot be approved or dispatched, even
if previously approved. Neither plan content nor publications are rewritten.
Publish a signed artifact under a new identity and create a new plan instead.
**All** new-namespace mutation/deletion remains disabled, including replacing an
existing identity or adding a signature after publication. This is conservative
retention, not reference-aware GC.

## Passive inventory (stage 1c)

Every five minutes the existing app-package metadata watcher schedules an
observation in backend logs from a snapshot of the metadata-only replay and live
events, without scanning chunk subjects, changing HTTP responses or migrating
SQLite. Observations run separately from projection, with at most one in flight
and a 30-second asynchronous timeout; skipped or timed-out observations are
not evidence of completeness.
The report distinguishes consistent committed metadata, inconsistent records,
legacy names, staging names and unknown names; it reports duplicate declared
identities, shared nuids and stored plan reference problems separately as
`Missing`, `IntegrityMismatch` or `Inconsistent`.
Expired and revoked plans are included. The observer does not enforce the plan's
expected manifest digest or inspect the package bytes.

The observation may be partial or stale during replay, watch errors, concurrent
writes or manual stream purges. Metadata consistency is not byte verification;
the existing download verifier remains responsible for verifying actual bytes.
Chunks without metadata are not observable. All observed references, including
unreferenced committed records, staging and inconsistent records, remain retained.
No deletion eligibility, garbage collection, legacy promotion or new mutation
path is introduced. Existing legacy behavior and publication constraints remain.

Issue #1722 remains open: CI producer and CLI consumer migration, verified legacy
Windows alias snapshots, reference-aware garbage collection,
retirement of legacy writes and full acceptance testing remain outside this slice.
