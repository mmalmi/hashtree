use crate::common;

use common::{
    command_output_with_timeout, create_test_repo, skip_if_no_binary, test_relay::TestRelay,
    TestEnv, TestServer,
};
use std::process::Command;
use std::time::Duration;

#[test]
fn test_git_push_fails_when_only_local_relay_confirms_publish() {
    if skip_if_no_binary() {
        return;
    }

    let relay = TestRelay::new();
    let server = match TestServer::new() {
        Some(server) => server,
        None => {
            println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
            return;
        }
    };

    let test_env = server.writer_env(&relay.url());
    let config_path = test_env.home_dir.join(".hashtree").join("config.toml");
    let config = format!(
        r#"
[server]
enable_auth = false

[nostr]
relays = ["{}", "ws://192.0.2.1:9"]

[blossom]
read_servers = ["{}"]
write_servers = ["{}"]
"#,
        relay.url(),
        server.base_url(),
        server.base_url()
    );
    std::fs::write(&config_path, config).expect("write test config");

    let repo = create_test_repo();
    let env_vars: Vec<_> = test_env.env();

    let add_remote = Command::new("git")
        .args([
            "remote",
            "add",
            "htree",
            "htree://self/local-only-publish-guard",
        ])
        .current_dir(repo.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("add remote");
    assert!(
        add_remote.status.success(),
        "git remote add failed: {}",
        String::from_utf8_lossy(&add_remote.stderr)
    );

    let mut push = Command::new("git");
    push.args(["push", "htree", "master"])
        .current_dir(repo.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let push = command_output_with_timeout(&mut push, Duration::from_secs(50))
        .expect("git push should honor the repository publication timeout");

    let stderr = String::from_utf8_lossy(&push.stderr);
    assert!(
        !push.status.success(),
        "git push should fail when only local relays confirm publish, stderr:\n{}",
        stderr
    );
    assert!(
        stderr.contains("local relays only")
            || stderr.contains("No public relay confirmed")
            || stderr.contains("publication timed out"),
        "stderr should explain the local-only relay publish failure, stderr:\n{}",
        stderr
    );
}

#[test]
fn cache_only_writer_requires_verified_public_readback_opt_in() {
    if skip_if_no_binary() {
        return;
    }

    let relay = TestRelay::new();
    let server = TestServer::new().expect("cache-only test needs the real htree daemon");
    // The server enables public writes. This independent author can upload cache
    // entries but has no permission to retain them.
    let writer = TestEnv::new(Some(&server.base_url()), Some(&relay.url()));
    let repo = create_test_repo();
    let mut push = Command::new("git");
    push.args(["push", "htree://self/cache-only-retention", "master"])
        .current_dir(repo.path())
        .envs(writer.env());

    let result = command_output_with_timeout(&mut push, Duration::from_secs(50))
        .expect("git push must finish");
    let stderr = String::from_utf8_lossy(&result.stderr);
    let events = relay.stored_events();
    let published = events
        .iter()
        .filter(|event| matches!(event["kind"].as_u64(), Some(30064 | 30078 | 30617 | 30618)))
        .count();

    assert_eq!(
        published, 0,
        "cache-only push advertised repository state: {stderr}"
    );
    assert!(
        !result.status.success(),
        "cache-only push reported success: {stderr}"
    );
    assert!(
        stderr.contains("no Blossom write server confirmed ownership of the complete repository"),
        "expected a storage error before relay publication: {stderr}"
    );
    assert!(
        stderr.contains("does not appear to track ownership")
            && stderr.contains("blossom.write_servers"),
        "expected actionable untracked-key explanation in stderr: {stderr}"
    );

    // Opting in is a local decision. The public writer must still serve every byte.
    let configured = Command::new("git")
        .args(["config", "--local", "htree.verifyReadback", "true"])
        .current_dir(repo.path())
        .envs(writer.env())
        .status()
        .unwrap();
    assert!(configured.success());
    let result = command_output_with_timeout(&mut push, Duration::from_secs(50)).unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "public readback failed: {stderr}");
    assert!(
        stderr.contains("by readback"),
        "missing retention warning: {stderr}"
    );
    assert!(relay.stored_events().iter().any(|e| e["kind"] == 30064));
}

#[test]
fn delete_only_push_publishes_and_removes_ref_from_remote_listing() {
    if skip_if_no_binary() {
        return;
    }

    let relay = TestRelay::new();
    let server = match TestServer::new() {
        Some(server) => server,
        None => {
            println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
            return;
        }
    };

    let test_env = server.writer_env(&relay.url());
    let repo = create_test_repo();
    let env_vars: Vec<_> = test_env.env();

    let branch_out = Command::new("git")
        .args(["checkout", "-b", "tmp/batch"])
        .current_dir(repo.path())
        .output()
        .expect("create branch");
    assert!(branch_out.status.success());
    std::fs::write(repo.path().join("tmp.txt"), "temporary branch\n").unwrap();
    assert!(Command::new("git")
        .args(["add", "tmp.txt"])
        .current_dir(repo.path())
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["commit", "-m", "tmp branch commit"])
        .current_dir(repo.path())
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["checkout", "master"])
        .current_dir(repo.path())
        .status()
        .unwrap()
        .success());

    let remote_url = "htree://self/delete-only-test";
    let mut push_both = Command::new("git");
    push_both
        .args(["push", remote_url, "master", "tmp/batch"])
        .current_dir(repo.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let push_both =
        command_output_with_timeout(&mut push_both, Duration::from_secs(50)).expect("initial push");
    assert!(
        push_both.status.success(),
        "initial push failed:\n{}",
        String::from_utf8_lossy(&push_both.stderr)
    );

    // Delete-only push must actually publish a new root without tmp/batch.
    let mut delete_push = Command::new("git");
    delete_push
        .args(["push", remote_url, ":refs/heads/tmp/batch"])
        .current_dir(repo.path())
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let delete_push = command_output_with_timeout(&mut delete_push, Duration::from_secs(50))
        .expect("delete-only push");
    let delete_stderr = String::from_utf8_lossy(&delete_push.stderr);
    assert!(
        delete_push.status.success(),
        "delete-only push failed:\n{}",
        delete_stderr
    );
    assert!(
        delete_stderr.contains("Published to:"),
        "delete-only push must publish a new root, stderr:\n{}",
        delete_stderr
    );

    // Fresh environment must no longer see refs/heads/tmp/batch via git ls-remote.
    let fresh_env = TestEnv::new(Some(&server.base_url()), Some(&relay.url()));
    let fresh_url = format!("htree://{}/delete-only-test", test_env.npub);
    let mut ls_remote = Command::new("git");
    ls_remote
        .args(["ls-remote", &fresh_url])
        .envs(fresh_env.env());
    let ls_remote = command_output_with_timeout(&mut ls_remote, Duration::from_secs(50))
        .expect("fresh ls-remote");
    let ls_stdout = String::from_utf8_lossy(&ls_remote.stdout);
    assert!(
        ls_remote.status.success(),
        "ls-remote failed:\n{}",
        String::from_utf8_lossy(&ls_remote.stderr)
    );
    assert!(
        ls_stdout.contains("refs/heads/master"),
        "master ref should remain listed:\n{}",
        ls_stdout
    );
    assert!(
        !ls_stdout.contains("refs/heads/tmp/batch"),
        "deleted ref must not appear in fresh ls-remote:\n{}",
        ls_stdout
    );
}
