//! The encrypted credentials file (ADR-0011): `vnrt-admin key create|rotate|list`,
//! the permission checks, failing closed on a wrong master key, and the `SIGHUP`
//! reload of a running server.

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

use clap::Parser as _;
use vnrt_auth::{
    CredentialsFile, Header, MasterKey, RequestHead, SecretKey, Signer, UNSIGNED_PAYLOAD,
    format_amz_date, load_credentials,
};
use vnrt_http::Authentication;
use vnrt_server::{Config, CredentialSource, RELOAD_FAILED, STATIC_KEYS_WARNING};

const SERVER: &str = env!("CARGO_BIN_EXE_vnrt-server");
const ADMIN: &str = env!("CARGO_BIN_EXE_vnrt-admin");

/// A scratch directory with a master key and paths for the credentials file.
struct Scratch {
    dir: tempfile::TempDir,
}

impl Scratch {
    fn new() -> Self {
        let scratch = Self {
            dir: tempfile::tempdir().expect("tempdir"),
        };
        write_private(&scratch.master(), &"5a".repeat(32));
        scratch
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn master(&self) -> PathBuf {
        self.path("master.key")
    }

    fn credentials(&self) -> PathBuf {
        self.path("credentials.toml")
    }

    fn master_key(&self) -> MasterKey {
        MasterKey::parse(&fs::read(self.master()).expect("read master key")).expect("master key")
    }

    fn admin(&self, args: &[&str]) -> Output {
        Command::new(ADMIN)
            .args(args)
            .env_remove("VNRT_MASTER_KEY_FILE")
            .output()
            .expect("run vnrt-admin")
    }

    /// `vnrt-admin key create`; returns the printed secret.
    fn create(&self, access_key: &str, owner: &str) -> String {
        let output = self.admin(&[
            "key",
            "create",
            "--credentials",
            self.credentials().to_str().unwrap(),
            "--master-key",
            self.master().to_str().unwrap(),
            "--access-key",
            access_key,
            "--owner",
            owner,
        ]);
        secret_of(&output)
    }

    /// `vnrt-admin key rotate`; returns the printed secret.
    fn rotate(&self, access_key: &str) -> String {
        let output = self.admin(&[
            "key",
            "rotate",
            "--credentials",
            self.credentials().to_str().unwrap(),
            "--master-key",
            self.master().to_str().unwrap(),
            "--access-key",
            access_key,
        ]);
        secret_of(&output)
    }

    fn list(&self) -> Output {
        self.admin(&[
            "key",
            "list",
            "--credentials",
            self.credentials().to_str().unwrap(),
        ])
    }

    fn credentials_text(&self) -> String {
        fs::read_to_string(self.credentials()).expect("read credentials")
    }

    /// Rewrites the credentials file keeping only the entries of `access_key`.
    fn keep_only(&self, access_key: &str) {
        let file = CredentialsFile::parse(&self.credentials_text()).expect("parse");
        let mut text = "version = 1\n".to_owned();
        for entry in file.keys.iter().filter(|e| e.access_key == access_key) {
            text.push('\n');
            text.push_str(&entry.to_toml_block());
        }
        write_private(&self.credentials(), &text);
    }
}

fn write_private(path: &Path, contents: &str) {
    fs::write(path, contents).expect("write");
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("chmod");
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

fn mode_of(path: &Path) -> u32 {
    fs::metadata(path).expect("metadata").permissions().mode() & 0o7777
}

fn secret_of(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "vnrt-admin failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "exactly one line, the secret: {stdout:?}");
    assert_eq!(lines[0].len(), 40, "{stdout:?}");
    lines[0].to_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn create_prints_the_secret_once_and_stores_only_its_ciphertext() {
    let scratch = Scratch::new();
    let secret = scratch.create("ops", "platform team");

    let text = scratch.credentials_text();
    assert_eq!(mode_of(&scratch.credentials()), 0o600);
    assert!(text.starts_with("version = 1\n"), "{text}");
    assert!(text.contains("[[key]]"), "{text}");
    assert!(text.contains("access_key = \"ops\""), "{text}");
    assert!(text.contains("owner = \"platform team\""), "{text}");
    assert!(text.contains("secret = \"enc:v1:"), "{text}");
    assert!(
        !text.contains(&secret),
        "the plaintext secret is never stored"
    );

    let set = load_credentials(&text, &scratch.master_key()).expect("decrypts");
    assert_eq!(set.secrets("ops"), Some(&[SecretKey::new(&secret)][..]));

    let list = scratch.list();
    assert!(list.status.success(), "{}", stderr_of(&list));
    assert_eq!(
        String::from_utf8_lossy(&list.stdout),
        "ops\tplatform team\n"
    );
    assert!(!String::from_utf8_lossy(&list.stdout).contains(&secret));
    assert!(!String::from_utf8_lossy(&list.stdout).contains("enc:v1"));
    assert!(!stderr_of(&list).contains(&secret));

    // Creating the same key again is refused and leaves the file as it was.
    let again = scratch.admin(&[
        "key",
        "create",
        "--credentials",
        scratch.credentials().to_str().unwrap(),
        "--master-key",
        scratch.master().to_str().unwrap(),
        "--access-key",
        "ops",
        "--owner",
        "someone",
    ]);
    assert!(!again.status.success());
    assert!(again.stdout.is_empty());
    assert!(stderr_of(&again).contains("access key ops already exists"));
    assert_eq!(scratch.credentials_text(), text);
}

#[test]
fn rotate_adds_a_second_secret_and_keeps_the_first() {
    let scratch = Scratch::new();
    // An operator's comment survives the tool's edits.
    write_private(&scratch.credentials(), "# managed by ops\nversion = 1\n");
    let old = scratch.create("ops", "platform team");
    let new = scratch.rotate("ops");
    assert_ne!(old, new);

    let text = scratch.credentials_text();
    assert!(text.starts_with("# managed by ops\n"), "{text}");
    assert!(!text.contains(&old) && !text.contains(&new));
    let set = load_credentials(&text, &scratch.master_key()).expect("decrypts");
    assert_eq!(
        set.secrets("ops"),
        Some(&[SecretKey::new(&old), SecretKey::new(&new)][..])
    );
    assert_eq!(
        String::from_utf8_lossy(&scratch.list().stdout),
        "ops\tplatform team\nops\tplatform team\n"
    );

    let unknown = scratch.admin(&[
        "key",
        "rotate",
        "--credentials",
        scratch.credentials().to_str().unwrap(),
        "--master-key",
        scratch.master().to_str().unwrap(),
        "--access-key",
        "nobody",
    ]);
    assert!(!unknown.status.success());
    assert!(stderr_of(&unknown).contains("access key nobody does not exist"));
    assert_eq!(scratch.credentials_text(), text);
}

#[test]
fn the_admin_refuses_open_permissions_and_a_different_master_key() {
    let scratch = Scratch::new();
    scratch.create("ops", "team");
    let text = scratch.credentials_text();
    let create_args = |master: &Path| {
        vec![
            "key".to_owned(),
            "create".to_owned(),
            "--credentials".to_owned(),
            scratch.credentials().to_str().unwrap().to_owned(),
            "--master-key".to_owned(),
            master.to_str().unwrap().to_owned(),
            "--access-key".to_owned(),
            "second".to_owned(),
            "--owner".to_owned(),
            "team".to_owned(),
        ]
    };
    let run = |args: Vec<String>| {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        scratch.admin(&args)
    };

    chmod(&scratch.credentials(), 0o644);
    let refused = run(create_args(&scratch.master()));
    assert!(!refused.status.success());
    assert!(
        stderr_of(&refused).contains(&format!(
            "credentials file {} has mode 0644",
            scratch.credentials().display()
        )),
        "{}",
        stderr_of(&refused)
    );
    let listed = scratch.list();
    assert!(!listed.status.success());
    assert!(stderr_of(&listed).contains("has mode 0644"));
    chmod(&scratch.credentials(), 0o600);

    chmod(&scratch.master(), 0o640);
    let refused = run(create_args(&scratch.master()));
    assert!(
        stderr_of(&refused).contains(&format!(
            "master key file {} has mode 0640",
            scratch.master().display()
        )),
        "{}",
        stderr_of(&refused)
    );
    chmod(&scratch.master(), 0o600);

    let other = scratch.path("other.key");
    write_private(&other, &"7b".repeat(32));
    let refused = run(create_args(&other));
    assert!(!refused.status.success());
    assert!(
        stderr_of(&refused).contains("does not decrypt with this master key"),
        "{}",
        stderr_of(&refused)
    );
    assert!(refused.stdout.is_empty());
    assert_eq!(scratch.credentials_text(), text);
}

fn config(scratch: &Scratch, extra: &[&str]) -> Config {
    let credentials = scratch.credentials();
    let master = scratch.master();
    let mut args = vec![
        "vnrt-server",
        "--credentials-file",
        credentials.to_str().unwrap(),
        "--master-key-file",
        master.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    Config::try_parse_from(args).expect("valid arguments")
}

fn refusal(config: &Config) -> String {
    match config.authentication() {
        Ok(authentication) => panic!("must be refused, got {authentication:?}"),
        Err(error) => format!("{error:#}"),
    }
}

#[test]
fn the_configuration_loads_the_file_and_fails_closed() {
    let scratch = Scratch::new();
    let secret = scratch.create("ops", "team");
    let Authentication::SigV4(verifier) = config(&scratch, &[]).authentication().expect("sigv4")
    else {
        panic!("expected SigV4");
    };
    assert_eq!(verifier.key_count(), 1);
    assert!(!format!("{verifier:?}").contains(&secret));

    // A wrong master key fails closed and names no secret material.
    write_private(&scratch.master(), &"00".repeat(32));
    let error = refusal(&config(&scratch, &[]));
    assert!(
        error.contains("key entry 1 (access key ops) does not decrypt with this master key"),
        "{error}"
    );
    assert!(
        !error.contains(&secret) && !error.contains("enc:v1"),
        "{error}"
    );

    write_private(&scratch.master(), "short");
    let error = refusal(&config(&scratch, &[]));
    assert!(
        error.contains(
            "the master key must be exactly 32 raw bytes or 64 hexadecimal characters; found 5 \
             bytes"
        ),
        "{error}"
    );
    write_private(&scratch.master(), &"5a".repeat(32));

    chmod(&scratch.credentials(), 0o644);
    let error = refusal(&config(&scratch, &[]));
    assert!(
        error.contains(&format!(
            "credentials file {} has mode 0644; it must be 0600",
            scratch.credentials().display()
        )),
        "{error}"
    );
    chmod(&scratch.credentials(), 0o600);

    let missing = Config::try_parse_from([
        "vnrt-server",
        "--credentials-file",
        scratch.credentials().to_str().unwrap(),
        "--master-key-file",
        scratch.path("missing.key").to_str().unwrap(),
    ])
    .expect("valid arguments");
    let error = refusal(&missing);
    assert!(error.contains("opening master key file"), "{error}");

    // The flags do not mix with the other credential sources.
    for extra in [
        &["--allow-anonymous"][..],
        &["--access-key", "k", "--secret-key", "s"][..],
    ] {
        let mut args = vec![
            "vnrt-server",
            "--credentials-file",
            "/nonexistent/credentials.toml",
        ];
        args.extend_from_slice(extra);
        assert!(Config::try_parse_from(args).is_err(), "{extra:?}");
    }
}

#[test]
fn the_master_key_file_has_a_default_and_an_environment_variable() {
    let defaults = Config::try_parse_from(["vnrt-server"]).expect("defaults");
    assert_eq!(
        defaults.master_key_file,
        PathBuf::from(vnrt_server::DEFAULT_MASTER_KEY_FILE)
    );
    assert_eq!(defaults.credentials_file, None);

    let help = <Config as clap::CommandFactory>::command()
        .render_long_help()
        .to_string();
    for text in [
        "--credentials-file",
        "--master-key-file",
        "VNRT_MASTER_KEY_FILE",
        "/etc/vnrt/master.key",
        "SIGHUP",
    ] {
        assert!(help.contains(text), "{text}: {help}");
    }
}

#[test]
fn a_reload_puts_a_good_file_in_force_and_keeps_the_previous_set_otherwise() {
    let scratch = Scratch::new();
    scratch.create("first", "team");
    let source = CredentialSource::open(&scratch.credentials(), &scratch.master()).expect("open");
    let in_force = |source: &CredentialSource| {
        let set = source.shared().current();
        let mut keys: Vec<&str> = ["first", "second"]
            .into_iter()
            .filter(|key| set.secrets(key).is_some())
            .collect();
        keys.sort_unstable();
        keys.join(",")
    };
    assert_eq!(in_force(&source), "first");

    scratch.create("second", "team");
    assert_eq!(source.reload().expect("reload"), 2);
    assert_eq!(in_force(&source), "first,second");

    let good = scratch.credentials_text();
    for (label, break_it) in [
        (
            "syntax",
            Box::new(|s: &Scratch| write_private(&s.credentials(), "version = 1\n[[key]\n"))
                as Box<dyn Fn(&Scratch)>,
        ),
        (
            "mode",
            Box::new(|s: &Scratch| chmod(&s.credentials(), 0o644)),
        ),
        (
            "master key",
            Box::new(|s: &Scratch| write_private(&s.master(), &"11".repeat(32))),
        ),
        (
            "no keys",
            Box::new(|s: &Scratch| write_private(&s.credentials(), "version = 1\n")),
        ),
    ] {
        break_it(&scratch);
        assert!(source.reload_and_log().is_err(), "{label}");
        assert_eq!(in_force(&source), "first,second", "{label}");
        write_private(&scratch.credentials(), &good);
        write_private(&scratch.master(), &"5a".repeat(32));
    }

    scratch.keep_only("second");
    assert_eq!(source.reload().expect("reload"), 1);
    assert_eq!(in_force(&source), "second");
}

/// A running `vnrt-server` and its log lines.
struct Server {
    child: Child,
    lines: Receiver<String>,
    log: String,
    port: u16,
}

impl Server {
    fn spawn(args: &[&str]) -> Child {
        Command::new(SERVER)
            .args(args)
            .env_remove("VNRT_ACCESS_KEY")
            .env_remove("VNRT_SECRET_KEY")
            .env_remove("VNRT_MASTER_KEY_FILE")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn vnrt-server")
    }

    fn start(args: &[&str]) -> Self {
        let mut child = Self::spawn(args);
        let stdout = child.stdout.take().expect("stdout");
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut server = Self {
            child,
            lines,
            log: String::new(),
            port: 0,
        };
        let line = server.wait_for("listening");
        server.port = line
            .split("127.0.0.1:")
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|digits| digits.parse().ok())
            .expect("port in the listening line");
        server
    }

    /// Reads log lines until one contains `needle`; returns it.
    fn wait_for(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let Ok(line) = self.lines.recv_timeout(left) else {
                break;
            };
            self.log.push_str(&line);
            self.log.push('\n');
            if line.contains(needle) {
                return line;
            }
        }
        let _ = self.child.kill();
        panic!("the server never logged {needle:?}:\n{}", self.log);
    }

    fn hangup(&self) {
        let status = Command::new("kill")
            .args(["-HUP", &self.child.id().to_string()])
            .status()
            .expect("kill -HUP");
        assert!(status.success());
    }

    /// A `GET /` signed with `access_key`/`secret`; returns the status line.
    fn signed_get(&self, access_key: &str, secret: &str) -> String {
        let host = format!("127.0.0.1:{}", self.port);
        let timestamp = format_amz_date(SystemTime::now());
        let headers: Vec<Header<'_>> = vec![
            ("host", host.as_bytes()),
            ("x-amz-content-sha256", UNSIGNED_PAYLOAD.as_bytes()),
            ("x-amz-date", timestamp.as_bytes()),
        ];
        let head = RequestHead {
            method: "GET",
            path: "/",
            query: "",
            headers: &headers,
        };
        let authorization = Signer::new(access_key, SecretKey::new(secret), "us-east-1", "s3")
            .authorization(
                &head,
                &timestamp,
                "host;x-amz-content-sha256;x-amz-date",
                UNSIGNED_PAYLOAD,
            );
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        write!(
            stream,
            "GET / HTTP/1.1\r\nHost: {host}\r\nx-amz-content-sha256: {UNSIGNED_PAYLOAD}\r\n\
             x-amz-date: {timestamp}\r\nAuthorization: {authorization}\r\n\
             Connection: close\r\n\r\n"
        )
        .expect("write");
        let mut response = String::new();
        let _ = stream.read_to_string(&mut response);
        response.lines().next().unwrap_or_default().to_owned()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_running_server_reloads_on_sighup_and_keeps_its_keys_on_a_bad_file() {
    let scratch = Scratch::new();
    let first = scratch.create("first", "team");
    let data_dir = scratch.path("data");
    let mut server = Server::start(&[
        "--listen",
        "127.0.0.1:0",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--credentials-file",
        scratch.credentials().to_str().unwrap(),
        "--master-key-file",
        scratch.master().to_str().unwrap(),
    ]);
    assert!(server.signed_get("first", &first).contains("200"));
    assert!(server.signed_get("first", "wrong").contains("403"));

    let second = scratch.create("second", "team");
    assert!(server.signed_get("second", &second).contains("403"));
    server.hangup();
    server.wait_for("credentials reloaded");
    assert!(server.signed_get("second", &second).contains("200"));
    assert!(server.signed_get("first", &first).contains("200"));

    // Rotation: both secrets of `second` work while both entries exist.
    let rotated = scratch.rotate("second");
    server.hangup();
    server.wait_for("credentials reloaded");
    assert!(server.signed_get("second", &second).contains("200"));
    assert!(server.signed_get("second", &rotated).contains("200"));

    // A broken file keeps the previous keys and logs the error.
    let good = scratch.credentials_text();
    write_private(&scratch.credentials(), "version = 1\n[[key]\n");
    server.hangup();
    server.wait_for(RELOAD_FAILED);
    assert!(server.signed_get("first", &first).contains("200"));
    write_private(&scratch.credentials(), &good);

    // Removing `first` takes effect on the next reload.
    scratch.keep_only("second");
    server.hangup();
    server.wait_for("credentials reloaded");
    assert!(server.signed_get("first", &first).contains("403"));
    assert!(server.signed_get("second", &rotated).contains("200"));

    for secret in [&first, &second, &rotated] {
        assert!(!server.log.contains(secret.as_str()), "{}", server.log);
    }
    assert!(!server.log.contains("enc:v1"), "{}", server.log);
    assert!(!server.log.contains(STATIC_KEYS_WARNING), "{}", server.log);
}

fn refused_start(scratch: &Scratch, data_dir: &Path) -> String {
    let child = Server::spawn(&[
        "--listen",
        "127.0.0.1:0",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--credentials-file",
        scratch.credentials().to_str().unwrap(),
        "--master-key-file",
        scratch.master().to_str().unwrap(),
    ]);
    let output = child.wait_with_output().expect("wait");
    assert!(!output.status.success());
    assert!(!data_dir.exists(), "refused before touching storage");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn the_binary_refuses_open_files_and_a_wrong_master_key() {
    let scratch = Scratch::new();
    let secret = scratch.create("ops", "team");
    let data_dir = scratch.path("data");

    chmod(&scratch.credentials(), 0o644);
    let stderr = refused_start(&scratch, &data_dir);
    assert!(
        stderr.contains(&format!(
            "credentials file {} has mode 0644; it must be 0600",
            scratch.credentials().display()
        )),
        "{stderr}"
    );
    chmod(&scratch.credentials(), 0o600);

    chmod(&scratch.master(), 0o604);
    let stderr = refused_start(&scratch, &data_dir);
    assert!(
        stderr.contains(&format!(
            "master key file {} has mode 0604",
            scratch.master().display()
        )),
        "{stderr}"
    );

    write_private(&scratch.master(), &"99".repeat(32));
    let stderr = refused_start(&scratch, &data_dir);
    assert!(
        stderr.contains("does not decrypt with this master key"),
        "{stderr}"
    );
    assert!(
        !stderr.contains(&secret) && !stderr.contains("enc:v1"),
        "{stderr}"
    );
}

#[test]
fn static_keys_still_work_with_a_warning() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let server = Server::start(&[
        "--listen",
        "127.0.0.1:0",
        "--data-dir",
        data_dir.to_str().unwrap(),
        "--access-key",
        "local",
        "--secret-key",
        "local-secret",
    ]);
    assert!(server.signed_get("local", "local-secret").contains("200"));
    // The warning is logged before the listening line.
    assert!(server.log.contains(STATIC_KEYS_WARNING), "{}", server.log);
    assert!(!server.log.contains("local-secret"), "{}", server.log);
}
