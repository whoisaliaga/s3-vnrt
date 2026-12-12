# ADR-0003: Write data before metadata, collect orphans

Status: Accepted

## Context

A `PUT` writes two things: the object bytes and the metadata entry pointing at them.
A crash can happen between both writes. One of the two possible orders leaves
garbage; the other leaves corruption.

## Decision

1. Stream the body to `data/tmp/`, computing MD5 and the checksum.
2. `fsync` the file, `rename` it to `data/blobs/..`, and `fsync` the parent directory.
3. Commit the metadata transaction pointing at the blob.
4. Respond `200 OK` only after step 3.

Orphan blobs (on disk but not referenced by metadata) are removed by a garbage
collector. `data/tmp/` is cleaned at startup.

## Alternatives

- Metadata first: a crash leaves metadata pointing at a missing or partial file,
  which clients read as a corrupt object.
- Skip `fsync` for speed: violates the durability requirement.

## Consequences

- No acknowledged write is lost and no object is ever half-written.
- Requires a garbage collector (phase 2) and some extra disk space for orphans.
- Overwrites leave the previous blob as an orphan until collected.
