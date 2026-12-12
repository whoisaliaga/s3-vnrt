# ADR-0004: hyper without a web framework

Status: Accepted

## Context

S3 routing does not fit typical REST routers. The operation depends on the method,
the addressing style (path or virtual host), and query parameters such as `?uploads`,
`?uploadId=`, `?list-type=2`, or `?partNumber=`. Request and response bodies must
stream without buffering.

## Decision

Use hyper directly with a custom S3 router in `vnrt-http`.

## Alternatives

- axum: ergonomic, but its routing model helps little with S3 operations and its
  extractors make it easy to buffer bodies by accident.
- actix-web: fast, but uses its own runtime model instead of plain tokio.

## Consequences

- Full control over streaming and routing.
- More code to write for routing and error mapping.
- The router becomes an explicit, testable component.
