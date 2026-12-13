# credentials — encrypted credential file with hot reload

Implements ADR-0011, which supersedes the argon2id design of ADR-0010. The unit is
small and self-contained, but it is what makes the service operable without secrets in
environment variables.

## Specs

S1 (ADR-0011 §1): the credentials file holds one `[[key]]` entry per access key with
`access_key`, `owner` and an encrypted `secret` of the form `enc:v1:<nonce>:<ciphertext>`.

S2 (ADR-0011 §2): XChaCha20-Poly1305 with a 32-byte master key in a separate file
(default `/etc/vnrt/master.key`, `--master-key-file` or `VNRT_MASTER_KEY_FILE`), and the
access key as additional authenticated data so entries cannot be swapped.

S3 (ADR-0011 §3): both files must be `0600` and owned by the service account; the server
refuses to start otherwise, naming the file and the actual mode.

S4 (ADR-0011 §4): `vnrt-admin key create|rotate|list` manages entries; `create` prints
the secret once, `rotate` adds a new secret while the old one still works, `list` shows
access keys and owners and never a secret.

S5 (ADR-0011 §5): `SIGHUP` reloads and re-decrypts the whole file; on any error the
previous credentials stay in force and the error is logged.

S6 (ADR-0010, still valid): `--access-key`/`--secret-key` stay for local experiments and
log a warning when used.

S7 (ADR-0006): a missing or wrong master key fails closed. There is no path where a
decryption failure leaves the service accepting requests.

S8 (user, 2026-12-12): "siempre debemos ver la eficiencia ... no importa que se demore,
la idea es que sigamos trabajando"

## Mechanism (fixed, do not redesign)

- The credential file is parsed with `toml` + `serde`; decryption happens once at load,
  never per request. Per-request cost stays exactly today's HMAC chain.
- The in-memory credential set is swapped atomically behind an `ArcSwap` or a
  `RwLock<Arc<..>>`, so a reload never leaves a request with a half-loaded set.
- The master key file is exactly 32 bytes of binary or 64 hex characters; anything else
  is a startup error naming the problem.
- No secret ever appears in a log line, an error message, a `Debug` impl or a panic
  message. Add a test that a failed decrypt does not print the ciphertext.
- `vnrt-admin` is a second binary in the `vnrt-server` crate, so it ships with the server
  and uses the same code paths.

## Tasks

T1 route crates/vnrt-auth, commit parent — the credential format: TOML parsing, entry
decryption with the master key, the master key loader, and the atomic credential set
with its reload entry point.
T2 route crates/vnrt-server, commit parent — `--credentials-file`, `--master-key-file`
and `VNRT_MASTER_KEY_FILE`, the permission checks of S3, the `SIGHUP` handler that keeps
the old set on failure, and the startup errors.
T3 route crates/vnrt-server, commit parent — the `vnrt-admin` binary with
`key create|rotate|list` and the tests around them.
T4 route crates/vnrt-http + crates/vnrt-server, commit parent — end-to-end tests: a
created key authenticates, a rotated key authenticates with both secrets during
overlap, a removed key stops authenticating after reload, a bad file keeps the previous
set, a wrong master key fails closed, and a world-readable file prevents startup.

## Log

L1 (user, 2026-12-12): "1. Lo hacemos por defecto, la forma más segura." and chose the
file-based option for credentials.

L2 (parent, 2026-12-12): ADR-0010 as written was impossible — SigV4 derives the signing
key from the raw secret, so a one-way hash cannot verify a request. Recorded in
ADR-0011 instead of silently changing the document.
