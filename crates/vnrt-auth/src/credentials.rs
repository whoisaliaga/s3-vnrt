//! The credentials file of ADR-0011: secrets encrypted at rest under a master key,
//! decrypted once at load, and held in a set that a reload swaps atomically.
//!
//! The file is TOML:
//!
//! ```toml
//! version = 1
//!
//! [[key]]
//! access_key = "vnrt-ops"
//! owner      = "platform team"
//! secret     = "enc:v1:<nonce>:<ciphertext>"
//! ```
//!
//! `secret` is XChaCha20-Poly1305 under a 32-byte [`MasterKey`], with a random
//! 24-byte nonce per entry and the access key as additional authenticated data, so
//! an entry moved under another access key no longer decrypts. Nonce and
//! ciphertext are base64url without padding.
//!
//! An access key may appear in several entries: that is a rotation in progress,
//! and every one of its secrets verifies until the old entry is removed.
//!
//! This module never reads a file and never logs. Callers read the bytes (and
//! check the file permissions), then hand them to [`MasterKey::parse`],
//! [`CredentialsFile::parse`], [`load_credentials`] or
//! [`SharedCredentials::reload`]. No error and no `Debug` output carries a secret,
//! a nonce or a ciphertext.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chacha20poly1305::aead::rand_core::RngCore as _;
use chacha20poly1305::aead::{Aead as _, AeadCore as _, KeyInit as _, OsRng, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

use crate::verify::SecretKey;

/// The only credentials file format version.
pub const CREDENTIALS_VERSION: u32 = 1;

/// Prefix of an encrypted secret.
pub const SECRET_PREFIX: &str = "enc:v1:";

/// Length of the master key in bytes.
pub const MASTER_KEY_LEN: usize = 32;

/// Length of an XChaCha20-Poly1305 nonce in bytes.
const NONCE_LEN: usize = 24;

/// Random bytes in a generated secret: 30 bytes are 40 base64url characters, the
/// length of an AWS secret access key.
const GENERATED_SECRET_BYTES: usize = 30;

/// Why credentials could not be loaded. No variant carries a secret, a nonce or a
/// ciphertext; entries are named by position and access key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    /// The master key is neither 32 raw bytes nor 64 hexadecimal characters.
    MasterKeyLength {
        /// Bytes found (after one trailing newline, if any, is dropped from a
        /// hexadecimal key).
        found: usize,
    },
    /// The master key has 64 characters, but they are not all hexadecimal.
    MasterKeyNotHex,
    /// The file is not valid TOML or does not have the expected fields.
    Syntax {
        /// 1-based line of the problem, when known.
        line: Option<usize>,
        /// The parser's message, without the offending source text.
        message: String,
    },
    /// The file declares a format version other than [`CREDENTIALS_VERSION`].
    UnsupportedVersion {
        /// The version found.
        found: u32,
    },
    /// An entry has an access key SigV4 cannot carry.
    InvalidAccessKey {
        /// 1-based position of the entry.
        entry: usize,
    },
    /// An entry's secret is not `enc:v1:<nonce>:<ciphertext>`.
    MalformedSecret {
        /// 1-based position of the entry.
        entry: usize,
        /// The entry's access key.
        access_key: String,
    },
    /// An entry's secret does not decrypt with this master key under this access
    /// key: a wrong master key, an edited ciphertext, or an entry moved to
    /// another access key.
    Decrypt {
        /// 1-based position of the entry.
        entry: usize,
        /// The entry's access key.
        access_key: String,
    },
    /// The file holds no entries, so it would refuse every request.
    NoKeys,
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MasterKeyLength { found } => write!(
                f,
                "the master key must be exactly {MASTER_KEY_LEN} raw bytes or {} hexadecimal \
                 characters; found {found} bytes",
                MASTER_KEY_LEN * 2
            ),
            Self::MasterKeyNotHex => write!(
                f,
                "the master key has {} characters but they are not all hexadecimal",
                MASTER_KEY_LEN * 2
            ),
            Self::Syntax {
                line: Some(line),
                message,
            } => write!(f, "invalid credentials file at line {line}: {message}"),
            Self::Syntax {
                line: None,
                message,
            } => write!(f, "invalid credentials file: {message}"),
            Self::UnsupportedVersion { found } => write!(
                f,
                "unsupported credentials file version {found}; expected {CREDENTIALS_VERSION}"
            ),
            Self::InvalidAccessKey { entry } => write!(
                f,
                "key entry {entry}: the access key must be non-empty printable ASCII without \
                 spaces, '/' or ','"
            ),
            Self::MalformedSecret { entry, access_key } => write!(
                f,
                "key entry {entry} (access key {access_key}): the secret must have the form \
                 {SECRET_PREFIX}<nonce>:<ciphertext>"
            ),
            Self::Decrypt { entry, access_key } => write!(
                f,
                "key entry {entry} (access key {access_key}) does not decrypt with this master \
                 key"
            ),
            Self::NoKeys => f.write_str("the credentials file has no [[key]] entries"),
        }
    }
}

impl std::error::Error for CredentialError {}

/// The 32-byte key every secret in the credentials file is encrypted with. Its
/// `Debug` output never shows the key.
#[derive(Clone)]
pub struct MasterKey([u8; MASTER_KEY_LEN]);

impl MasterKey {
    /// Reads a master key file's contents: exactly 32 raw bytes, or 64
    /// hexadecimal characters (one trailing newline is tolerated, as written by
    /// `openssl rand -hex 32`).
    pub fn parse(contents: &[u8]) -> Result<Self, CredentialError> {
        if let Ok(raw) = <[u8; MASTER_KEY_LEN]>::try_from(contents) {
            return Ok(Self(raw));
        }
        let text = contents
            .strip_suffix(b"\n")
            .map(|rest| rest.strip_suffix(b"\r").unwrap_or(rest))
            .unwrap_or(contents);
        if text.len() != MASTER_KEY_LEN * 2 {
            return Err(CredentialError::MasterKeyLength {
                found: contents.len(),
            });
        }
        let mut key = [0u8; MASTER_KEY_LEN];
        for (byte, pair) in key.iter_mut().zip(text.as_chunks::<2>().0) {
            let high = hex_digit(pair[0]).ok_or(CredentialError::MasterKeyNotHex)?;
            let low = hex_digit(pair[1]).ok_or(CredentialError::MasterKeyNotHex)?;
            *byte = (high << 4) | low;
        }
        Ok(Self(key))
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&self.0).into())
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey(<redacted>)")
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Whether `access_key` can be carried by a SigV4 credential and header:
/// non-empty printable ASCII without spaces, `/` or `,`.
pub fn is_valid_access_key(access_key: &str) -> bool {
    !access_key.is_empty()
        && access_key
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'/' && byte != b',')
}

/// A fresh random secret access key: 40 base64url characters.
pub fn generate_secret() -> SecretKey {
    let mut bytes = [0u8; GENERATED_SECRET_BYTES];
    OsRng.fill_bytes(&mut bytes);
    SecretKey::new(URL_SAFE_NO_PAD.encode(bytes))
}

/// Encrypts `secret` for `access_key`: `enc:v1:<nonce>:<ciphertext>` with a fresh
/// random nonce and the access key as additional authenticated data.
pub fn encrypt_secret(master: &MasterKey, access_key: &str, secret: &SecretKey) -> String {
    let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
    let ciphertext = master
        .cipher()
        .encrypt(
            &nonce,
            Payload {
                msg: secret.expose().as_bytes(),
                aad: access_key.as_bytes(),
            },
        )
        // Encryption only fails for messages beyond the cipher's limit (256 GiB).
        .unwrap_or_else(|_| panic!("encrypting a secret for {access_key} failed"));
    format!(
        "{SECRET_PREFIX}{}:{}",
        URL_SAFE_NO_PAD.encode(nonce),
        URL_SAFE_NO_PAD.encode(ciphertext)
    )
}

/// Why one secret did not decrypt, before it is attributed to an entry.
enum SecretFailure {
    Malformed,
    Decrypt,
}

fn decrypt_secret(
    master: &MasterKey,
    access_key: &str,
    encrypted: &str,
) -> Result<SecretKey, SecretFailure> {
    let (nonce, ciphertext) = encrypted
        .strip_prefix(SECRET_PREFIX)
        .and_then(|rest| rest.split_once(':'))
        .ok_or(SecretFailure::Malformed)?;
    let nonce = URL_SAFE_NO_PAD
        .decode(nonce)
        .ok()
        .filter(|nonce| nonce.len() == NONCE_LEN)
        .ok_or(SecretFailure::Malformed)?;
    let ciphertext = URL_SAFE_NO_PAD
        .decode(ciphertext)
        .map_err(|_| SecretFailure::Malformed)?;
    let plaintext = master
        .cipher()
        .decrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: &ciphertext,
                aad: access_key.as_bytes(),
            },
        )
        .map_err(|_| SecretFailure::Decrypt)?;
    String::from_utf8(plaintext)
        .ok()
        .filter(|secret| !secret.is_empty())
        .map(SecretKey::new)
        .ok_or(SecretFailure::Decrypt)
}

/// One `[[key]]` entry as stored: the secret is still encrypted. Its `Debug`
/// output leaves the encrypted secret out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// The access key clients sign with.
    pub access_key: String,
    /// Who the key belongs to; informational.
    pub owner: String,
    /// `enc:v1:<nonce>:<ciphertext>`.
    pub secret: String,
}

impl Entry {
    /// A new entry holding `secret` encrypted under `master`.
    pub fn encrypt(
        master: &MasterKey,
        access_key: impl Into<String>,
        owner: impl Into<String>,
        secret: &SecretKey,
    ) -> Self {
        let access_key = access_key.into();
        let secret = encrypt_secret(master, &access_key, secret);
        Self {
            access_key,
            owner: owner.into(),
            secret,
        }
    }

    /// This entry as a `[[key]]` TOML block, ready to append to a credentials
    /// file.
    pub fn to_toml_block(&self) -> String {
        #[derive(Serialize)]
        struct Block<'a> {
            key: [&'a Entry; 1],
        }
        toml::to_string(&Block { key: [self] })
            .unwrap_or_else(|_| panic!("serializing key entry {} failed", self.access_key))
    }
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entry")
            .field("access_key", &self.access_key)
            .field("owner", &self.owner)
            .field("secret", &format_args!("<encrypted>"))
            .finish()
    }
}

/// A parsed credentials file whose secrets are still encrypted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialsFile {
    /// Format version; only [`CREDENTIALS_VERSION`] is accepted.
    pub version: u32,
    /// The `[[key]]` entries, in file order.
    #[serde(default, rename = "key")]
    pub keys: Vec<Entry>,
}

impl CredentialsFile {
    /// Parses and checks a credentials file, without decrypting anything. An
    /// empty list of entries is accepted here (a file `vnrt-admin` is about to
    /// fill); [`load_credentials`] refuses it.
    pub fn parse(text: &str) -> Result<Self, CredentialError> {
        let file: Self = toml::from_str(text).map_err(|error| CredentialError::Syntax {
            line: error
                .span()
                .map(|span| text[..span.start.min(text.len())].matches('\n').count() + 1),
            message: error.message().trim_end().to_owned(),
        })?;
        if file.version != CREDENTIALS_VERSION {
            return Err(CredentialError::UnsupportedVersion {
                found: file.version,
            });
        }
        if let Some(position) = file
            .keys
            .iter()
            .position(|entry| !is_valid_access_key(&entry.access_key))
        {
            return Err(CredentialError::InvalidAccessKey {
                entry: position + 1,
            });
        }
        Ok(file)
    }

    /// Decrypts every entry with `master`. One entry that does not decrypt fails
    /// the whole file: there is no partial set.
    pub fn decrypt(&self, master: &MasterKey) -> Result<CredentialSet, CredentialError> {
        let mut set = CredentialSet::default();
        for (index, entry) in self.keys.iter().enumerate() {
            let secret =
                decrypt_secret(master, &entry.access_key, &entry.secret).map_err(|failure| {
                    let (entry, access_key) = (index + 1, entry.access_key.clone());
                    match failure {
                        SecretFailure::Malformed => {
                            CredentialError::MalformedSecret { entry, access_key }
                        }
                        SecretFailure::Decrypt => CredentialError::Decrypt { entry, access_key },
                    }
                })?;
            set.add(entry.access_key.clone(), secret);
        }
        Ok(set)
    }
}

/// Parses `text`, decrypts every entry with `master`, and refuses a file without
/// entries. This is what a server start and a reload run.
pub fn load_credentials(text: &str, master: &MasterKey) -> Result<CredentialSet, CredentialError> {
    let set = CredentialsFile::parse(text)?.decrypt(master)?;
    if set.is_empty() {
        return Err(CredentialError::NoKeys);
    }
    Ok(set)
}

/// Decrypted secrets by access key. An access key holds several secrets while a
/// rotation is in progress. Its `Debug` output shows access keys and redacted
/// secrets.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CredentialSet {
    keys: HashMap<String, Vec<SecretKey>>,
}

impl CredentialSet {
    /// Adds one more secret for `access_key`.
    pub fn add(&mut self, access_key: impl Into<String>, secret: SecretKey) {
        self.keys.entry(access_key.into()).or_default().push(secret);
    }

    /// Replaces every secret of `access_key` with `secret`.
    pub fn replace(&mut self, access_key: impl Into<String>, secret: SecretKey) {
        self.keys.insert(access_key.into(), vec![secret]);
    }

    /// The secrets of `access_key`, if it is configured.
    pub fn secrets(&self, access_key: &str) -> Option<&[SecretKey]> {
        self.keys.get(access_key).map(Vec::as_slice)
    }

    /// Number of distinct access keys.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Whether no access key is configured.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

impl fmt::Debug for CredentialSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `SecretKey`'s own `Debug` redacts every secret.
        let mut keys: Vec<_> = self.keys.iter().collect();
        keys.sort_unstable_by_key(|(access_key, _)| access_key.as_str());
        f.write_str("CredentialSet ")?;
        f.debug_map().entries(keys).finish()
    }
}

/// The credential set in force, shared by every clone of this handle.
///
/// A reader takes a snapshot ([`SharedCredentials::current`]) and keeps it for
/// the whole request; a reload builds the complete new set first and only then
/// swaps the pointer, so no request ever sees a half-loaded set.
#[derive(Clone, Default)]
pub struct SharedCredentials {
    current: Arc<RwLock<Arc<CredentialSet>>>,
}

impl SharedCredentials {
    /// A handle holding `set`.
    pub fn new(set: CredentialSet) -> Self {
        Self {
            current: Arc::new(RwLock::new(Arc::new(set))),
        }
    }

    /// A snapshot of the set in force.
    pub fn current(&self) -> Arc<CredentialSet> {
        // A panic while holding the lock cannot leave a half-written set: the
        // writer only assigns a finished `Arc`.
        self.current
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Puts `set` in force for every request that starts from now on.
    pub fn replace(&self, set: CredentialSet) {
        let set = Arc::new(set);
        *self
            .current
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = set;
    }

    /// The reload entry point: loads `text` with `master` through
    /// [`load_credentials`] and puts the result in force. On any error the
    /// previous set stays in force and the error is returned for the caller to
    /// log. Returns the number of access keys now in force.
    pub fn reload(&self, text: &str, master: &MasterKey) -> Result<usize, CredentialError> {
        let set = load_credentials(text, master)?;
        let count = set.len();
        self.replace(set);
        Ok(count)
    }
}

impl fmt::Debug for SharedCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SharedCredentials")
            .field(&self.current())
            .finish()
    }
}
