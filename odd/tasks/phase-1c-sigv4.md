# phase-1c-sigv4 — request authentication

Phase 1c, first half: header-signed and presigned requests. Signed *streaming*
bodies (`aws-chunked` with a signature per chunk and trailing checksums) are the
next unit and are explicitly out of scope here.

## Specs

S1 (docs/design/overview.md §2): "SigV4 authentication, including presigned URLs and
signed streaming uploads." This unit delivers the header form and presigned URLs.

S2 (docs/design/overview.md §3): "Security | No request without a valid signature
reaches data. Authentication is a mandatory layer." Once credentials are configured,
a request with no signature, a wrong signature, an unknown key, or a stale timestamp
must never reach a handler.

S3 (ADR-0001): authentication is its own adapter. `vnrt-auth` depends on `vnrt-core`
and crypto crates only; it must not touch HTTP, storage or protocol types.

S4 (docs/design/overview.md §2, non-goals): "No full AWS IAM policy language... No
ACLs." A signature proves *who* signed, never *what* they may do: authorization
arrives in phase 3.

S5 (docs/design/overview.md §1): "Compatibility | Works with `aws s3`, the official
SDK, and rclone." The signature algorithm must interoperate with another
implementation, verified against the published AWS test vectors and against curl
8.20's `--aws-sigv4`, never only against itself.

S6 (user, 2026-12-12): "siempre debemos ver la eficiencia ... no importa que se
demore, la idea es que sigamos trabajando"

## Decisions (fixed, do not redesign)

- Credentials come from `--access-key`/`--secret-key` pairs or `VNRT_ACCESS_KEY`/
  `VNRT_SECRET_KEY`. Region comes from `--region`, default `us-east-1`.
- With no credentials the binary refuses to start, unless `--allow-anonymous` is
  passed, which logs a warning on every start. Tests keep running with
  authentication off through the same explicit switch in the app state.
- Rejections: `403 SignatureDoesNotMatch`, `403 InvalidAccessKeyId`,
  `403 AccessDenied` for a malformed or wrong-scope credential, `400
  RequestTimeTooSkewed` beyond ±15 minutes, `400 AuthorizationHeaderMalformed`.
- Signature comparison is constant time. The access key is looked up first, then the
  signature is computed and compared.
- Payload hashing: `x-amz-content-sha256` must equal the SHA-256 of the body;
  `UNSIGNED-PAYLOAD` is accepted; a missing header is `400 InvalidRequest` unless
  `--allow-unsigned-payload` is passed, because accepting an unsigned body by default
  would let a network attacker rewrite uploads. Add SHA-256 to the digest pass in
  `vnrt-core`, which already computes MD5 and CRC32C in one pass.
- Presigned URLs: `X-Amz-Algorithm=AWS4-HMAC-SHA256`, `X-Amz-Credential`,
  `X-Amz-Date`, `X-Amz-Expires` (maximum 604800), `X-Amz-SignedHeaders`,
  `X-Amz-Signature`; expiry is checked against the current time, and
  `UNSIGNED-PAYLOAD` is the default there.
- Write ADR-0006 recording the authentication modes, the anonymous opt-out and why
  payload hashing is required by default.

## Tasks

T1 route crates/vnrt-core + crates/vnrt-auth, commit parent — SHA-256 in the digest
pass, then the SigV4 core: canonical request, string to sign, signing key, header
authorization parsing, presigned parsing, clock skew, constant-time comparison, with
the published AWS test vectors as unit tests.
T2 route crates/vnrt-http, commit parent — an authentication layer in front of the
router that rejects before any handler runs and before any body is read, plus the
payload-hash rules of the decisions above.
T3 route crates/vnrt-server, commit parent — credential and region configuration,
the anonymous opt-out and its warning, and `docs/adr/0006`.
T4 route crates/vnrt-http + crates/vnrt-server, commit parent — end-to-end tests:
a valid header signature, a tampered body, an unknown access key, a skewed clock, an
expired presigned URL, a valid presigned URL, and a request with no credentials
reaching nothing.

## Log

L1 (user, 2026-12-12): "Avancemos con todo lo que podamos, para tener el máximo
avance hoy."

L2 (parent): curl 8.20.0 is installed and supports `--aws-sigv4`, so an independent
implementation is available for interop evidence. There is still no `aws` CLI and no
`rclone`. Signed streaming uploads stay out of this unit, so "works with `aws s3 cp`"
is not claimed yet.

L3 (writer): curl 8.20 with `--aws-sigv4 "aws:amz:us-east-1:s3"`, captured on a raw
socket, always sends `x-amz-content-sha256` for the `s3` service and signs it
(`SignedHeaders=host;x-amz-content-sha256;x-amz-date`). With `--data-binary` it sends
the body's SHA-256; with `-T` (upload from a file) it sends `UNSIGNED-PAYLOAD`; a value
given with `-H` is signed as is. No interop adaptation was needed, and a missing header
stays `400 InvalidRequest` unless `--allow-unsigned-payload`. Against the binary: signed
`PUT`, `GET` and `ListObjectsV2` returned `200`; a body differing from a signed hash
returned `400 XAmzContentSHA256Mismatch` with the blob discarded and no metadata
written; a wrong secret, an unknown key, a wrong region, and no `Authorization` header
returned `403`.

L4 (writer): the AWS vectors in `crates/vnrt-auth/src/tests.rs` (sig-v4 test suite
`get-vanilla` and `get-vanilla-query-order-key-case`, the signing-key example, the S3
GET Object, PUT Object, GET Lifecycle, List Objects and presigned GET examples) were
transcribed from memory of the AWS documentation, not from a downloaded copy; no
network was available. All of them reproduce exactly, which a misremembered 256-bit
value could not do, but they should be checked against the published pages when online.

L5 (writer): curl cannot mint a presigned URL, so presigned verification rests on the
published AWS presigned example (verified and reproduced byte for byte by `Signer`) and
on the end-to-end tests: a valid GET and PUT, an expired URL, `X-Amz-Expires` above
604800, and a changed path or method.

L6 (writer): SHA-256 in the `vnrt-core` digest pass was first hand-written because
`crates/vnrt-core/Cargo.toml` was outside the edit surface; on approval it was replaced
by the `sha2` crate and the hand-written code deleted. `EXPOSURE_WARNING` now says
authentication is disabled, and `--allow-unsigned-payload` logs its own warning on
every start.
