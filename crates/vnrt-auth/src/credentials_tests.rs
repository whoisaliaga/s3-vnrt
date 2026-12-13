//! The credentials file of ADR-0011: master key parsing, encryption at rest, the
//! access key as additional data, failures that never print a secret, and the
//! atomic reload a verifier sees.

use super::credentials::{CREDENTIALS_VERSION, SECRET_PREFIX, encrypt_secret, generate_secret};
use super::*;

const NOW: &str = "20261212T120000Z";

fn master(byte: u8) -> MasterKey {
    MasterKey::parse(&[byte; 32]).expect("32 raw bytes")
}

fn file_with(entries: &[Entry]) -> String {
    let mut text = format!("version = {CREDENTIALS_VERSION}\n");
    for entry in entries {
        text.push('\n');
        text.push_str(&entry.to_toml_block());
    }
    text
}

/// Signs a request with `access_key`/`secret` and verifies it at [`NOW`].
fn verify_as(verifier: &Verifier, access_key: &str, secret: &str) -> Result<Verified, AuthError> {
    let mut headers: Vec<(String, Vec<u8>)> = vec![
        ("host".into(), b"localhost:9000".to_vec()),
        ("x-amz-date".into(), NOW.as_bytes().to_vec()),
        (
            "x-amz-content-sha256".into(),
            UNSIGNED_PAYLOAD.as_bytes().to_vec(),
        ),
    ];
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let borrowed: Vec<Header<'_>> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_slice()))
        .collect();
    let head = RequestHead {
        method: "GET",
        path: "/",
        query: "",
        headers: &borrowed,
    };
    let authorization = Signer::new(access_key, SecretKey::new(secret), "us-east-1", "s3")
        .authorization(&head, NOW, signed_headers, UNSIGNED_PAYLOAD);
    headers.push(("authorization".into(), authorization.into_bytes()));
    let borrowed: Vec<Header<'_>> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_slice()))
        .collect();
    verifier.verify(
        &RequestHead {
            method: "GET",
            path: "/",
            query: "",
            headers: &borrowed,
        },
        parse_amz_date(NOW).expect("timestamp"),
    )
}

#[test]
fn master_key_is_32_raw_bytes_or_64_hex_characters() {
    let raw = [0xabu8; 32];
    let hex = "ab".repeat(32);
    let entry = Entry::encrypt(
        &MasterKey::parse(&raw).expect("raw"),
        "k",
        "o",
        &SecretKey::new("s"),
    );
    // The same key, written either way, decrypts the same entry.
    for contents in [
        hex.clone(),
        hex.to_uppercase(),
        format!("{hex}\n"),
        format!("{hex}\r\n"),
    ] {
        let key = MasterKey::parse(contents.as_bytes()).expect("hex key");
        assert_eq!(
            load_credentials(&file_with(std::slice::from_ref(&entry)), &key)
                .expect("decrypts")
                .secrets("k"),
            Some(&[SecretKey::new("s")][..])
        );
    }

    for (contents, found) in [(&b""[..], 0), (&[1u8; 31][..], 31), (&[1u8; 33][..], 33)] {
        let error = MasterKey::parse(contents).expect_err("wrong length");
        assert_eq!(error, CredentialError::MasterKeyLength { found });
        assert_eq!(
            error.to_string(),
            format!(
                "the master key must be exactly 32 raw bytes or 64 hexadecimal characters; \
                 found {found} bytes"
            )
        );
    }
    let error = MasterKey::parse(format!("{hex}\n\n").as_bytes()).expect_err("two newlines");
    assert_eq!(error, CredentialError::MasterKeyLength { found: 66 });

    let not_hex = MasterKey::parse("zz".repeat(32).as_bytes()).expect_err("not hex");
    assert_eq!(not_hex, CredentialError::MasterKeyNotHex);
    assert_eq!(
        not_hex.to_string(),
        "the master key has 64 characters but they are not all hexadecimal"
    );
    assert_eq!(format!("{:?}", master(7)), "MasterKey(<redacted>)");
}

#[test]
fn secrets_are_encrypted_with_a_fresh_nonce_and_round_trip() {
    let key = master(1);
    let secret = SecretKey::new("plain-secret-value");
    let first = encrypt_secret(&key, "ops", &secret);
    let second = encrypt_secret(&key, "ops", &secret);
    assert_ne!(first, second, "every encryption draws a new nonce");

    let rest = first.strip_prefix(SECRET_PREFIX).expect("enc:v1: prefix");
    let (nonce, ciphertext) = rest.split_once(':').expect("nonce:ciphertext");
    assert_eq!(nonce.len(), 32, "24 bytes in base64url without padding");
    assert!(!nonce.contains('=') && !ciphertext.contains('='));
    assert!(!first.contains("plain-secret-value"));

    let entry = Entry {
        access_key: "ops".into(),
        owner: "platform team".into(),
        secret: first,
    };
    let text = file_with(&[entry]);
    assert!(text.contains("[[key]]"), "{text}");
    assert!(!text.contains("plain-secret-value"), "{text}");
    let set = load_credentials(&text, &key).expect("loads");
    assert_eq!(set.secrets("ops"), Some(&[secret][..]));
    assert_eq!(set.len(), 1);
}

#[test]
fn the_documented_file_layout_parses() {
    let key = master(2);
    let secret = encrypt_secret(&key, "vnrt-ops", &SecretKey::new("s3cr3t"));
    let text = format!(
        "version = 1\n\n# the operators' key\n[[key]]\naccess_key = \"vnrt-ops\"\n\
         owner      = \"platform team\"\nsecret     = \"{secret}\"\n"
    );
    let file = CredentialsFile::parse(&text).expect("parses");
    assert_eq!(file.version, 1);
    assert_eq!(file.keys.len(), 1);
    assert_eq!(file.keys[0].owner, "platform team");
    assert_eq!(
        file.decrypt(&key).expect("decrypts").secrets("vnrt-ops"),
        Some(&[SecretKey::new("s3cr3t")][..])
    );
}

#[test]
fn an_entry_moved_to_another_access_key_does_not_decrypt() {
    let key = master(3);
    let mut entry = Entry::encrypt(&key, "alice", "a", &SecretKey::new("alice-secret"));
    entry.access_key = "mallory".into();
    let error = load_credentials(&file_with(&[entry]), &key).expect_err("AAD mismatch");
    assert_eq!(
        error,
        CredentialError::Decrypt {
            entry: 1,
            access_key: "mallory".into()
        }
    );
}

#[test]
fn a_failed_decrypt_prints_no_secret_nonce_or_ciphertext() {
    let right = master(4);
    let good = Entry::encrypt(&right, "first", "o", &SecretKey::new("first-secret"));
    let other = Entry::encrypt(&right, "second", "o", &SecretKey::new("second-secret"));
    let text = file_with(&[good, other.clone()]);

    let error = load_credentials(&text, &master(5)).expect_err("wrong master key");
    assert_eq!(
        error,
        CredentialError::Decrypt {
            entry: 1,
            access_key: "first".into()
        }
    );
    let (nonce, ciphertext) = other
        .secret
        .strip_prefix(SECRET_PREFIX)
        .and_then(|rest| rest.split_once(':'))
        .expect("encrypted form");
    for printed in [error.to_string(), format!("{error:?}")] {
        assert!(
            printed.contains("does not decrypt") || printed.contains("Decrypt"),
            "{printed}"
        );
        for leaked in ["first-secret", "second-secret", nonce, ciphertext, "enc:v1"] {
            assert!(!printed.contains(leaked), "{leaked} in {printed}");
        }
    }
    assert_eq!(
        error.to_string(),
        "key entry 1 (access key first) does not decrypt with this master key"
    );

    // A ciphertext with one changed character is a decrypt failure too, and is
    // not echoed. The first ciphertext character carries six full bits, so the
    // change always stays valid base64url.
    let mut tampered = other.clone();
    let at = tampered.secret.rfind(':').expect("nonce:ciphertext") + 1;
    let first = &tampered.secret[at..=at];
    let replacement = if first == "A" { "B" } else { "A" };
    tampered.secret.replace_range(at..=at, replacement);
    let error = load_credentials(&file_with(std::slice::from_ref(&tampered)), &right)
        .expect_err("tampered");
    assert!(matches!(error, CredentialError::Decrypt { entry: 1, .. }));
    assert!(!error.to_string().contains(&tampered.secret));
}

#[test]
fn malformed_files_are_refused_without_echoing_their_content() {
    let key = master(6);

    let error = load_credentials("version = 1\n", &key).expect_err("no keys");
    assert_eq!(error, CredentialError::NoKeys);
    assert_eq!(
        error.to_string(),
        "the credentials file has no [[key]] entries"
    );
    assert!(
        CredentialsFile::parse("version = 1\n")
            .expect("an empty file parses")
            .keys
            .is_empty()
    );

    let error = CredentialsFile::parse("version = 2\n").expect_err("version");
    assert_eq!(error, CredentialError::UnsupportedVersion { found: 2 });
    assert_eq!(
        error.to_string(),
        "unsupported credentials file version 2; expected 1"
    );

    let error = CredentialsFile::parse(
        "version = 1\n[[key]]\naccess_key = \"a/b\"\nowner = \"o\"\nsecret = \"enc:v1:x:y\"\n",
    )
    .expect_err("slash");
    assert_eq!(error, CredentialError::InvalidAccessKey { entry: 1 });

    let error = load_credentials(
        "version = 1\n[[key]]\naccess_key = \"a\"\nowner = \"o\"\nsecret = \"plaintext\"\n",
        &key,
    )
    .expect_err("not encrypted");
    assert_eq!(
        error,
        CredentialError::MalformedSecret {
            entry: 1,
            access_key: "a".into()
        }
    );
    assert!(!error.to_string().contains("plaintext"));

    // A syntax error on the secret line names the line, not the text.
    let secret = encrypt_secret(&key, "a", &SecretKey::new("s"));
    let broken =
        format!("version = 1\n[[key]]\naccess_key = \"a\"\nowner = \"o\"\nsecret = \"{secret}\n");
    let error = CredentialsFile::parse(&broken).expect_err("unterminated string");
    let CredentialError::Syntax { line, .. } = &error else {
        panic!("expected a syntax error, got {error:?}");
    };
    assert_eq!(*line, Some(5));
    assert!(!error.to_string().contains(&secret[SECRET_PREFIX.len()..]));
    assert!(!format!("{error:?}").contains(&secret[SECRET_PREFIX.len()..]));

    let error = CredentialsFile::parse(
        "version = 1\n[[key]]\naccess_key = \"a\"\nowner = \"o\"\nsecret = \"x\"\nextra = 1\n",
    )
    .expect_err("unknown field");
    assert!(matches!(error, CredentialError::Syntax { .. }), "{error:?}");
}

#[test]
fn debug_output_never_shows_a_secret() {
    let key = master(8);
    let entry = Entry::encrypt(&key, "ops", "team", &SecretKey::new("raw-secret"));
    let set = load_credentials(&file_with(std::slice::from_ref(&entry)), &key).expect("loads");
    let shared = SharedCredentials::new(set.clone());
    let verifier = Verifier::new("us-east-1").with_credentials(shared.clone());
    for printed in [
        format!("{entry:?}"),
        format!("{set:?}"),
        format!("{shared:?}"),
        format!("{verifier:?}"),
        format!(
            "{:?}",
            CredentialsFile::parse(&file_with(std::slice::from_ref(&entry)))
        ),
    ] {
        assert!(printed.contains("ops"), "{printed}");
        assert!(!printed.contains("raw-secret"), "{printed}");
        assert!(!printed.contains(&entry.secret), "{printed}");
    }
}

#[test]
fn generated_secrets_are_40_random_characters() {
    let first = generate_secret();
    let second = generate_secret();
    assert_eq!(first.expose().len(), 40);
    assert!(
        first
            .expose()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    );
    assert_ne!(first, second);
}

#[test]
fn a_reload_swaps_the_whole_set_and_a_failed_one_keeps_the_previous() {
    let key = master(9);
    let first = Entry::encrypt(&key, "first", "o", &SecretKey::new("first-secret"));
    let second = Entry::encrypt(&key, "second", "o", &SecretKey::new("second-secret"));

    let shared = SharedCredentials::new(
        load_credentials(&file_with(std::slice::from_ref(&first)), &key).expect("loads"),
    );
    let verifier = Verifier::new("us-east-1").with_credentials(shared.clone());
    assert!(verify_as(&verifier, "first", "first-secret").is_ok());
    assert_eq!(
        verify_as(&verifier, "second", "second-secret"),
        Err(AuthError::UnknownAccessKey)
    );

    // Add the second key: both work, without rebuilding the verifier.
    let before = shared.current();
    assert_eq!(
        shared.reload(&file_with(&[first.clone(), second.clone()]), &key),
        Ok(2)
    );
    assert_eq!(before.len(), 1, "a snapshot taken earlier is not mutated");
    assert!(verify_as(&verifier, "first", "first-secret").is_ok());
    assert!(verify_as(&verifier, "second", "second-secret").is_ok());

    // A bad file, a wrong master key, and an empty file all keep the set.
    for (text, master_key) in [
        ("version = 1\n[[key]]\n".to_owned(), key.clone()),
        (
            file_with(std::slice::from_ref(&first)),
            MasterKey::parse(&[0; 32]).unwrap(),
        ),
        ("version = 1\n".to_owned(), key.clone()),
    ] {
        assert!(shared.reload(&text, &master_key).is_err());
        assert_eq!(verifier.key_count(), 2);
        assert!(verify_as(&verifier, "first", "first-secret").is_ok());
        assert!(verify_as(&verifier, "second", "second-secret").is_ok());
    }

    // Remove the first key: it stops authenticating.
    assert_eq!(shared.reload(&file_with(&[second]), &key), Ok(1));
    assert_eq!(
        verify_as(&verifier, "first", "first-secret"),
        Err(AuthError::UnknownAccessKey)
    );
    assert!(verify_as(&verifier, "second", "second-secret").is_ok());
}

#[test]
fn a_rotated_key_verifies_with_both_secrets_until_the_old_entry_goes() {
    let key = master(10);
    let old = Entry::encrypt(&key, "ops", "team", &SecretKey::new("old-secret"));
    let new = Entry::encrypt(&key, "ops", "team", &SecretKey::new("new-secret"));
    let shared = SharedCredentials::new(
        load_credentials(&file_with(&[old.clone(), new.clone()]), &key).expect("loads"),
    );
    let verifier = Verifier::new("us-east-1").with_credentials(shared.clone());
    assert_eq!(verifier.key_count(), 1);
    assert!(verify_as(&verifier, "ops", "old-secret").is_ok());
    assert!(verify_as(&verifier, "ops", "new-secret").is_ok());
    assert_eq!(
        verify_as(&verifier, "ops", "guess"),
        Err(AuthError::SignatureMismatch)
    );

    shared.reload(&file_with(&[new]), &key).expect("reload");
    assert_eq!(
        verify_as(&verifier, "ops", "old-secret"),
        Err(AuthError::SignatureMismatch)
    );
    assert!(verify_as(&verifier, "ops", "new-secret").is_ok());
}

#[test]
fn with_key_still_adds_or_replaces_one_key() {
    let verifier = Verifier::new("us-east-1")
        .with_key("local", SecretKey::new("one"))
        .with_key("local", SecretKey::new("two"))
        .with_key("other", SecretKey::new("three"));
    assert_eq!(verifier.key_count(), 2);
    assert_eq!(
        verify_as(&verifier, "local", "one"),
        Err(AuthError::SignatureMismatch)
    );
    assert!(verify_as(&verifier, "local", "two").is_ok());
    assert!(verify_as(&verifier, "other", "three").is_ok());
}
