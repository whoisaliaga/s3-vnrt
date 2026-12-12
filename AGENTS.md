# s3-vnrt — working rules

S3-compatible object storage in Rust, built as a learning project and intended to
run as a real service on a client's private OpenStack cloud.

Read [`docs/design/overview.md`](docs/design/overview.md) before changing the design,
and the ADRs in [`docs/adr/`](docs/adr) before changing a decision.

## Repository

- Origin: `https://github.com/whoisaliaga/s3-vnrt.git`
- Owner: `whoisaliaga` <juda.aliaga@proton.me>
- Default branch: `main`
- Commits: Conventional Commits (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`).

## Machine resources

This project shares the machine with everything else the team runs. Efficiency of
resources is a first-class requirement, not an optimization:

- Builds use at most 3 jobs and tests at most 2 threads (`.cargo/config.toml`).
  Never raise them to "go faster"; slow is acceptable, a saturated machine is not.
- Iterate with `cargo check`. Run `cargo build` only when a binary is actually needed.
- Long builds and test suites run in the background, so work continues meanwhile.
- Do not run several heavy compiles at once, and do not build release profiles with
  LTO for routine verification.
- Runtime efficiency matters too: streaming bodies, bounded memory, no full-file
  buffering, no busy loops. This is a storage service; it must not waste what it
  manages.

## Code

- English for code, comments, commit messages, and documentation.
- Architecture is hexagonal (ADR-0001): `vnrt-core` holds domain types and the
  storage ports; it must not depend on HTTP, XML, redb, or the filesystem.
- Validation happens once, at the boundary, in a constructor such as
  `BucketName::parse`.
- Every adapter must pass `crates/vnrt-core/tests/storage_contract.rs`.
- Format with `cargo fmt --all`; leave `cargo clippy --workspace --all-targets -D warnings`
  clean before reporting work as done.

## Documentation

The repository `docs/` directory is the source of truth. The Notion tree
("s3-vnrt") mirrors it; when they disagree, the repository wins and Notion is
updated afterwards. A changed decision gets a new ADR that supersedes the old one;
existing ADRs are never rewritten.
