# phase-1a-http — HTTP surface for the core objects

Phase 1a, second half: expose the tested storage ports over an S3-shaped HTTP API so
`curl` can drive it end to end. Unauthenticated by design; SigV4 is phase 1c.
Feature branch: `main`. Owner: parent session.

## Specs

S1 (docs/design/overview.md §2): "Objects: `PUT`, `GET` (including ranges), `HEAD`,
`DELETE`, `CopyObject`, `ListObjectsV2` with prefix, delimiter, and pagination."
This unit delivers `PUT`, `GET` with a single `Range`, `HEAD` and `DELETE` for
objects, plus bucket create and delete. `CopyObject`, listing and multipart are out.

S2 (ADR-0005): "Support path style first." Requests look like
`PUT /{bucket}/{key}`; virtual-host addressing is not implemented.

S3 (ADR-0004): "Use hyper directly with a custom S3 router in `vnrt-http`."

S4 (ADR-0003): "Data is written before metadata." A `200 OK` on `PUT` may only be
sent after the blob is durable and its metadata committed. If the metadata write
fails, the just-written blob is deleted instead of being leaked.

S5 (ADR-0001): "The domain crate `vnrt-core` knows nothing about HTTP, XML, redb, or
the filesystem." Dependency direction stays inward; no protocol type may leak into
`vnrt-core`, `vnrt-blob` or `vnrt-meta`, and those crates must not be edited here.

S6 (user, 2026-12-12): "siempre debemos ver la eficiencia, hasta en los recursos de
este proyecto, lo que me refiero es no dedicarnos a usar todos los recursos del
equipo para test, no importa que se demore, la idea es que sigamos trabajando"

S7 (docs/design/overview.md §3): "Bounded memory | Uploading 5 GB does not use 5 GB
of RAM". Request bodies stream into `BlobStore::put`; they are never collected into
a `Vec` first.

S8 (docs/design/overview.md §3): "Security | No request without a valid signature
reaches data." Deliberately not met in this unit: it is phase 1c. Do not add a
half-authentication layer here.

S9 (docs/design/overview.md §1): error bodies are S3-shaped XML, so existing clients
parse them: `<?xml version="1.0" encoding="UTF-8"?><Error><Code>..</Code>
<Message>..</Message></Error>`.

## Tasks

T1 route vnrt-s3, commit parent — protocol layer: S3 error mapping (domain error to
status + code + message + XML), `Range` header parsing, percent-decoding of path
segments. No `http` crate dependency: expose a `u16` status.
T2 route vnrt-http, commit parent — app state over the two ports, path router,
adapters between hyper bodies and `vnrt_core::ByteStream`.
T3 route vnrt-http, commit parent — handlers for bucket create/delete and object
put/get/head/delete, with correct headers (`ETag`, `Content-Type`, `Content-Length`,
`Last-Modified`, `Accept-Ranges`, `Content-Range`, `x-amz-meta-*`).
T4 route vnrt-http, commit parent — end-to-end tests over a real TCP listener with a
hyper client: round trip, ETag, range 206 + `Content-Range`, HEAD without a body,
404 XML for a missing key, 409 for deleting a non-empty bucket.
T5 route vnrt-server, commit parent — clap-based binary wiring `LocalBlobs` +
`RedbMetadata` under one data directory, verified with real `curl` commands.

## Log

L1 (user, 2026-12-11): "Estoy queriendo crear/replicar con mejoras el servicio
conocido en nube, S3."

L2 (user, 2026-12-12): "vamos a definir ciertas reglas: Este es el repositorio
https://github.com/whoisaliaga/s3-vnrt.git , usuario: whoisaliaga y
juda.aliaga@proton.me , otra cosa, siempre debemos ver la eficiencia, hasta en los
recursos de este proyecto, lo que me refiero es no dedicarnos a usar todos los
recursos del equipo para test, no importa que se demore, la idea es que sigamos
trabajando."

L3 (user, 2026-12-12): "El repositorio estará en público, ya que es Open Source.
Vayamos con lo siguiente."

L4 (parent): `.cargo/config.toml` caps builds at 3 jobs and tests at 2 threads;
`cargo check` while iterating; long builds in the background.
