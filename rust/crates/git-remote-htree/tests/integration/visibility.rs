//! Visibility tests
//!
//! Tests that repos with visibility restrictions actually enforce them:
//! - Link-visible (#k=<secret>): Can only be read with the correct secret in URL
//! - Private (#private): Can only be read by the author

use crate::common;

use common::{create_test_repo, skip_if_no_binary, test_relay::TestRelay, TestServer};
use std::process::Command;
use tempfile::TempDir;

/// Generate a deterministic 32-byte secret key as hex.
fn random_secret() -> String {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let digest = Sha256::digest(n.to_be_bytes());
    hex::encode(digest)
}

/// Test link-visible (#k=<secret>) repos: valid secret succeeds (git clone + htree get),
/// missing secret fails clearly, and wrong secret fails or cannot decrypt content.
#[test]
fn test_link_visible_visibility_enforcement() {
    if skip_if_no_binary() {
        return;
    }

    let relay = TestRelay::new();
    let server = match TestServer::new() {
        Some(s) => s,
        None => {
            println!("SKIP: htree binary not found.");
            return;
        }
    };

    let test_env = server.writer_env(&relay.url());
    let env_vars: Vec<_> = test_env.env();
    let repo = create_test_repo();
    let secret = random_secret();
    let wrong_secret = random_secret();
    let remote_url = format!("htree://self/team/link-visible-test#k={}", secret);

    Command::new("git")
        .args(["remote", "add", "htree", &remote_url])
        .current_dir(repo.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to add remote");

    let push = Command::new("git")
        .args(["push", "htree", "master"])
        .current_dir(repo.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to push");
    let stderr = String::from_utf8_lossy(&push.stderr);
    assert!(
        push.status.success() || stderr.contains("-> master"),
        "Push should succeed: {stderr}"
    );

    let npub = &test_env.npub;
    let clone_url = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Published to: "))
        .unwrap();
    assert_eq!(
        clone_url,
        format!("htree://{npub}/team/link-visible-test#k={secret}/link-visible-test")
    );

    // 1. Clone with the correct secret succeeds and matches files.
    let clone_dir = TempDir::new().unwrap();
    let clone_path = clone_dir.path().join("link-visible-test");
    let clone = Command::new("git")
        .args(["clone", "--", clone_url])
        .current_dir(clone_dir.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to clone");
    assert!(
        clone.status.success(),
        "Clone with correct secret should succeed: {}",
        String::from_utf8_lossy(&clone.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("README.md")).unwrap(),
        std::fs::read_to_string(clone_path.join("README.md")).unwrap(),
        "Files should match"
    );

    // 2. Open the exact published link as a resource using `htree get`.
    let fetched = TempDir::new().unwrap();
    let output = fetched.path().join("files");
    let read = Command::new(common::find_htree_binary().expect("htree used by TestServer"))
        .arg("--data-dir")
        .arg(fetched.path().join("data"))
        .args(["get", clone_url, "--output"])
        .arg(&output)
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .unwrap();
    assert!(
        read.status.success(),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert!(output.join(".git/objects").is_dir());

    // 3. Cloning WITHOUT the secret must fail with a clear error.
    let public_clone_url = format!("htree://{npub}/team/link-visible-test");
    let no_secret_dir = TempDir::new().unwrap();
    let no_secret_path = no_secret_dir.path().join("cloned-public");
    let clone = Command::new("git")
        .args(["clone", &public_clone_url, no_secret_path.to_str().unwrap()])
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to run clone without secret");
    let clone_stderr = String::from_utf8_lossy(&clone.stderr);
    let clone_failed = !clone.status.success()
        || clone_stderr.contains("link-visible")
        || clone_stderr.contains("requires a secret")
        || !no_secret_path.join("README.md").exists();
    assert!(
        clone_failed,
        "Clone without secret should fail with clear error. Stderr: {clone_stderr}"
    );
    assert!(
        clone_stderr.contains("link-visible") || clone_stderr.contains("secret"),
        "Should display helpful error about needing secret. Stderr: {clone_stderr}"
    );

    // 4. Cloning with the WRONG secret must fail or refuse decryption.
    let wrong_clone_url = format!("htree://{npub}/team/link-visible-test#k={wrong_secret}");
    let wrong_dir = TempDir::new().unwrap();
    let wrong_path = wrong_dir.path().join("cloned-wrong");
    let clone = Command::new("git")
        .args(["clone", &wrong_clone_url, wrong_path.to_str().unwrap()])
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to run clone with wrong secret");
    let clone_stderr = String::from_utf8_lossy(&clone.stderr);
    let clone_failed_or_corrupted = !clone.status.success()
        || clone_stderr.contains("error")
        || clone_stderr.contains("fatal")
        || !wrong_path.join("README.md").exists()
        || (wrong_path.join("README.md").exists() && {
            let original = std::fs::read_to_string(repo.path().join("README.md")).unwrap();
            let cloned = std::fs::read_to_string(wrong_path.join("README.md")).unwrap_or_default();
            original != cloned
        });
    assert!(
        clone_failed_or_corrupted,
        "Clone with wrong secret should fail or produce corrupted data. Stderr: {clone_stderr}"
    );
}

/// Test private (#private) repos: author can clone with #private, public URL without #private fails.
#[test]
fn test_private_visibility_enforcement() {
    if skip_if_no_binary() {
        return;
    }

    let relay = TestRelay::new();
    let server = match TestServer::new() {
        Some(s) => s,
        None => {
            println!("SKIP: htree binary not found.");
            return;
        }
    };

    let test_env = server.writer_env(&relay.url());
    let env_vars: Vec<_> = test_env.env();
    let repo = create_test_repo();
    let remote_url = "htree://self/private-test#private";

    Command::new("git")
        .args(["remote", "add", "htree", remote_url])
        .current_dir(repo.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to add remote");

    let push = Command::new("git")
        .args(["push", "htree", "master"])
        .current_dir(repo.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to push");
    let stderr = String::from_utf8_lossy(&push.stderr);
    assert!(
        push.status.success() || stderr.contains("-> master"),
        "Push should succeed: {stderr}"
    );

    assert!(stderr.lines().any(|line| line
        == format!(
            "Published to: htree://{}/private-test#private",
            test_env.npub
        )));

    // 1. Author clone with #private succeeds.
    let clone_dir = TempDir::new().unwrap();
    let clone_path = clone_dir.path().join("cloned");
    let clone = Command::new("git")
        .args(["clone", remote_url, clone_path.to_str().unwrap()])
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to clone");
    assert!(
        clone.status.success(),
        "Clone as author should succeed: {}",
        String::from_utf8_lossy(&clone.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("README.md")).unwrap(),
        std::fs::read_to_string(clone_path.join("README.md")).unwrap(),
        "Files should match"
    );

    // 2. Public clone WITHOUT #private fails.
    let public_clone_url = format!("htree://{}/private-test", test_env.npub);
    let no_flag_dir = TempDir::new().unwrap();
    let no_flag_path = no_flag_dir.path().join("cloned-public");
    let clone = Command::new("git")
        .args(["clone", &public_clone_url, no_flag_path.to_str().unwrap()])
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to run clone without #private");
    let clone_stderr = String::from_utf8_lossy(&clone.stderr);
    let clone_failed = !clone.status.success()
        || clone_stderr.contains("private")
        || clone_stderr.contains("author")
        || !no_flag_path.join("README.md").exists();
    assert!(
        clone_failed,
        "Clone without #private should fail. Stderr: {clone_stderr}"
    );
}

/// A missing URL fragment is not permission to publish an existing restricted root.
#[test]
fn pushes_cannot_drop_restricted_visibility() {
    if skip_if_no_binary() {
        return;
    }
    let Some(server) = TestServer::new() else {
        return;
    };
    for (fragment, tag) in [
        ("private".to_owned(), "selfEncryptedKey"),
        (format!("k={}", random_secret()), "encryptedKey"),
    ] {
        let relay = TestRelay::new();
        let writer = server.writer_env(&relay.url());
        let repo = create_test_repo();
        let bare = "htree://self/restricted";
        let restricted = format!("{bare}#{fragment}");
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .envs(writer.env())
                .output()
                .unwrap()
        };
        let push = git(&["push", &restricted, "master"]);
        assert!(
            push.status.success(),
            "{}",
            String::from_utf8_lossy(&push.stderr)
        );
        let published = || {
            let mut ids = Vec::new();
            for event in relay.stored_events() {
                let kind = event["kind"].as_u64().unwrap();
                assert!(
                    !matches!(kind, 30617 | 30618),
                    "unexpected public Git metadata"
                );
                if kind == 30064 {
                    let tags = event["tags"].as_array().unwrap();
                    assert!(tags.iter().any(|t| t[0] == tag), "lost {tag}");
                    assert!(
                        !tags.iter().any(|t| t[0] == "key"),
                        "published plaintext key"
                    );
                    ids.push(event["id"].as_str().unwrap().to_owned());
                }
            }
            ids.sort();
            ids
        };
        let before = published();
        assert_eq!(before.len(), 1);
        assert!(git(&["commit", "--allow-empty", "-m", "private update"])
            .status
            .success());
        for option in ["--no-force", "--force"] {
            let attempt = git(&["push", option, bare, "master"]);
            let stderr = String::from_utf8_lossy(&attempt.stderr);
            assert_eq!(published(), before, "changed restricted root with {option}");
            assert!(
                !attempt.status.success() && stderr.contains("refusing to push"),
                "{stderr}"
            );
        }
        // force_upload skips the initial ref advertisement. The independent
        // check at push time must still reject the missing fragment.
        let config = writer.home_dir.join(".hashtree/config.toml");
        let original = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            original.replace("[blossom]", "[blossom]\nforce_upload = true"),
        )
        .unwrap();
        let forced = git(&["push", "--force", bare, "master"]);
        assert!(!forced.status.success());
        assert!(String::from_utf8_lossy(&forced.stderr).contains("refusing to push"));
        assert_eq!(published(), before);
        std::fs::write(config, original).unwrap();
        let push = git(&["push", &restricted, "master"]);
        assert!(
            push.status.success(),
            "{}",
            String::from_utf8_lossy(&push.stderr)
        );
        assert_ne!(
            published(),
            before,
            "matching URL must still update the root"
        );
    }
}
