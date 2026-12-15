//! End-to-end tests for:
//! - Native Git SHA-256 repositories (`extensions.objectFormat = sha256`)
//! - Read-only immutable `htree://nhash1...` clone & fetch (without Nostr relays)
//! - Fetch-time loose object verification rejecting tampered remote objects

use crate::common;

use common::{skip_if_no_binary, test_relay::TestRelay, TestEnv, TestServer};
use flate2::write::ZlibEncoder;
use flate2::Compression;
use hashtree_core::{
    nhash_decode, nhash_encode_full, Cid, HashTree, HashTreeConfig, LinkType, NHashData,
};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn run_git(args: &[&str], cwd: &Path, env_vars: &[(String, String)]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .unwrap_or_else(|err| panic!("failed to run git {:?}: {}", args, err))
}

fn assert_git_success(args: &[&str], output: &Output) {
    assert!(
        output.status.success(),
        "git {:?} failed:\nstdout:\n{}\nstderr:\n{}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn extract_snapshot_url(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .find_map(|line| line.trim().strip_prefix("Snapshot: "))
        .map(|s| s.trim().to_string())
}

fn make_relayless_env(blossom_url: &str) -> TestEnv {
    let env = TestEnv::new(Some(blossom_url), Some("ws://127.0.0.1:1"));
    // Remove all relays from config.toml so nhash clones prove zero Nostr dependency.
    let config_path = env.home_dir.join(".hashtree").join("config.toml");
    let config = std::fs::read_to_string(&config_path).expect("read config.toml");
    let updated = config.replace("relays = [\"ws://127.0.0.1:1\"]", "relays = []");
    std::fs::write(&config_path, updated).expect("write relayless config.toml");
    env
}

#[test]
fn test_sha256_git_repo_push_clone_pull_and_nhash_pinning() {
    if skip_if_no_binary() {
        return;
    }

    let server = match TestServer::new() {
        Some(s) => s,
        None => {
            println!("SKIP: htree binary not found.");
            return;
        }
    };
    let relay = TestRelay::new();
    let env = server.writer_env(&relay.url());
    let env_vars: Vec<(String, String)> = env
        .env()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

    // 1. Create a native SHA-256 Git repository.
    let repo = TempDir::new().unwrap();
    let init = run_git(
        &["init", "--object-format=sha256", "-b", "main"],
        repo.path(),
        &env_vars,
    );
    assert_git_success(&["init", "--object-format=sha256", "-b", "main"], &init);
    assert_git_success(
        &["config", "user.email", "sha256@example.com"],
        &run_git(
            &["config", "user.email", "sha256@example.com"],
            repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["config", "user.name", "SHA256 Tester"],
        &run_git(
            &["config", "user.name", "SHA256 Tester"],
            repo.path(),
            &env_vars,
        ),
    );

    std::fs::write(repo.path().join("README.md"), "# SHA-256 repo\n").unwrap();
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    std::fs::write(
        repo.path().join("src/lib.rs"),
        "pub fn answer() -> u32 { 42 }\n",
    )
    .unwrap();

    assert_git_success(
        &["add", "."],
        &run_git(&["add", "."], repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "Initial SHA-256 commit"],
        &run_git(
            &["commit", "-m", "Initial SHA-256 commit"],
            repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["tag", "-a", "v1.0", "-m", "Release 1.0"],
        &run_git(
            &["tag", "-a", "v1.0", "-m", "Release 1.0"],
            repo.path(),
            &env_vars,
        ),
    );

    let commit1 = String::from_utf8(run_git(&["rev-parse", "HEAD"], repo.path(), &env_vars).stdout)
        .unwrap()
        .trim()
        .to_string();
    assert_eq!(
        commit1.len(),
        64,
        "SHA-256 commit OID should be 64 hex chars"
    );

    assert_git_success(
        &["remote", "add", "htree", "htree://self/sha256-demo"],
        &run_git(
            &["remote", "add", "htree", "htree://self/sha256-demo"],
            repo.path(),
            &env_vars,
        ),
    );
    let push1 = run_git(&["push", "htree", "main", "v1.0"], repo.path(), &env_vars);
    assert_git_success(&["push", "htree", "main", "v1.0"], &push1);

    let push1_stderr = String::from_utf8_lossy(&push1.stderr);
    let snapshot1_url = extract_snapshot_url(&push1_stderr).unwrap_or_else(|| {
        panic!("expected Snapshot: htree://nhash1... in push stderr:\n{push1_stderr}")
    });
    assert!(
        snapshot1_url.starts_with("htree://nhash1") && snapshot1_url.ends_with("/sha256-demo"),
        "unexpected snapshot URL: {snapshot1_url}"
    );

    // 2. Clone the SHA-256 repo from mutable npub URL into a fresh client env.
    let cloner_env = TestEnv::new(Some(&server.base_url()), Some(&relay.url()));
    let cloner_vars: Vec<(String, String)> = cloner_env
        .env()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let clone_parent = TempDir::new().unwrap();
    let clone_url = format!("htree://{}/sha256-demo", env.npub);
    let clone = run_git(
        &["clone", &clone_url, "cloned"],
        clone_parent.path(),
        &cloner_vars,
    );
    assert_git_success(&["clone", &clone_url, "cloned"], &clone);
    let cloned_path = clone_parent.path().join("cloned");

    let fmt = String::from_utf8(
        run_git(
            &["rev-parse", "--show-object-format"],
            &cloned_path,
            &cloner_vars,
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(
        fmt, "sha256",
        "cloned repo must inherit sha256 object format"
    );

    let cloned_head =
        String::from_utf8(run_git(&["rev-parse", "HEAD"], &cloned_path, &cloner_vars).stdout)
            .unwrap()
            .trim()
            .to_string();
    assert_eq!(cloned_head, commit1);
    assert_eq!(
        std::fs::read_to_string(cloned_path.join("src/lib.rs")).unwrap(),
        "pub fn answer() -> u32 { 42 }\n"
    );
    assert_git_success(
        &["fsck", "--full"],
        &run_git(&["fsck", "--full"], &cloned_path, &cloner_vars),
    );

    // 3. Push a second commit and pull it into the mutable clone.
    std::fs::write(
        repo.path().join("src/lib.rs"),
        "pub fn answer() -> u32 { 43 }\n",
    )
    .unwrap();
    assert_git_success(
        &["add", "."],
        &run_git(&["add", "."], repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "Second SHA-256 commit"],
        &run_git(
            &["commit", "-m", "Second SHA-256 commit"],
            repo.path(),
            &env_vars,
        ),
    );
    let commit2 = String::from_utf8(run_git(&["rev-parse", "HEAD"], repo.path(), &env_vars).stdout)
        .unwrap()
        .trim()
        .to_string();
    assert_git_success(
        &["push", "htree", "main"],
        &run_git(&["push", "htree", "main"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["pull", "origin", "main"],
        &run_git(&["pull", "origin", "main"], &cloned_path, &cloner_vars),
    );
    let pulled_head =
        String::from_utf8(run_git(&["rev-parse", "HEAD"], &cloned_path, &cloner_vars).stdout)
            .unwrap()
            .trim()
            .to_string();
    assert_eq!(pulled_head, commit2);

    // 4. Clone the pinned Snapshot 1 nhash URL with NO Nostr relays configured!
    let relayless_env = make_relayless_env(&server.base_url());
    let relayless_vars: Vec<(String, String)> = relayless_env
        .env()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let pin_parent = TempDir::new().unwrap();
    let pin_clone = run_git(
        &["clone", &snapshot1_url],
        pin_parent.path(),
        &relayless_vars,
    );
    assert_git_success(&["clone", &snapshot1_url], &pin_clone);

    let pinned_path = pin_parent.path().join("sha256-demo");
    assert!(
        pinned_path.is_dir(),
        "expected checkout directory sha256-demo"
    );
    let pinned_fmt = String::from_utf8(
        run_git(
            &["rev-parse", "--show-object-format"],
            &pinned_path,
            &relayless_vars,
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    assert_eq!(pinned_fmt, "sha256");
    let pinned_head =
        String::from_utf8(run_git(&["rev-parse", "HEAD"], &pinned_path, &relayless_vars).stdout)
            .unwrap()
            .trim()
            .to_string();
    assert_eq!(
        pinned_head, commit1,
        "immutable nhash clone must stay pinned to commit1"
    );
    assert_git_success(
        &["fsck", "--full"],
        &run_git(&["fsck", "--full"], &pinned_path, &relayless_vars),
    );

    // 5. Pushing to an immutable nhash URL must fail cleanly.
    let push_nhash = run_git(&["push", &snapshot1_url, "main"], repo.path(), &env_vars);
    assert!(
        !push_nhash.status.success(),
        "push to immutable nhash must fail"
    );
    let push_nhash_stderr = String::from_utf8_lossy(&push_nhash.stderr);
    assert!(
        push_nhash_stderr.contains("immutable nhash"),
        "expected immutable nhash error, got:\n{push_nhash_stderr}"
    );

    // 6. Pushing a SHA-1 repository into the existing SHA-256 remote must fail cleanly.
    let sha1_repo = TempDir::new().unwrap();
    assert_git_success(
        &["init", "--object-format=sha1", "-b", "main"],
        &run_git(
            &["init", "--object-format=sha1", "-b", "main"],
            sha1_repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["config", "user.email", "sha1@example.com"],
        &run_git(
            &["config", "user.email", "sha1@example.com"],
            sha1_repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["config", "user.name", "SHA1 Tester"],
        &run_git(
            &["config", "user.name", "SHA1 Tester"],
            sha1_repo.path(),
            &env_vars,
        ),
    );
    std::fs::write(sha1_repo.path().join("x.txt"), "sha1\n").unwrap();
    assert_git_success(
        &["add", "."],
        &run_git(&["add", "."], sha1_repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "sha1 commit"],
        &run_git(
            &["commit", "-m", "sha1 commit"],
            sha1_repo.path(),
            &env_vars,
        ),
    );
    let cross_push = run_git(
        &["push", "htree://self/sha256-demo", "main"],
        sha1_repo.path(),
        &env_vars,
    );
    assert!(
        !cross_push.status.success(),
        "pushing sha1 repo to existing sha256 remote must fail"
    );
}

#[test]
fn test_nhash_incremental_fetch_and_tampered_loose_object_rejection() {
    if skip_if_no_binary() {
        return;
    }

    let server = match TestServer::new() {
        Some(s) => s,
        None => {
            println!("SKIP: htree binary not found.");
            return;
        }
    };
    let relay = TestRelay::new();
    let env = server.writer_env(&relay.url());
    let env_vars: Vec<(String, String)> = env
        .env()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();

    let repo = TempDir::new().unwrap();
    assert_git_success(
        &["init", "-b", "main"],
        &run_git(&["init", "-b", "main"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["config", "user.email", "t@example.com"],
        &run_git(
            &["config", "user.email", "t@example.com"],
            repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["config", "user.name", "Tester"],
        &run_git(&["config", "user.name", "Tester"], repo.path(), &env_vars),
    );
    std::fs::write(repo.path().join("hello.txt"), "v1\n").unwrap();
    assert_git_success(
        &["add", "."],
        &run_git(&["add", "."], repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "v1"],
        &run_git(&["commit", "-m", "v1"], repo.path(), &env_vars),
    );
    let commit1 = String::from_utf8(run_git(&["rev-parse", "HEAD"], repo.path(), &env_vars).stdout)
        .unwrap()
        .trim()
        .to_string();
    let blob_oid =
        String::from_utf8(run_git(&["rev-parse", "HEAD:hello.txt"], repo.path(), &env_vars).stdout)
            .unwrap()
            .trim()
            .to_string();

    let push1 = run_git(
        &["push", "htree://self/nhash-sha1", "main"],
        repo.path(),
        &env_vars,
    );
    assert_git_success(&["push", "htree://self/nhash-sha1", "main"], &push1);
    let snap1 = extract_snapshot_url(&String::from_utf8_lossy(&push1.stderr)).expect("snapshot 1");
    let snap1_nhash = snap1
        .strip_prefix("htree://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_string();

    // Push commit 2 and grab snapshot 2.
    std::fs::write(repo.path().join("hello.txt"), "v2\n").unwrap();
    assert_git_success(
        &["add", "."],
        &run_git(&["add", "."], repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "v2"],
        &run_git(&["commit", "-m", "v2"], repo.path(), &env_vars),
    );
    let commit2 = String::from_utf8(run_git(&["rev-parse", "HEAD"], repo.path(), &env_vars).stdout)
        .unwrap()
        .trim()
        .to_string();
    let push2 = run_git(
        &["push", "htree://self/nhash-sha1", "main"],
        repo.path(),
        &env_vars,
    );
    assert_git_success(&["push", "htree://self/nhash-sha1", "main"], &push2);
    let snap2 = extract_snapshot_url(&String::from_utf8_lossy(&push2.stderr)).expect("snapshot 2");

    // Clone snapshot 1 without /name suffix and without relays, then incrementally fetch snapshot 2!
    let relayless_env = make_relayless_env(&server.base_url());
    let relayless_vars: Vec<(String, String)> = relayless_env
        .env()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    let work = TempDir::new().unwrap();
    let bare_nhash_url = format!("htree://{snap1_nhash}");
    assert_git_success(
        &["clone", &bare_nhash_url, "repo"],
        &run_git(
            &["clone", &bare_nhash_url, "repo"],
            work.path(),
            &relayless_vars,
        ),
    );
    let cloned = work.path().join("repo");
    assert_eq!(
        String::from_utf8(run_git(&["rev-parse", "HEAD"], &cloned, &relayless_vars).stdout)
            .unwrap()
            .trim(),
        commit1
    );
    assert_git_success(
        &["fetch", &snap2, "main"],
        &run_git(&["fetch", &snap2, "main"], &cloned, &relayless_vars),
    );
    assert_eq!(
        String::from_utf8(run_git(&["rev-parse", "FETCH_HEAD"], &cloned, &relayless_vars).stdout)
            .unwrap()
            .trim(),
        commit2
    );

    // Tamper with a loose blob object inside a valid hashtree snapshot (valid hashtree SHA-256,
    // mismatched Git OID) and verify `git clone` rejects it without writing it to `.git/objects/`.
    let decoded = nhash_decode(&snap1_nhash).expect("decode snap1 nhash");
    let root_cid = Cid {
        hash: decoded.hash,
        key: decoded.decrypt_key,
    };
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(b"blob 9\0tampered\n").unwrap();
    let tampered_zlib = enc.finish().unwrap();

    // Open publisher's local blob store, build tampered root, and upload the new tree blobs to the test server.
    let publisher_blobs = env.home_dir.join(".hashtree").join("data").join("blobs");
    let local_store = std::sync::Arc::new(
        git_remote_htree::git::storage::LocalStore::new(&publisher_blobs)
            .expect("open local store"),
    );
    let tree = HashTree::new(HashTreeConfig::new(local_store.clone()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let tampered_nhash = rt.block_on(async {
        let (bad_cid, bad_size) = tree.put(&tampered_zlib).await.expect("put tampered blob");
        let (prefix, suffix) = blob_oid.split_at(2);
        let bad_root = tree
            .set_entry(
                &root_cid,
                &[".git", "objects", prefix],
                suffix,
                &bad_cid,
                bad_size,
                LinkType::File,
            )
            .await
            .expect("replace loose object in hashtree");

        // Upload all newly created blobs to TestServer using the authorized writer key.
        let keys_file = std::fs::read_to_string(env.home_dir.join(".hashtree").join("keys"))
            .expect("read writer keys");
        let nsec = keys_file
            .split_whitespace()
            .next()
            .expect("writer nsec in keys file");
        let blossom_keys = nostr::Keys::parse(nsec).expect("parse writer keys");
        let blossom = hashtree_blossom::BlossomClient::new_empty(blossom_keys)
            .with_write_servers(vec![server.base_url()]);
        for hash in local_store.list().expect("list local blobs") {
            if let Ok(Some(bytes)) = local_store.get_sync(&hash) {
                blossom
                    .upload_if_missing(&bytes)
                    .await
                    .expect("upload tampered tree blob");
            }
        }
        nhash_encode_full(&NHashData {
            hash: bad_root.hash,
            decrypt_key: bad_root.key,
        })
        .expect("encode tampered nhash")
    });

    let evil_url = format!("htree://{tampered_nhash}/evil");
    let evil_clone = run_git(&["clone", &evil_url], work.path(), &relayless_vars);
    assert!(
        !evil_clone.status.success(),
        "clone of tampered loose Git object must fail"
    );
    let evil_stderr = String::from_utf8_lossy(&evil_clone.stderr);
    assert!(
        evil_stderr.contains("Refusing to write unverified Git loose object")
            || evil_stderr.contains("loose object hash mismatch"),
        "expected loose object verification error, got:\n{evil_stderr}"
    );
    assert!(
        !work
            .path()
            .join("evil/.git/objects")
            .join(&blob_oid[..2])
            .join(&blob_oid[2..])
            .exists(),
        "tampered loose object must not exist in .git/objects"
    );
}
