# ADR-0009: TLS terminated by a proxy in front

Status: Accepted (2026-12-12).

## Context

The service speaks plain HTTP. The client's private cloud exposes services through a
small number of well-known entry points, and the project owner decided: "Sí, usemos un
proxy."

Two things depend on this. First, SigV4 signs the `Host` header, so the hostname the
client signs must be the hostname the server sees. Second, a proxy that rewrites
paths or adds a prefix changes the canonical request and invalidates every signature.

## Decision

1. The binary serves HTTP only, binds a loopback address by default, and is expected
   to sit behind a reverse proxy (nginx, HAProxy, or the cloud's own ingress) that
   terminates TLS.
2. The proxy must forward the request unchanged: same path, same query string, same
   `Host`. No path rewriting, no added prefix.
3. The server never trusts `X-Forwarded-*` for authentication decisions, because the
   signature already covers `Host` and the path.
4. TLS in-process stays out of scope. Adding it would mean maintaining another
   configuration surface and certificate reload path for no security gain over a
   battle-tested proxy.

## Alternatives

- **TLS in the binary (rustls).** One process to deploy, no proxy to operate. Cost: a
  second place where certificates are loaded, renewed and audited, plus the assembly
  of a TLS config that gets as much scrutiny as nginx already has.
- **Plain HTTP with no proxy.** Unacceptable: credentials and object bodies would
  cross the network in clear text.

## Consequences

- Deployment requires a proxy configuration that preserves `Host` and the path
  verbatim; the operator documentation must say so, and a mismatched proxy surfaces as
  `403 SignatureDoesNotMatch`, which is confusing unless it is written down.
- The service has no certificate handling code, which removes a whole class of
  operational failures.
- Behind the proxy the connection is plain HTTP, so the proxy and the server must be
  on the same host or a trusted network segment.
