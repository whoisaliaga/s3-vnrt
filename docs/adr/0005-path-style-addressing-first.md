# ADR-0005: Path-style addressing first, virtual-host optional

Status: Accepted

## Context

S3 clients address buckets in two ways:

- Path style: `https://s3.example.com/bucket/key`
- Virtual-host style: `https://bucket.s3.example.com/key`

Virtual-host style needs wildcard DNS and a wildcard TLS certificate, which the
client's basic OpenStack setup may not provide.

## Decision

Support path style first. Add virtual-host style as an option enabled by configuring
a base domain.

## Alternatives

- Virtual-host only: AWS's default, but blocked by DNS and TLS requirements.
- Both from the start: more routing complexity before the core works.

## Consequences

- Clients must enable path style (`force_path_style` in the SDKs, `addressing_style = path` in the AWS CLI).
- Works without DNS changes in the client's cloud.
