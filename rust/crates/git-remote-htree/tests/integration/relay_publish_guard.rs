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
fn cache_only_writer_cannot_advertise_git_root() {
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
}
