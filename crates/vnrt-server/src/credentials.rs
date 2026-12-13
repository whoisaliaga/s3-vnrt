//! The credentials file and master key on disk (ADR-0011): the permission check,
//! the load at startup, and the reload `SIGHUP` triggers.
//!
//! Parsing and decryption live in `vnrt_auth::credentials`; this module owns the
//! files. Both must be regular files with mode `0600`, checked on the opened
//! handle so the file read is the file checked.

use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use vnrt_auth::{CredentialSet, MasterKey, SharedCredentials, load_credentials};

/// Default location of the master key.
pub const DEFAULT_MASTER_KEY_FILE: &str = "/etc/vnrt/master.key";

/// The only mode the credentials file and the master key may have.
pub const PRIVATE_MODE: u32 = 0o600;

/// Logged when a reload fails; the previous credentials stay in force.
pub const RELOAD_FAILED: &str = "credentials reload failed; the previous credentials stay in force";

/// Reads `path` after checking, on the opened file, that it is a regular file
/// with mode `0600`. `what` names the file in errors ("credentials file",
/// "master key file").
pub fn read_private_file(path: &Path, what: &str) -> anyhow::Result<Vec<u8>> {
    let mut file =
        File::open(path).with_context(|| format!("opening {what} {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("reading the metadata of {what} {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_file(),
        "{what} {} is not a regular file",
        path.display()
    );
    let mode = metadata.permissions().mode() & 0o7777;
    anyhow::ensure!(
        mode == PRIVATE_MODE,
        "{what} {} has mode {mode:04o}; it must be {PRIVATE_MODE:04o} (chmod 600 {})",
        path.display(),
        path.display()
    );
    let mut contents = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.read_to_end(&mut contents)
        .with_context(|| format!("reading {what} {}", path.display()))?;
    Ok(contents)
}

/// Reads and parses the master key at `path`.
pub fn read_master_key(path: &Path) -> anyhow::Result<MasterKey> {
    let contents = read_private_file(path, "master key file")?;
    MasterKey::parse(&contents).with_context(|| format!("master key file {}", path.display()))
}

/// Reads the credentials file at `path` as text.
pub fn read_credentials_text(path: &Path) -> anyhow::Result<String> {
    let contents = read_private_file(path, "credentials file")?;
    String::from_utf8(contents)
        .map_err(|_| anyhow::anyhow!("credentials file {} is not UTF-8", path.display()))
}

/// The credentials file and master key the server loads, and the shared set they
/// fill. Cloning it shares the set.
#[derive(Debug, Clone)]
pub struct CredentialSource {
    credentials_file: PathBuf,
    master_key_file: PathBuf,
    shared: SharedCredentials,
}

impl CredentialSource {
    /// Loads both files, failing closed on any problem: a wrong mode, a wrong
    /// master key, an entry that does not decrypt, or a file without entries.
    pub fn open(credentials_file: &Path, master_key_file: &Path) -> anyhow::Result<Self> {
        let set = load(credentials_file, master_key_file)?;
        Ok(Self {
            credentials_file: credentials_file.to_owned(),
            master_key_file: master_key_file.to_owned(),
            shared: SharedCredentials::new(set),
        })
    }

    /// The set a verifier reads; reloads take effect through it.
    pub fn shared(&self) -> &SharedCredentials {
        &self.shared
    }

    /// The credentials file.
    pub fn credentials_file(&self) -> &Path {
        &self.credentials_file
    }

    /// Re-reads both files and re-decrypts every entry. The new set is put in
    /// force only when all of it loaded; on any error the previous set stays.
    /// Returns the number of access keys now in force.
    pub fn reload(&self) -> anyhow::Result<usize> {
        let master = read_master_key(&self.master_key_file)?;
        let text = read_credentials_text(&self.credentials_file)?;
        self.shared
            .reload(&text, &master)
            .with_context(|| format!("credentials file {}", self.credentials_file.display()))
    }

    /// [`CredentialSource::reload`], logging the outcome. This is what `SIGHUP`
    /// runs.
    pub fn reload_and_log(&self) -> anyhow::Result<usize> {
        let outcome = self.reload();
        match &outcome {
            Ok(access_keys) => tracing::info!(
                credentials_file = %self.credentials_file.display(),
                access_keys,
                "credentials reloaded"
            ),
            Err(error) => tracing::error!(
                credentials_file = %self.credentials_file.display(),
                error = format!("{error:#}"),
                "{RELOAD_FAILED}"
            ),
        }
        outcome
    }
}

fn load(credentials_file: &Path, master_key_file: &Path) -> anyhow::Result<CredentialSet> {
    let master = read_master_key(master_key_file)?;
    let text = read_credentials_text(credentials_file)?;
    load_credentials(&text, &master)
        .with_context(|| format!("credentials file {}", credentials_file.display()))
}
