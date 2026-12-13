# HTTP API reference

What this server answers **today**, not what S3 answers. Anything not listed here is
rejected with an explicit `501 NotImplemented` instead of being silently treated as a
different operation.

Base URL: path-style only (ADR-0005), for example `http://127.0.0.1:9000/my-bucket/a/key`.

## Operations

| Operation | Request | Success | Notes |
|---|---|---|---|
| ListBuckets | `GET /` | `200` `ListAllMyBucketsResult` | Buckets in name order; owner is fixed as `vnrt` |
| CreateBucket | `PUT /{bucket}` | `200` + `Location` | `409 BucketAlreadyExists` |
| HeadBucket | `HEAD /{bucket}` | `200`, no body | `404 NoSuchBucket` |
| DeleteBucket | `DELETE /{bucket}` | `204` | `409 BucketNotEmpty` while any version or delete marker remains |
| ListObjectsV2 | `GET /{bucket}?list-type=2` | `200` `ListBucketResult` | See parameters below |
| PutObject | `PUT /{bucket}/{key}` | `200` + `ETag` + `x-amz-version-id` | Adds a new version; streams the body; see integrity headers |
| GetObject | `GET /{bucket}/{key}[?versionId=]` | `200` or `206` | Current version, or the named one; single `Range` supported |
| HeadObject | `HEAD /{bucket}/{key}[?versionId=]` | `200`, no body | Same headers as `GET` |
| DeleteObject | `DELETE /{bucket}/{key}` | `204` + `x-amz-delete-marker: true` + `x-amz-version-id` | Adds a delete marker; no data is destroyed |
| DeleteObject (version) | `DELETE /{bucket}/{key}?versionId=` | `204` + `x-amz-version-id` | Removes exactly that version and then its blob |

Everything else — `POST`, multipart (`?uploads`, `?uploadId`, `?partNumber`),
`?acl`, `?versions` (`ListObjectVersions`), `?copy-source`, `PUT` with
`?versionId=`, `ListObjects` V1, `encoding-type`, `fetch-owner` — answers
`501 NotImplemented`.

## Versioning

Every bucket is versioned, always (ADR-0008); there is no switch.

- Every `PUT` creates a new version and answers its id in `x-amz-version-id`. Ids are
  opaque, minted by the server, and never accepted from a client on write.
- A plain `GET`/`HEAD` reads the current version. When that is a delete marker it
  answers `404 NoSuchKey` with `x-amz-delete-marker: true` and the marker's id in
  `x-amz-version-id`.
- `?versionId=` reads exactly that version, whether or not it is current. A
  version that does not exist under the key is `404 NoSuchVersion`; naming a delete
  marker is `404 NoSuchVersion` with `x-amz-delete-marker: true`. A value this server
  could not have minted is `400 InvalidArgument`.
- `DELETE` without `?versionId=` adds a delete marker and answers its id. Earlier
  versions stay readable by id; the key disappears from listings.
- `DELETE ?versionId=` removes exactly that version and answers its id, with
  `x-amz-delete-marker: true` when it was a marker. Removing the current version makes
  the newest remaining one current again, so removing a marker restores the object.
  Removing a version that does not exist answers `204` and changes nothing.
- Objects stored before versioning existed are served as version `null`
  (`?versionId=null`); see the object model in `docs/design/overview.md`.
- Listings show the current version of each key only. `GET /{bucket}?versions`
  answers `501`.

## ListObjectsV2 parameters

| Parameter | Behaviour |
|---|---|
| `prefix` | Only keys starting with it. Empty means the whole bucket |
| `delimiter` | Keys containing it after the prefix collapse into one `<CommonPrefixes>` entry |
| `max-keys` | Default and ceiling `1000`; `0` returns an empty page without scanning |
| `continuation-token` | Opaque base64url cursor minted by this server (ADR-0007) |
| `start-after` | Plain-key cursor, ignored when a token is present |

`KeyCount` counts contents plus common prefixes. `IsTruncated` and
`NextContinuationToken` describe the next page.

## Request headers on `PUT`

| Header | Behaviour |
|---|---|
| `Content-Type` | Stored and echoed; absent means `binary/octet-stream` on read |
| `x-amz-meta-*` | Stored as user metadata with a lowercase name, echoed on read |
| `Content-MD5` | Base64 MD5. Checked against the streamed body; mismatch is `400 BadDigest` |
| `x-amz-checksum-crc32c` | Base64 CRC32C. Checked the same way and echoed on read |
| `x-amz-content-sha256` | Hex SHA-256 of the body, or `UNSIGNED-PAYLOAD`; see authentication |

A rejected upload writes no metadata, creates no version and leaves no blob. Every
existing version under the same key survives a rejection untouched.

## Response headers

`ETag` (quoted MD5), `Content-Type`, `Content-Length`, `Last-Modified`,
`Accept-Ranges: bytes`, `x-amz-version-id`, `x-amz-meta-*`, and
`x-amz-checksum-crc32c` when the client supplied one.

For a ranged read: `206 Partial Content` with
`Content-Range: bytes {start}-{end}/{size}`. A range beyond the object is
`416 InvalidRange`. A malformed or multi-range header is ignored and the whole object
is returned with `200`, as RFC 9110 and S3 allow.

## Authentication

Every request must carry a SigV4 signature: either the `Authorization` header
(`AWS4-HMAC-SHA256`) or presigned query parameters (`X-Amz-Algorithm`,
`X-Amz-Credential`, `X-Amz-Date`, `X-Amz-Expires`, `X-Amz-SignedHeaders`,
`X-Amz-Signature`). See ADR-0006.

- Clock skew is tolerated up to ±15 minutes.
- Presigned links expire after `X-Amz-Expires` (maximum 604800 seconds).
- `STREAMING-AWS4-HMAC-SHA256-PAYLOAD` bodies are **not** supported yet and answer
  `501`.
- A signature proves identity only. There is no per-key authorization yet; that is
  phase 3.

## Error body

Always XML, always with `content-type: application/xml`:

```xml
<?xml version="1.0" encoding="UTF-8"?><Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>
```

| Code | Status | Cause |
|---|---|---|
| `NoSuchBucket` | 404 | Bucket does not exist |
| `NoSuchKey` | 404 | Key does not exist, or its current version is a delete marker |
| `NoSuchVersion` | 404 | `?versionId=` names no version of the key, or a delete marker |
| `BucketAlreadyExists` | 409 | Bucket already exists |
| `BucketNotEmpty` | 409 | Deleting a bucket that still holds a version or a delete marker |
| `InvalidBucketName` | 400 | Name violates the rules in `vnrt_core::BucketName` |
| `InvalidArgument` | 400 | Malformed listing parameter, cursor, or `versionId` |
| `InvalidURI` | 400 | Path segment is not valid UTF-8 |
| `InvalidRange` | 416 | Range does not fit the object |
| `BadDigest` | 400 | `Content-MD5` or CRC32C does not match the body |
| `InvalidDigest` | 400 | Digest header is malformed |
| `EntityTooLarge` | 400 | Body exceeds the configured maximum object size |
| `XAmzContentSHA256Mismatch` | 400 | Body does not match `x-amz-content-sha256` |
| `AccessDenied` | 403 | No signature, or a scope the credentials do not cover |
| `SignatureDoesNotMatch` | 403 | Signature does not verify |
| `InvalidAccessKeyId` | 403 | Access key is not configured |
| `RequestTimeTooSkewed` | 400 | Timestamp outside ±15 minutes |
| `AuthorizationHeaderMalformed` | 400 | Unparseable `Authorization` header |
| `AuthorizationQueryParametersError` | 400 | Unparseable presigned parameters |
| `InvalidRequest` | 400 | For example a missing `x-amz-content-sha256` |
| `InternalError` | 500 | Backend failure; the message never carries internal detail |
| `NotImplemented` | 501 | Operation this server does not implement yet |

## Limits

| Limit | Default | Flag |
|---|---|---|
| Largest single `PUT` | 5 GiB (5368709120) | `--max-object-size-bytes` |
| Concurrent connections | 256 | `--max-connections` |
| Header read timeout | 30 s | fixed |

A size over the limit is rejected while streaming, so a chunked upload without
`Content-Length` is caught too.

## Server flags

```text
--listen 127.0.0.1:9000          data plane address
--data-dir ./data                blobs/, tmp/ and meta.redb live here
--credentials-file PATH          encrypted credentials file (ADR-0011); reloaded on SIGHUP
--master-key-file /etc/vnrt/master.key
                                 key that decrypts it (or VNRT_MASTER_KEY_FILE)
--access-key ID / --secret-key S repeatable pairs (or VNRT_ACCESS_KEY / VNRT_SECRET_KEY),
                                 local experiments only; warns on every start
--region us-east-1               region the credential scope must name
--allow-anonymous                serve unauthenticated; warns on every start
--allow-unsigned-payload         accept a missing x-amz-content-sha256; warns on every start
--max-object-size-bytes N        single-PUT ceiling
--max-connections N              concurrency cap
```

Without credentials the binary refuses to start unless `--allow-anonymous` is passed.

## Credentials file

```toml
version = 1

[[key]]
access_key = "vnrt-ops"
owner      = "platform team"
secret     = "enc:v1:<nonce>:<ciphertext>"
```

- `secret` is XChaCha20-Poly1305 under the master key, with a random 24-byte nonce
  per entry and the access key as additional authenticated data; nonce and
  ciphertext are base64url without padding. An entry moved under another access
  key does not decrypt.
- The master key file holds exactly 32 raw bytes or 64 hexadecimal characters
  (one trailing newline is tolerated); anything else is a startup error that says
  which.
- Both files must be regular files with mode `0600`. Otherwise the server refuses
  to start, naming the file and the mode it found.
- Every entry is decrypted at start. A wrong master key, an entry that does not
  decrypt, or a file without entries stops the start: there is no partial set.
- `SIGHUP` re-reads both files and re-decrypts every entry. The new set replaces
  the old one atomically; on any error the previous set stays in force and the
  error is logged.
- An access key with several entries accepts each of their secrets: that is a
  rotation in progress, which ends when the old entry is removed and the server
  reloads.

`vnrt-admin` manages the file and ships with the server:

```text
vnrt-admin key create --credentials PATH --master-key PATH --access-key ID --owner TEXT
vnrt-admin key rotate --credentials PATH --master-key PATH --access-key ID
vnrt-admin key list   --credentials PATH
```

`create` and `rotate` print the new secret once on stdout and write only its
ciphertext, appending an entry and replacing the file atomically with mode `0600`;
`create` creates the file if needed. `list` prints `access_key<TAB>owner`, one line
per entry, never a secret. No secret, nonce or ciphertext appears in a log line or
an error message.

## On-disk layout

```text
data/meta.redb                 buckets, object versions and current pointers (redb)
data/blobs/ab/cd/<blob-id>     committed blobs, two sharding levels
data/tmp/<blob-id>.part        in-flight writes, swept on startup
```
