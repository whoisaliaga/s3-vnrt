# phase-1a-hardening — close the gaps the independent verifier found

Follow-up unit on the phase 1a HTTP surface. The verifier accepted the scope but
flagged two medium findings and several test gaps. This unit closes them and leaves
the accepted ones documented with their reason.

## Specs

S1 (verifier, medium): "`Content-MD5` silently ignored. `PUT` with `Content-MD5:
AAAAAAAAAAAAAAAAAAAAAA==` returned 200 ... so a corrupted upload is accepted."
A `PUT` carrying `Content-MD5` must verify it against the stored bytes and answer
`400 BadDigest` without committing metadata or keeping the blob.

S2 (verifier, medium): "no limits on size or connections. An idle connection was
still open after 40s (`lib.rs:69` has no timer or header-read timeout). There's no
connection limit and no maximum body size, so a reachable client can exhaust disk
space and file descriptors."

S3 (verifier, low): "the operator never sees it at runtime. `crates/vnrt-server/
src/lib.rs:24` (`--help`) and the startup log at `:57` say nothing about it, and
`--listen 0.0.0.0:…` starts without a warning."

S4 (verifier, medium/documentation): "Integrity headers are ignored. Today only the
server's own MD5 ETag protects stored bytes." `x-amz-checksum-crc32c` gets the same
treatment as `Content-MD5`, and a stored CRC32C is reported back on `GET`/`HEAD`.

S5 (verifier, test gaps): the end-to-end suite must pin the behaviours it now only
samples: internal read failures hiding their details, path-like keys staying
metadata-only against the real adapters, overwrite serving the latest bytes, and
`HEAD` on a missing bucket.

S6 (user, 2026-12-12): "siempre debemos ver la eficiencia, hasta en los recursos de
este proyecto, lo que me refiero es no dedicarnos a usar todos los recursos del
equipo para test, no importa que se demore, la idea es que sigamos trabajando"

S7 (ADR-0003): "Data is written before metadata." A rejected upload must leave no
metadata and no blob behind; a rejected request must never destroy an existing
object under the same key.

## Accepted, not fixed

- HEAD reports metadata without touching the blob, so a blob removed outside the API
  keeps returning 200 on HEAD while GET returns 500. Reading the blob on every HEAD
  would cost an open per request; phase 2 observability catches the inconsistency
  instead.
- Overwrites leave the previous blob orphaned until the phase 2 garbage collector.

## Tasks

T1 route vnrt-core + vnrt-s3, commit parent — additive `Error::EntityTooLarge`
variant and its `400 EntityTooLarge` mapping, plus a `BadDigest` mapping.
T2 route vnrt-http, commit parent — verify `Content-MD5` and `x-amz-checksum-crc32c`
after the write, deleting the fresh blob and refusing the metadata write on
mismatch; report a stored CRC32C on read.
T3 route vnrt-http, commit parent — a per-request maximum object size enforced while
streaming (not only from `Content-Length`), a concurrency cap on accepted
connections, and a header-read timeout.
T4 route vnrt-server, commit parent — default limits in the CLI, and a startup
warning when the bound address is not loopback while authentication is absent.
T5 route vnrt-http + vnrt-server, commit parent — the regression tests of S5.

## Log

L1 (verifier, 2026-12-12): findings listed as S1-S5 above, from the independent
verification of commits 184ab21, bcede30 and 9998e0c.

L2 (user, 2026-12-12): "Avancemos con todo lo que podamos, para tener el máximo
avance hoy."
