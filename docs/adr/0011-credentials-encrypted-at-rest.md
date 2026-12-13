# ADR-0011: Credentials encrypted at rest, not hashed

Status: Accepted (2026-12-12). Supersedes [ADR-0010](0010-credentials-file.md).

## Context

ADR-0010 decided to store an argon2id **hash** of each secret and to compare hashes.
That cannot work, and the mistake is worth recording rather than quietly fixing.

SigV4 verification does not compare a user-supplied password to a stored value. The
client sends `Authorization: AWS4-HMAC-SHA256 ... Signature=<hmac>`, where the HMAC
key is derived from the **raw secret**:

```
kDate    = HMAC(secret   = "AWS4" + raw_secret, data = date)
kRegion  = HMAC(kDate,   region)
kService = HMAC(kRegion, service)
kSigning = HMAC(kService, "aws4_request")
signature = HMAC(kSigning, string_to_sign)
```

The server must recompute that chain, so it needs the raw secret on every request. A
one-way hash makes recomputation impossible: the only thing you can check against a
hash is a candidate secret, and the candidate never arrives. Argon2id is the right tool
for password login; it is the wrong tool for a protocol that derives a key from the
secret itself.

## Decision

1. The credentials file keeps one `[[key]]` entry per access key with `access_key`,
   `owner` and `secret`, where `secret` is **encrypted**, never plaintext and never a
   hash:

   ```toml
   version = 1

   [[key]]
   access_key = "vnrt-ops"
   owner      = "platform team"
   secret     = "enc:v1:<nonce>:<ciphertext>"
   ```

2. Encryption is XChaCha20-Poly1305 with a 32-byte master key held in a separate file
   (default `/etc/vnrt/master.key`, mode 0600, override with `--master-key-file` or
   `VNRT_MASTER_KEY_FILE`). The access key is used as additional authenticated data,
   so an entry cannot be swapped for another one without failing to decrypt.
3. The credentials file and the master key must both be `0600` and owned by the
   service account; the server refuses to start otherwise. Keeping them apart means a
   leaked config file (a backup, a copy into a repository) does not reveal any secret.
4. `vnrt-admin key create|rotate|list` manages entries: `create` prints the secret once
   and appends the encrypted entry, `rotate` adds a new secret for an access key while
   the old one keeps working until it is removed, and `list` shows access keys and
   owners without secrets.
5. `SIGHUP` reloads and re-decrypts the whole file. On any error the previous set stays
   in force and the error is logged, so a bad edit cannot lock the service out.
6. `--access-key`/`--secret-key` remain only for local experiments and log a warning.

## Alternatives

- **Plaintext secrets in a 0600 file.** What several S3-compatible servers do, and
  simple. Rejected as the default because the file then travels with backups and
  copies, and one mistake exposes every key.
- **Argon2id hashes.** Impossible for SigV4, for the reason in Context. Retained only
  for a future password-based admin login, where a candidate secret does arrive.
- **External KMS or Vault.** Correct at scale, one more critical service on a cloud
  that runs a single database VM. Deferred.
- **Keystone federation (still open).** Temporary credentials would remove long-lived
  secrets entirely. Deferred to phase 3, not rejected.

## Consequences

- No plaintext secret at rest, and stealing the config file alone is not enough.
- The master key becomes a critical secret: losing it means every secret must be
  rotated, and leaking it together with the file is equivalent to plaintext. Its backup
  story matters as much as the data directory's.
- Rotation is an operator action with an overlap window, not a self-service flow.
- Every start and reload pays one decryption per entry, which is cheap; per-request
  verification only computes the HMAC chain it already computed.
