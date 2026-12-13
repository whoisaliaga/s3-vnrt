//! `vnrt-admin`: manages the credentials file of ADR-0011.
//!
//! - `key create` generates a secret for a new access key, appends its encrypted
//!   entry, and prints the secret once on stdout.
//! - `key rotate` appends a second entry with a new secret for an existing access
//!   key; the old secret keeps working until its entry is removed from the file
//!   and the server reloads (`SIGHUP`).
//! - `key list` prints access keys and owners, never a secret.
//!
//! The file is changed by writing a complete new version next to it (mode
//! `0600`) and renaming it into place, so a reader never sees half a file. The new
//! entry is appended as text, so comments and layout already in the file stay.
//! Before writing, every existing entry is decrypted with the given master key,
//! so the tool never mixes master keys in one file.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use vnrt_auth::credentials::{CREDENTIALS_VERSION, generate_secret, is_valid_access_key};
use vnrt_auth::{CredentialsFile, Entry, SecretKey};

use crate::credentials::{
    DEFAULT_MASTER_KEY_FILE, PRIVATE_MODE, read_credentials_text, read_master_key,
};

/// Command-line interface of `vnrt-admin`.
#[derive(Debug, Parser)]
#[command(
    name = "vnrt-admin",
    version,
    about = "Manage vnrt-server credentials",
    after_help = "The credentials file and the master key file must have mode 0600. After \
                  a change, send SIGHUP to vnrt-server to reload the file."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

/// Top-level commands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Manage access keys.
    #[command(subcommand)]
    Key(KeyCommand),
}

/// `vnrt-admin key ...`.
#[derive(Debug, Subcommand)]
pub enum KeyCommand {
    /// Create an access key: prints its new secret once on stdout and stores only
    /// the encrypted form. Creates the credentials file if it does not exist.
    Create {
        /// Credentials file.
        #[arg(long, value_name = "PATH")]
        credentials: PathBuf,
        /// Master key file (32 raw bytes or 64 hexadecimal characters).
        #[arg(
            long,
            value_name = "PATH",
            env = "VNRT_MASTER_KEY_FILE",
            default_value = DEFAULT_MASTER_KEY_FILE
        )]
        master_key: PathBuf,
        /// The new access key ID.
        #[arg(long, value_name = "ID")]
        access_key: String,
        /// Who the key belongs to.
        #[arg(long, value_name = "TEXT")]
        owner: String,
    },
    /// Add a new secret to an existing access key: prints it once on stdout. The
    /// old secret keeps working until its entry is removed from the file.
    Rotate {
        /// Credentials file.
        #[arg(long, value_name = "PATH")]
        credentials: PathBuf,
        /// Master key file (32 raw bytes or 64 hexadecimal characters).
        #[arg(
            long,
            value_name = "PATH",
            env = "VNRT_MASTER_KEY_FILE",
            default_value = DEFAULT_MASTER_KEY_FILE
        )]
        master_key: PathBuf,
        /// The access key to rotate.
        #[arg(long, value_name = "ID")]
        access_key: String,
    },
    /// List access keys and owners, one entry per line, tab-separated. Never
    /// prints a secret.
    List {
        /// Credentials file.
        #[arg(long, value_name = "PATH")]
        credentials: PathBuf,
    },
}

/// Runs `cli`, writing results to `stdout` and notes to `stderr`.
pub fn run(cli: Cli, stdout: &mut dyn Write, stderr: &mut dyn Write) -> anyhow::Result<()> {
    match cli.command {
        Command::Key(KeyCommand::Create {
            credentials,
            master_key,
            access_key,
            owner,
        }) => {
            let secret = add_secret(&credentials, &master_key, &access_key, Some(owner))?;
            writeln!(stdout, "{}", secret.expose())?;
            writeln!(
                stderr,
                "created access key {access_key} in {}; the secret above is shown only once. \
                 Send SIGHUP to vnrt-server to load it.",
                credentials.display()
            )?;
        }
        Command::Key(KeyCommand::Rotate {
            credentials,
            master_key,
            access_key,
        }) => {
            let secret = add_secret(&credentials, &master_key, &access_key, None)?;
            writeln!(stdout, "{}", secret.expose())?;
            writeln!(
                stderr,
                "added a new secret for access key {access_key} in {}; the secret above is \
                 shown only once. The old secret keeps working until its entry is removed and \
                 vnrt-server reloads (SIGHUP).",
                credentials.display()
            )?;
        }
        Command::Key(KeyCommand::List { credentials }) => {
            let text = read_credentials_text(&credentials)?;
            let file = CredentialsFile::parse(&text)
                .with_context(|| format!("credentials file {}", credentials.display()))?;
            for entry in &file.keys {
                writeln!(stdout, "{}\t{}", entry.access_key, entry.owner)?;
            }
        }
    }
    Ok(())
}

/// Appends a new entry for `access_key` with a fresh secret and returns the
/// secret. `owner` is `Some` for `create` (the key must not exist yet) and
/// `None` for `rotate` (the key must exist; its owner is kept).
fn add_secret(
    credentials: &Path,
    master_key: &Path,
    access_key: &str,
    owner: Option<String>,
) -> anyhow::Result<SecretKey> {
    anyhow::ensure!(
        is_valid_access_key(access_key),
        "the access key must be non-empty printable ASCII without spaces, '/' or ','"
    );
    let master = read_master_key(master_key)?;

    let existing = match std::fs::symlink_metadata(credentials) {
        Ok(_) => read_credentials_text(credentials)?,
        Err(error) if error.kind() == ErrorKind::NotFound && owner.is_some() => {
            format!("version = {CREDENTIALS_VERSION}\n")
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("opening credentials file {}", credentials.display()));
        }
    };
    let context = || format!("credentials file {}", credentials.display());
    let file = CredentialsFile::parse(&existing).with_context(context)?;
    file.decrypt(&master).with_context(context)?;

    let current_owner = file
        .keys
        .iter()
        .rev()
        .find(|entry| entry.access_key == access_key)
        .map(|entry| entry.owner.clone());
    let owner = match (owner, current_owner) {
        (Some(_), Some(_)) => anyhow::bail!(
            "access key {access_key} already exists in {}; use `vnrt-admin key rotate` to give \
             it a new secret",
            credentials.display()
        ),
        (Some(owner), None) => owner,
        (None, Some(owner)) => owner,
        (None, None) => anyhow::bail!(
            "access key {access_key} does not exist in {}; use `vnrt-admin key create`",
            credentials.display()
        ),
    };

    let secret = generate_secret();
    let entry = Entry::encrypt(&master, access_key, owner, &secret);
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push('\n');
    updated.push_str(&entry.to_toml_block());

    // What is written must load, with every entry, under this master key.
    CredentialsFile::parse(&updated)
        .and_then(|file| file.decrypt(&master))
        .with_context(context)?;
    write_private(credentials, &updated)?;
    Ok(secret)
}

/// Replaces `path` with `contents`: written to a new mode-0600 file in the same
/// directory, synced, then renamed over `path`.
fn write_private(path: &Path, contents: &str) -> anyhow::Result<()> {
    let name = path
        .file_name()
        .with_context(|| format!("{} does not name a file", path.display()))?;
    let mut temporary_name = std::ffi::OsString::from(".");
    temporary_name.push(name);
    temporary_name.push(format!(".vnrt-admin-{}.tmp", std::process::id()));
    let temporary = path.with_file_name(temporary_name);

    let written = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_MODE)
            .open(&temporary)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if let Err(error) = written {
        // Only the file this call created; `create_new` guarantees it was ours,
        // unless creating it is what failed.
        if error.kind() != ErrorKind::AlreadyExists {
            let _ = std::fs::remove_file(&temporary);
        }
        return Err(error).with_context(|| format!("writing {}", path.display()));
    }
    if let Some(directory) = path.parent().filter(|dir| !dir.as_os_str().is_empty())
        && let Ok(directory) = std::fs::File::open(directory)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}
