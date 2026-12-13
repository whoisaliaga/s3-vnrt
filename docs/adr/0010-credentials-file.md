# ADR-0010: Credentials in a hashed file, reloaded on SIGHUP

Status: Superseded by [ADR-0011](0011-credentials-encrypted-at-rest.md).

Superseded because storing an argon2id hash cannot work: SigV4 derives its signature
key from the raw secret, so the server must hold the secret, not a digest of it. The
file-based decision itself stands; only the mechanism changed. Read ADR-0010 for the
options considered and ADR-0011 for what is implemented.

## Context

Credentials today are `--access-key`/`--secret-key` flags or environment variables.
That works for a demo and fails as an operational model: secrets end up in shell
history, in a process environment readable by anyone on the host, and rotation means a
restart. Before the client hands over real data, keys need an owner, a rotation story
and no plaintext at rest.

## Decision

1. Credentials live in a TOML file, one `[[key]]` entry per access key:

   ```toml
   [[key]]
   access_key = "vnrt-ops"
   owner      = "platform team"
   secret_hash = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$..."
   ```

2. Only an argon2id hash of the secret is stored. A small `vnrt-admin key hash`
   subcommand turns a secret into a hash and prints it; the plaintext secret is never
   written by us and never appears in the process table.
3. The file must be readable only by the service account (mode `0600`); the server
   refuses to start when it is more permissive.
4. `SIGHUP` reloads the file without dropping connections. An invalid file keeps the
   previous credential set in force and logs an error, so a bad edit cannot lock the
   service out of itself.
5. Revocation is deletion of the entry plus a reload. Rotation is adding the new entry,
   reloading, then removing the old one, which allows overlap.
6. `--access-key`/`--secret-key` stay supported for local experiments only, and log a
   warning when used.

## Alternatives

- **Keys in the metadata database with an admin CLI.** Hot rotation and revocation and
  a natural path to per-tenant keys (phase 3), at the cost of more code now and one
  more thing that must be backed up in sync with the object index. Reconsider when
  tenants arrive.
- **Keystone federation.** The right long-term answer for an OpenStack private cloud:
  temporary credentials, no long-lived secrets, SSO. It also couples the data plane to
  the control plane and cannot be tested from this machine. Deferred, not rejected.
- **External secret manager (Vault).** Strong audit and rotation, but one more
  critical service to operate on a cloud that runs a single database VM.

## Consequences

- No plaintext secret at rest, and the file can be reviewed like any other config.
- Rotation needs an operator action; there is no self-service and no expiry.
- The file becomes the authoritative list of who can reach every bucket. Until phase 3
  introduces tenants, any valid key reaches all data, so the owner field is
  documentation, not enforcement.
- A compromised host reveals the hashes, which are expensive to crack but not useless:
  the file must be as protected as the data directory.
