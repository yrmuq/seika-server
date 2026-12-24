use chrono::{Duration, Utc};
use std::net::IpAddr;
use std::path::PathBuf;

use crate::auth::{
    SecurityGuard, build_totp_uri, generate_totp_secret, hash_password, render_totp_qr_svg,
    totp_code_at, verify_password, verify_totp_at,
};
use crate::config::{RegistrationMode, StorageMode};
use crate::i18n::{Catalog, load_safe_catalog_file};
use crate::livekit::{default_screen_presets, mint_livekit_token};
use crate::routes::votes::{BinaryVoteOutcome, can_initiate_vote, evaluate_binary_vote};
use crate::storage::Storage;
use crate::webhooks::{WebhookClient, is_private_ip, sign_payload};

#[test]
fn password_hashing_and_verification() {
    let hash = hash_password("correct-horse-battery-staple").unwrap();
    assert!(verify_password("correct-horse-battery-staple", &hash));
    assert!(!verify_password("wrong-password", &hash));
}

#[test]
fn totp_generation_and_window_verification() {
    let secret = generate_totp_secret();
    let ts = 1_765_000_000u64;
    let code = format!("{:06}", totp_code_at(&secret, ts).unwrap());
    assert!(verify_totp_at(&secret, &code, ts));
    assert!(verify_totp_at(&secret, &code, ts + 29));
    assert!(!verify_totp_at(&secret, &code, ts + 90));

    let uri = build_totp_uri(&secret, "alice", "chat.example.com");
    assert!(uri.starts_with("otpauth://totp/chat.example.com:alice?secret="));
    let svg = render_totp_qr_svg(&uri).expect("qr svg");
    assert!(svg.contains("<svg"));
    assert!(svg.contains("</svg>"));
}

#[test]
fn registration_modes_parse_correctly() {
    assert_eq!(
        RegistrationMode::parse("open").unwrap(),
        RegistrationMode::Open
    );
    assert_eq!(
        RegistrationMode::parse("invite").unwrap(),
        RegistrationMode::Invite
    );
    assert_eq!(
        RegistrationMode::parse("disabled").unwrap(),
        RegistrationMode::Disabled
    );
    assert!(RegistrationMode::parse("unknown").is_err());
}

#[test]
fn communist_binary_vote_requires_strict_majority_of_all_members() {
    // 10 members: need 6 yes votes (>50%)
    assert_eq!(evaluate_binary_vote(5, 0, 10), BinaryVoteOutcome::Open);
    assert_eq!(evaluate_binary_vote(6, 0, 10), BinaryVoteOutcome::Passed);
    // 5 no votes out of 10 makes 6 yes impossible -> rejected early
    assert_eq!(evaluate_binary_vote(0, 5, 10), BinaryVoteOutcome::Rejected);
    // 3 members: need 2 yes votes
    assert_eq!(evaluate_binary_vote(1, 0, 3), BinaryVoteOutcome::Open);
    assert_eq!(evaluate_binary_vote(2, 0, 3), BinaryVoteOutcome::Passed);
    assert_eq!(evaluate_binary_vote(1, 2, 3), BinaryVoteOutcome::Rejected);
}

#[test]
fn newcomer_vote_cooldown_rules() {
    let now = Utc::now();
    assert!(can_initiate_vote(true, now, now, 24));
    assert!(!can_initiate_vote(
        false,
        now - Duration::hours(23),
        now,
        24
    ));
    assert!(can_initiate_vote(false, now - Duration::hours(24), now, 24));
}

#[test]
fn webhook_ssrf_guard_and_private_allowlist() {
    let strict = WebhookClient::new(vec![]);
    assert!(
        strict
            .validate_target_url("http://127.0.0.1:5678/webhook")
            .is_err()
    );
    assert!(
        strict
            .validate_target_url("http://192.168.1.50:5678/webhook")
            .is_err()
    );
    assert!(
        strict
            .validate_target_url("http://localhost:5678/webhook")
            .is_err()
    );
    assert!(
        strict
            .validate_target_url("https://n8n.example.com/webhook/abc")
            .is_ok()
    );

    let with_n8n = WebhookClient::new(vec!["n8n".to_string(), "192.168.1.*".to_string()]);
    assert!(
        with_n8n
            .validate_target_url("http://n8n:5678/webhook/test")
            .is_ok()
    );
    assert!(
        with_n8n
            .validate_target_url("http://192.168.1.50:5678/webhook")
            .is_ok()
    );
    assert!(
        with_n8n
            .validate_target_url("http://10.0.0.5:5678/webhook")
            .is_err()
    );

    assert!(is_private_ip("100.64.0.1".parse::<IpAddr>().unwrap()));
    assert!(!is_private_ip("1.1.1.1".parse::<IpAddr>().unwrap()));
}

#[test]
fn one_bot_token_authenticates_and_verifies_both_webhook_events() {
    use crate::routes::bots::issue_bot_token;
    use sha2::{Digest, Sha256};

    let (token, hash, prefix) = issue_bot_token();
    assert!(token.starts_with("token_"));
    assert_eq!(token.len(), 70);
    assert_eq!(prefix, token[..11]);
    assert_eq!(hash, Sha256::digest(token.as_bytes()).to_vec());
    let (replacement, new_hash, _) = issue_bot_token();
    let timestamp = "1700000000";
    for body in [
        r#"{"event":"message","content":"Привет"}"#,
        r#"{"event":"action_click"}"#,
    ] {
        let signature = sign_payload(&hash, timestamp, body);
        assert_eq!(signature, sign_payload(token.as_bytes(), timestamp, body));
        assert_ne!(signature, sign_payload(&new_hash, timestamp, body));
        assert_eq!(
            sign_payload(&new_hash, timestamp, body),
            sign_payload(replacement.as_bytes(), timestamp, body)
        );
    }
}

#[test]
fn webhook_hmac_signature_is_deterministic() {
    let sig1 = sign_payload(b"secret", "1700000000", "{\"ok\":true}");
    let sig2 = sign_payload(b"secret", "1700000000", "{\"ok\":true}");
    let sig3 = sign_payload(b"other", "1700000000", "{\"ok\":true}");
    assert_eq!(sig1, sig2);
    assert_ne!(sig1, sig3);
    assert_eq!(sig1.len(), 64);
}

#[test]
fn storage_encrypt_decrypt_roundtrip() {
    let storage = Storage::new(
        StorageMode::Local {
            root: PathBuf::from("/tmp/seika-test-unused"),
        },
        [42u8; 32],
    );
    let plain = b"high-fps screen sharing payload";
    let enc = storage.encrypt_blob(plain).unwrap();
    assert_ne!(enc.as_slice(), plain);
    let dec = storage.decrypt_blob(&enc).unwrap();
    assert_eq!(dec.as_slice(), plain);
}

#[test]
fn livekit_token_and_screen_presets() {
    let token = mint_livekit_token(
        "devkey",
        "devsecret0123456789abcdef01234567",
        "room-1",
        "u1",
        "Alice",
    )
    .unwrap();
    assert_eq!(token.split('.').count(), 3);
    let presets = default_screen_presets();
    assert_eq!(presets.len(), 4);
    assert_eq!(presets[0].id, "low");
    assert_eq!(presets[1].id, "medium");
    assert_eq!(presets[2].id, "high");
    assert_eq!(presets[3].id, "original");
}

#[test]
fn i18n_catalog_bom_and_placeholder_fallback() {
    let en = Catalog::parse(
        "\u{feff}; code = en\n; name = English\n1 = Hello {name} = Hello {name}\n2 = Save = Save\n",
    );
    let ru = Catalog::parse(
        "; code = ru\n; name = Русский\n1 = Hello {name} = Привет {wrong}\n2 = Save = Сохранить\n",
    );
    // Mismatched placeholder must fall back to English
    assert_eq!(ru.resolve(&en, 1), "Hello {name}");
    assert_eq!(ru.resolve(&en, 2), "Сохранить");
    // Traversal rejected
    assert!(load_safe_catalog_file(std::path::Path::new("languages"), "../Cargo.toml").is_none());
}

#[test]
fn security_guard_lockout_and_rate_limit() {
    let guard = SecurityGuard::new(2, 2, 60);
    assert!(guard.check_rate("ip1").is_ok());
    assert!(guard.check_rate("ip1").is_ok());
    assert!(guard.check_rate("ip1").is_err());

    assert!(guard.check_not_locked("alice").is_ok());
    guard.record_failure("alice");
    assert!(guard.check_not_locked("alice").is_ok());
    guard.record_failure("alice");
    assert!(guard.check_not_locked("alice").is_err());
    guard.clear_failures("alice");
    assert!(guard.check_not_locked("alice").is_ok());
}
