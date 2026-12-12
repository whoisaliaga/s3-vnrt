# s3-vnrt documentation

s3-vnrt is an S3-compatible object storage service written in Rust. It is a learning
project designed to run as a real service on a client's private OpenStack cloud.

## Reading order

1. [Design overview](design/overview.md): problem, scope, requirements, stack, architecture, modules, data model.
2. [Phases](phases.md): delivery plan with done criteria per phase.
3. [Architecture Decision Records](adr/): why each key decision was made.

## Architecture Decision Records

| ADR | Title | Status |
|---|---|---|
| [0001](adr/0001-hexagonal-architecture.md) | Hexagonal architecture with storage traits | Accepted |
| [0002](adr/0002-redb-metadata-store.md) | redb as the metadata store | Accepted |
| [0003](adr/0003-data-before-metadata-write-order.md) | Write data before metadata, collect orphans | Accepted |
| [0004](adr/0004-hyper-without-web-framework.md) | hyper without a web framework | Accepted |
| [0005](adr/0005-path-style-addressing-first.md) | Path-style addressing first, virtual-host optional | Accepted |

## How to add an ADR

Copy the structure of an existing ADR (Context, Decision, Alternatives, Consequences),
number it sequentially, and add it to the table above. ADRs are never edited to change
a decision: a new ADR supersedes the old one and both statuses are updated.
