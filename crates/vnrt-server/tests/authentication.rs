//! Authentication configuration: credentials, region, the anonymous opt-out, and
//! the binary refusing to start without credentials.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use clap::Parser as _;
use vnrt_http::Authentication;
use vnrt_server::{
    ANONYMOUS_WARNING, Config, DEFAULT_REGION, NO_CREDENTIALS, UNSIGNED_PAYLOAD_WARNING,
};

const BINARY: &str = env!("CARGO_BIN_EXE_vnrt-server");

fn parse(args: &[&str]) -> Config {
    Config::try_parse_from(std::iter::once("vnrt-server").chain(args.iter().copied()))
        .expect("valid arguments")
}

fn error_of(config: &Config) -> String {
    match config.authentication() {
        Ok(authentication) => panic!("configuration must be refused, got {authentication:?}"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn credentials_and_region_build_a_sigv4_verifier() {
    let config = parse(&[
        "--access-key",
        "first",
        "--secret-key",
        "first-secret",
        "--access-key",
        "second",
        "--secret-key",
        "second-secret",
    ]);
    assert_eq!(config.region, DEFAULT_REGION);
    let Authentication::SigV4(verifier) = config.authentication().expect("sigv4") else {
        panic!("expected SigV4");
    };
    assert_eq!(verifier.key_count(), 2);
    assert_eq!(verifier.region(), "us-east-1");
    assert!(!verifier.allows_unsigned_payload());

    let config = parse(&[
        "--access-key",
        "k",
        "--secret-key",
        "s",
        "--region",
        "eu-central-1",
        "--allow-unsigned-payload",
    ]);
    let Authentication::SigV4(verifier) = config.authentication().expect("sigv4") else {
        panic!("expected SigV4");
    };
    assert_eq!(verifier.region(), "eu-central-1");
    assert!(verifier.allows_unsigned_payload());
}

#[test]
fn no_credentials_is_refused_unless_anonymous_is_explicit() {
    let defaults = parse(&[]);
    assert!(!defaults.allow_anonymous);
    assert_eq!(error_of(&defaults), NO_CREDENTIALS);

    let anonymous = parse(&["--allow-anonymous"]);
    assert!(
        anonymous
            .authentication()
            .expect("anonymous")
            .is_anonymous()
    );

    assert!(
        Config::try_parse_from([
            "vnrt-server",
            "--allow-anonymous",
            "--access-key",
            "k",
            "--secret-key",
            "s"
        ])
        .is_err()
    );
}

#[test]
fn malformed_credentials_are_refused() {
    let unpaired = parse(&[
        "--access-key",
        "a",
        "--access-key",
        "b",
        "--secret-key",
        "s",
    ]);
    assert!(error_of(&unpaired).contains("exactly one --secret-key"));

    let only_secret = parse(&["--secret-key", "s"]);
    assert!(error_of(&only_secret).contains("exactly one --secret-key"));

    let duplicate = parse(&[
        "--access-key",
        "a",
        "--secret-key",
        "s",
        "--access-key",
        "a",
        "--secret-key",
        "t",
    ]);
    assert!(error_of(&duplicate).contains("configured twice"));

    let empty_secret = parse(&["--access-key", "a", "--secret-key", ""]);
    assert!(error_of(&empty_secret).contains("secret key must not be empty"));

    let slash = parse(&["--access-key", "a/b", "--secret-key", "s"]);
    assert!(error_of(&slash).contains("'/'"));

    let region = parse(&["--access-key", "a", "--secret-key", "s", "--region", ""]);
    assert!(error_of(&region).contains("--region"));
}

#[test]
fn secrets_stay_out_of_debug_output_and_help() {
    let config = parse(&[
        "--access-key",
        "visible-id",
        "--secret-key",
        "hidden-secret",
    ]);
    let debug = format!("{config:?}");
    assert!(debug.contains("visible-id"), "{debug}");
    assert!(!debug.contains("hidden-secret"), "{debug}");

    let help = <Config as clap::CommandFactory>::command()
        .render_long_help()
        .to_string();
    for flag in [
        "--access-key",
        "--secret-key",
        "--region",
        "--allow-anonymous",
        "--allow-unsigned-payload",
        "VNRT_ACCESS_KEY",
        "VNRT_SECRET_KEY",
    ] {
        assert!(help.contains(flag), "{flag}: {help}");
    }
}

/// Starts the binary with a clean authentication environment.
fn spawn(args: &[&str], env: &[(&str, &str)]) -> Child {
    let mut command = Command::new(BINARY);
    command
        .args(args)
        .env_remove("VNRT_ACCESS_KEY")
        .env_remove("VNRT_SECRET_KEY")
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    command.spawn().expect("spawn vnrt-server")
}

/// Reads the server's log until it reports its address; returns the port and
/// every line read so far. Kills the child when it never gets there.
fn wait_until_listening(child: &mut Child) -> (u16, String) {
    let stdout = child.stdout.take().expect("stdout");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });

    let mut log = String::new();
    while let Ok(line) = receiver.recv_timeout(Duration::from_secs(30)) {
        log.push_str(&line);
        log.push('\n');
        if line.contains("listening")
            && let Some(port) = line.split("127.0.0.1:").nth(1).and_then(|rest| {
                rest.split(|c: char| !c.is_ascii_digit())
                    .next()
                    .and_then(|digits| digits.parse().ok())
            })
        {
            return (port, log);
        }
    }
    let _ = child.kill();
    panic!("the server never reported its address:\n{log}");
}

/// Sends one raw unsigned request and returns the status line.
fn unsigned_get(port: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("write");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response.lines().next().unwrap_or_default().to_owned()
}

#[test]
fn the_binary_refuses_to_start_without_credentials() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let child = spawn(
        &[
            "--listen",
            "127.0.0.1:0",
            "--data-dir",
            data_dir.to_str().expect("utf-8 path"),
        ],
        &[],
    );
    let output = child.wait_with_output().expect("wait");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no credentials configured"), "{stderr}");
    // Refused before touching storage.
    assert!(!data_dir.exists());
}

#[test]
fn the_binary_takes_credentials_from_the_environment() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let mut child = spawn(
        &[
            "--listen",
            "127.0.0.1:0",
            "--data-dir",
            data_dir.to_str().expect("utf-8 path"),
        ],
        &[
            ("VNRT_ACCESS_KEY", "env-key"),
            ("VNRT_SECRET_KEY", "env-secret"),
        ],
    );
    let (port, log) = wait_until_listening(&mut child);
    let status = unsigned_get(port);
    let _ = child.kill();
    let _ = child.wait();

    assert!(log.contains("SigV4 authentication enabled"), "{log}");
    assert!(!log.contains("env-secret"), "{log}");
    assert!(!log.contains(ANONYMOUS_WARNING), "{log}");
    assert!(!log.contains(UNSIGNED_PAYLOAD_WARNING), "{log}");
    assert!(status.contains("403"), "{status}");
}

#[test]
fn the_binary_warns_on_every_start_with_unsigned_payloads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let mut child = spawn(
        &[
            "--listen",
            "127.0.0.1:0",
            "--data-dir",
            data_dir.to_str().expect("utf-8 path"),
            "--allow-unsigned-payload",
        ],
        &[
            ("VNRT_ACCESS_KEY", "env-key"),
            ("VNRT_SECRET_KEY", "env-secret"),
        ],
    );
    let (_port, log) = wait_until_listening(&mut child);
    let _ = child.kill();
    let _ = child.wait();

    assert!(log.contains(UNSIGNED_PAYLOAD_WARNING), "{log}");
    assert!(!log.contains(ANONYMOUS_WARNING), "{log}");
}

#[test]
fn the_binary_warns_on_every_anonymous_start() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let mut child = spawn(
        &[
            "--listen",
            "127.0.0.1:0",
            "--data-dir",
            data_dir.to_str().expect("utf-8 path"),
            "--allow-anonymous",
        ],
        &[],
    );
    let (port, log) = wait_until_listening(&mut child);
    let status = unsigned_get(port);
    let _ = child.kill();
    let _ = child.wait();

    assert!(log.contains(ANONYMOUS_WARNING), "{log}");
    assert!(status.contains("200"), "{status}");
}
