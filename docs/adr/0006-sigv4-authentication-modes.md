# ADR-0006: SigV4 authentication, an explicit anonymous opt-out, and signed payloads by default

Status: Accepted

## Context

The design requires that no request without a valid signature reaches data
(`docs/design/overview.md` §3), and that `aws s3`, the official SDKs, rclone, and
curl work unchanged (§1). Those clients sign with AWS Signature Version 4, in two
forms: an `Authorization` header, or presigned query parameters.

Phase 1a ran without authentication on purpose, so the storage paths could be
proven first, and its tests drive the application directly. The service now has to
be safe to start on a private cloud without that history becoming a default.

A SigV4 signature covers the body only through the hashed-payload value
(`x-amz-content-sha256`). A client may send `UNSIGNED-PAYLOAD`, leaving the body
unprotected; a generic signer that is not S3-aware may omit the header entirely.

## Decision

- `vnrt-auth` is its own adapter (ADR-0001). It depends on crypto crates only,
  sees a request as method, raw path, raw query, and headers, and returns a
  verified access key plus the payload promise, or a refusal. The HTTP layer maps
  refusals to S3 errors.
- Two authentication modes, chosen explicitly in the app state:
  - **SigV4** (header form and presigned URLs). Credentials come from
    `--access-key`/`--secret-key` pairs or `VNRT_ACCESS_KEY`/`VNRT_SECRET_KEY`;
    the region from `--region` (default `us-east-1`). Signed streaming bodies
    (`STREAMING-*`) are refused with `501` until the next unit implements them.
  - **Anonymous**, only behind `--allow-anonymous`. Without credentials and
    without that flag, the binary refuses to start, before touching the data
    directory. An anonymous start logs a warning every time.
- Authentication runs before routing, before any handler, and before the body is
  read. Refusals: `403 AccessDenied` (no signature, malformed or wrong-scope
  credential, expired presigned URL), `403 InvalidAccessKeyId`,
  `403 SignatureDoesNotMatch`, `400 RequestTimeTooSkewed` beyond ±15 minutes,
  `400 AuthorizationHeaderMalformed`, and `400 AuthorizationQueryParametersError`
  for malformed presigned parameters (including `X-Amz-Expires` above 604800).
- The access key is looked up first; then the signature is computed and compared
  in constant time.
- Payload hashing is required by default. `x-amz-content-sha256` must be a
  SHA-256 that matches the body, or `UNSIGNED-PAYLOAD`. A missing header is
  `400 InvalidRequest` unless `--allow-unsigned-payload` is passed, in which case
  the request is verified as `UNSIGNED-PAYLOAD`. Presigned URLs default to
  `UNSIGNED-PAYLOAD`, as in S3.
- The body hash is computed in the existing digest pass of `vnrt-core`, next to
  MD5 and CRC32C, while the body streams into the blob store. A mismatch is
  `400 XAmzContentSHA256Mismatch`: the fresh blob is deleted and no metadata is
  written (ADR-0003), so a tampered upload never becomes visible.
- A signature proves who signed a request, never what they may do; authorization
  is phase 3.

## Alternatives

- **Anonymous by default, authentication opt-in.** Rejected: a forgotten flag
  would expose every object to anyone who can reach the port.
- **Accept a missing `x-amz-content-sha256` by default.** Rejected: an unsigned
  body can be rewritten by anyone on the network path while the signature still
  verifies. Clients that need it opt in per deployment.
- **Buffer the body to check its hash before storing it.** Rejected: it breaks
  the bounded-memory rule for objects up to 5 GiB. Hashing while streaming and
  discarding after the fact costs one blob write for a rejected upload, which only
  a client holding a valid key can trigger.

## Consequences

- Every deployment needs credentials, or an explicit and loudly logged opt-out.
- `App::new` starts anonymous so storage tests stay independent of signing; the
  binary is the gate that refuses to run that way silently.
- Interoperability is pinned by the published AWS SigV4 examples in the
  `vnrt-auth` tests and checked against curl's `--aws-sigv4`.
- Tampered uploads with a signed hash cost a blob write and a delete, never a
  visible object.
