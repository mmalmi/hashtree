//! Integration tests for NIP-34 (`kind: 30617`) announcement preservation, deduplication,
//! NIP-65 discovery, and GRASP/`ngit` coexistence.

use crate::common;

use common::{
    create_test_repo, skip_if_no_binary,
    test_relay::{TestRelay, TestRelayOptions},
    TestServer,
};
use git_remote_htree::nostr_client::{nip34, KIND_HASHTREE_ROOT, KIND_REPO_ANNOUNCEMENT};
use nostr_sdk::prelude::{
    Event, EventBuilder, Keys, Kind, SecretKey, Tag, TagKind, Timestamp, ToBech32,
};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Output};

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

fn event_has_tag(event: &Value, expected: &[&str]) -> bool {
    event
        .get("tags")
        .and_then(|tags| tags.as_array())
        .is_some_and(|tags| {
            tags.iter().any(|tag| {
                let Some(parts) = tag.as_array() else {
                    return false;
                };
                if parts.len() < expected.len() {
                    return false;
                }
                expected.iter().enumerate().all(|(index, value)| {
                    parts
                        .get(index)
                        .and_then(|part| part.as_str())
                        .is_some_and(|part| part == *value)
                })
            })
        })
}

fn events_of_kind_and_d(relay: &TestRelay, kind: u64, d_tag: &str) -> Vec<Value> {
    let mut events: Vec<Value> = relay
        .stored_events()
        .into_iter()
        .filter(|event| event.get("kind").and_then(|v| v.as_u64()) == Some(kind))
        .filter(|event| event_has_tag(event, &["d", d_tag]))
        .collect();
    events.sort_by_key(|event| {
        (
            event
                .get("created_at")
                .and_then(|v| v.as_u64())
                .unwrap_or_default(),
            event
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        )
    });
    events
}

fn publish_signed_event(relay_url: &str, event: &Event) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    rt.block_on(async {
        nip34::publish_event_to_relays(&[relay_url.to_string()], event)
            .await
            .expect("publish test event to relay");
    });
}

fn keys_from_nsec(nsec: &str) -> Keys {
    Keys::new(SecretKey::parse(nsec).expect("parse nsec"))
}

fn build_grasp_announcement(
    keys: &Keys,
    repo_name: &str,
    grasp_relay_url: &str,
    extra_relay_url: Option<&str>,
) -> Event {
    let npub = keys.public_key().to_bech32().expect("npub");
    let mut relays = vec![grasp_relay_url.to_string()];
    if let Some(extra) = extra_relay_url {
        relays.push(extra.to_string());
    }
    let tags = vec![
        Tag::custom(TagKind::custom("d"), vec![repo_name.to_string()]),
        Tag::custom(TagKind::custom("name"), vec!["My GRASP Repo".to_string()]),
        Tag::custom(
            TagKind::custom("description"),
            vec!["Maintained with ngit and GRASP".to_string()],
        ),
        Tag::custom(
            TagKind::custom("clone"),
            vec![
                format!("https://relay.ngit.dev/{npub}/{repo_name}.git"),
                format!("https://github.com/example/{repo_name}.git"),
            ],
        ),
        Tag::custom(TagKind::custom("relays"), relays),
        Tag::custom(
            TagKind::custom("web"),
            vec![format!("https://gitworkshop.dev/{npub}/{repo_name}")],
        ),
        Tag::custom(
            TagKind::custom("r"),
            vec![
                "1111111111111111111111111111111111111111".to_string(),
                "euc".to_string(),
            ],
        ),
        Tag::custom(
            TagKind::custom("u"),
            vec![
                "30617:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:upstream"
                    .to_string(),
            ],
        ),
        Tag::custom(TagKind::custom("t"), vec!["grasp".to_string()]),
    ];
    EventBuilder::new(Kind::Custom(KIND_REPO_ANNOUNCEMENT), "GRASP custom content")
        .tags(tags)
        .custom_created_at(Timestamp::from_secs(1_700_000_000))
        .sign_with_keys(keys)
        .expect("sign GRASP announcement")
}

#[test]
fn test_second_push_skips_unchanged_30617_and_updates_on_metadata_change() {
    if skip_if_no_binary() {
        return;
    }
    let relay = TestRelay::new();
    let Some(server) = TestServer::new() else {
        println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
        return;
    };
    let test_env = server.writer_env(&relay.url());
    let env_vars = test_env.env();
    let repo = create_test_repo();
    let repo_name = "idempotent-30617";

    assert_git_success(
        &["remote", "add", "htree", "htree://self/<repo>"],
        &run_git(
            &[
                "remote",
                "add",
                "htree",
                &format!("htree://self/{repo_name}"),
            ],
            repo.path(),
            &env_vars,
        ),
    );

    assert_git_success(
        &["push", "htree", "master"],
        &run_git(&["push", "htree", "master"], repo.path(), &env_vars),
    );
    let announcements_after_first =
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name);
    assert_eq!(announcements_after_first.len(), 1);
    let first_id = announcements_after_first[0]["id"]
        .as_str()
        .expect("first id")
        .to_string();

    // Code-only commit should publish a new kind:30064 root without republishing kind:30617.
    std::fs::write(repo.path().join("code.txt"), "hello\n").expect("write code.txt");
    assert_git_success(
        &["add", "code.txt"],
        &run_git(&["add", "code.txt"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "code change"],
        &run_git(&["commit", "-m", "code change"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["push", "htree", "master"],
        &run_git(&["push", "htree", "master"], repo.path(), &env_vars),
    );

    let roots = events_of_kind_and_d(&relay, KIND_HASHTREE_ROOT as u64, repo_name);
    assert_eq!(
        roots.len(),
        2,
        "second push should still publish kind:30064"
    );
    let announcements_after_second =
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name);
    assert_eq!(
        announcements_after_second.len(),
        1,
        "code-only second push should not emit a redundant kind:30617"
    );
    assert_eq!(
        announcements_after_second[0]["id"].as_str(),
        Some(first_id.as_str())
    );

    // Explicit metadata edit should publish an updated kind:30617.
    std::fs::create_dir_all(repo.path().join(".hashtree")).expect("mkdir .hashtree");
    std::fs::write(
        repo.path().join(".hashtree/project.toml"),
        "[project]\nabout = \"Updated project description\"\n",
    )
    .expect("write project.toml");
    assert_git_success(
        &["add", ".hashtree/project.toml"],
        &run_git(&["add", ".hashtree/project.toml"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "update metadata"],
        &run_git(&["commit", "-m", "update metadata"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["push", "htree", "master"],
        &run_git(&["push", "htree", "master"], repo.path(), &env_vars),
    );

    let announcements_after_meta =
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name);
    assert_eq!(announcements_after_meta.len(), 2);
    let latest = announcements_after_meta.last().expect("latest 30617");
    assert!(event_has_tag(
        latest,
        &["description", "Updated project description"]
    ));
}

#[test]
fn test_push_does_not_clobber_existing_grasp_30617_announcement() {
    if skip_if_no_binary() {
        return;
    }
    let relay = TestRelay::new();
    let Some(server) = TestServer::new() else {
        println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
        return;
    };
    let test_env = server.writer_env(&relay.url());
    let env_vars = test_env.env();
    let keys = keys_from_nsec(&test_env.nsec);
    let repo = create_test_repo();
    let repo_name = "grasp-coexist";

    let grasp_event =
        build_grasp_announcement(&keys, repo_name, "wss://relay.ngit.dev", Some(&relay.url()));
    publish_signed_event(&relay.url(), &grasp_event);

    assert_git_success(
        &["push", "htree://self/<repo>", "master"],
        &run_git(
            &["push", &format!("htree://self/{repo_name}"), "master"],
            repo.path(),
            &env_vars,
        ),
    );

    let roots = events_of_kind_and_d(&relay, KIND_HASHTREE_ROOT as u64, repo_name);
    assert_eq!(roots.len(), 1, "htree root should still be published");

    let announcements = events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name);
    assert_eq!(
        announcements.len(),
        1,
        "htree push must not overwrite an existing GRASP kind:30617 announcement"
    );
    assert_eq!(
        announcements[0]["id"].as_str(),
        Some(grasp_event.id.to_hex().as_str())
    );
}

#[test]
fn test_push_discovers_grasp_30617_via_nip65_relay_list_and_does_not_clobber() {
    if skip_if_no_binary() {
        return;
    }
    let htree_relay = TestRelay::new();
    let grasp_relay = TestRelay::new();
    let Some(server) = TestServer::new() else {
        println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
        return;
    };
    let test_env = server.writer_env(&htree_relay.url());
    let env_vars = test_env.env();
    let keys = keys_from_nsec(&test_env.nsec);
    let repo = create_test_repo();
    let repo_name = "grasp-nip65-repo";

    // Author's NIP-65 relay list on htree_relay points to grasp_relay, where the GRASP 30617 lives.
    let nip65 = EventBuilder::new(Kind::Custom(10002), "")
        .tags(vec![Tag::custom(
            TagKind::custom("r"),
            vec![grasp_relay.url(), "write".to_string()],
        )])
        .sign_with_keys(&keys)
        .expect("sign nip65");
    publish_signed_event(&htree_relay.url(), &nip65);

    let grasp_event = build_grasp_announcement(&keys, repo_name, &grasp_relay.url(), None);
    publish_signed_event(&grasp_relay.url(), &grasp_event);

    assert_git_success(
        &["push", "htree://self/<repo>", "master"],
        &run_git(
            &["push", &format!("htree://self/{repo_name}"), "master"],
            repo.path(),
            &env_vars,
        ),
    );

    assert_eq!(
        events_of_kind_and_d(&htree_relay, KIND_HASHTREE_ROOT as u64, repo_name).len(),
        1,
        "htree root should be published to htree_relay"
    );
    assert!(
        events_of_kind_and_d(&htree_relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name).is_empty(),
        "htree must not mint a conflicting kind:30617 on htree_relay when NIP-65 holds a GRASP 30617"
    );
    let grasp_announcements =
        events_of_kind_and_d(&grasp_relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name);
    assert_eq!(grasp_announcements.len(), 1);
    assert_eq!(
        grasp_announcements[0]["id"].as_str(),
        Some(grasp_event.id.to_hex().as_str())
    );
}

#[test]
fn test_push_with_htree_announce_true_merges_grasp_30617_non_destructively() {
    if skip_if_no_binary() {
        return;
    }
    let htree_relay = TestRelay::new();
    let grasp_relay = TestRelay::new();
    let Some(server) = TestServer::new() else {
        println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
        return;
    };
    let test_env = server.writer_env(&htree_relay.url());
    let env_vars = test_env.env();
    let keys = keys_from_nsec(&test_env.nsec);
    let npub = keys.public_key().to_bech32().expect("npub");
    let repo = create_test_repo();
    let repo_name = "grasp-merge-optin";

    let grasp_event = build_grasp_announcement(
        &keys,
        repo_name,
        &grasp_relay.url(),
        Some(&htree_relay.url()),
    );
    publish_signed_event(&htree_relay.url(), &grasp_event);
    publish_signed_event(&grasp_relay.url(), &grasp_event);

    assert_git_success(
        &["config", "htree.announce", "true"],
        &run_git(
            &["config", "htree.announce", "true"],
            repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["push", "htree://self/<repo>", "master"],
        &run_git(
            &["push", &format!("htree://self/{repo_name}"), "master"],
            repo.path(),
            &env_vars,
        ),
    );

    let expected_htree_clone = format!("htree://{npub}/{repo_name}");
    let expected_grasp_clone = format!("https://relay.ngit.dev/{npub}/{repo_name}.git");
    let expected_github_clone = format!("https://github.com/example/{repo_name}.git");

    for (label, relay) in [("htree_relay", &htree_relay), ("grasp_relay", &grasp_relay)] {
        let announcements = events_of_kind_and_d(relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name);
        assert_eq!(
            announcements.len(),
            2,
            "{label} should receive the merged kind:30617 announcement"
        );
        let merged = announcements.last().expect("merged 30617");
        assert!(event_has_tag(merged, &["name", "My GRASP Repo"]));
        assert!(event_has_tag(
            merged,
            &["description", "Maintained with ngit and GRASP"]
        ));
        assert!(event_has_tag(
            merged,
            &[
                "clone",
                &expected_grasp_clone,
                &expected_github_clone,
                &expected_htree_clone,
            ]
        ));
        assert!(event_has_tag(
            merged,
            &["relays", &grasp_relay.url(), &htree_relay.url()]
        ));
        assert!(event_has_tag(
            merged,
            &["web", &format!("https://git.iris.to/#/{npub}/{repo_name}")]
        ));
        assert!(event_has_tag(
            merged,
            &[
                "web",
                &format!("https://gitworkshop.dev/{npub}/{repo_name}")
            ]
        ));
        assert!(event_has_tag(
            merged,
            &["r", "1111111111111111111111111111111111111111", "euc"]
        ));
        assert!(event_has_tag(
            merged,
            &[
                "u",
                "30617:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:upstream"
            ]
        ));
        assert_eq!(merged["content"].as_str(), Some("GRASP custom content"));
    }

    // Subsequent code-only push with htree.announce=true should be a no-op for kind:30617.
    std::fs::write(repo.path().join("second.txt"), "v2\n").expect("write second.txt");
    assert_git_success(
        &["add", "second.txt"],
        &run_git(&["add", "second.txt"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "second commit"],
        &run_git(&["commit", "-m", "second commit"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["push", "htree://self/<repo>", "master"],
        &run_git(
            &["push", &format!("htree://self/{repo_name}"), "master"],
            repo.path(),
            &env_vars,
        ),
    );
    assert_eq!(
        events_of_kind_and_d(&htree_relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name).len(),
        2,
        "already-merged announcement should not be republished on code-only push"
    );
}

#[test]
fn test_push_respects_nostr_remote_and_htree_announce_false() {
    if skip_if_no_binary() {
        return;
    }
    let relay = TestRelay::new();
    let Some(server) = TestServer::new() else {
        println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
        return;
    };
    let test_env = server.writer_env(&relay.url());
    let env_vars = test_env.env();

    // 1. Repo with a matching self nostr:// remote skips kind:30617 automatically.
    let grasp_repo = create_test_repo();
    let grasp_name = "self-nostr-remote";
    assert_git_success(
        &["remote", "add", "origin", "nostr://<self>/<repo>"],
        &run_git(
            &[
                "remote",
                "add",
                "origin",
                &format!("nostr://{}/relay.ngit.dev/{grasp_name}", test_env.npub),
            ],
            grasp_repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["push", "htree://self/<repo>", "master"],
        &run_git(
            &["push", &format!("htree://self/{grasp_name}"), "master"],
            grasp_repo.path(),
            &env_vars,
        ),
    );
    assert_eq!(
        events_of_kind_and_d(&relay, KIND_HASHTREE_ROOT as u64, grasp_name).len(),
        1
    );
    assert!(
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, grasp_name).is_empty(),
        "repo with matching self nostr:// remote should not publish kind:30617"
    );

    // 2. Explicit git config htree.announce false skips kind:30617.
    let disabled_repo = create_test_repo();
    let disabled_name = "announce-disabled";
    assert_git_success(
        &["config", "htree.announce", "false"],
        &run_git(
            &["config", "htree.announce", "false"],
            disabled_repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["push", "htree://self/<repo>", "master"],
        &run_git(
            &["push", &format!("htree://self/{disabled_name}"), "master"],
            disabled_repo.path(),
            &env_vars,
        ),
    );
    assert_eq!(
        events_of_kind_and_d(&relay, KIND_HASHTREE_ROOT as u64, disabled_name).len(),
        1
    );
    assert!(
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, disabled_name).is_empty(),
        "htree.announce=false should skip kind:30617"
    );

    // 3. A foreign upstream nostr:// remote does not suppress self's own kind:30617 announcement.
    let fork_repo = create_test_repo();
    let fork_name = "fork-of-foreign-nostr";
    let foreign_npub = Keys::generate()
        .public_key()
        .to_bech32()
        .expect("foreign npub");
    assert_git_success(
        &["remote", "add", "upstream", "nostr://<other>/<repo>"],
        &run_git(
            &[
                "remote",
                "add",
                "upstream",
                &format!("nostr://{foreign_npub}/{fork_name}"),
            ],
            fork_repo.path(),
            &env_vars,
        ),
    );
    assert_git_success(
        &["push", "htree://self/<repo>", "master"],
        &run_git(
            &["push", &format!("htree://self/{fork_name}"), "master"],
            fork_repo.path(),
            &env_vars,
        ),
    );
    assert_eq!(
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, fork_name).len(),
        1,
        "foreign upstream nostr:// remote should not suppress self's kind:30617"
    );
}

#[test]
fn test_push_skips_30617_when_existing_announcement_lookup_times_out() {
    if skip_if_no_binary() {
        return;
    }
    let relay = TestRelay::with_options(TestRelayOptions {
        ignore_req_kinds: vec![KIND_REPO_ANNOUNCEMENT as u64],
        ..Default::default()
    });
    let Some(server) = TestServer::new() else {
        println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
        return;
    };
    let test_env = server.writer_env(&relay.url());
    let env_vars = test_env.env();
    let repo = create_test_repo();
    let repo_name = "timeout-no-blind-30617";

    assert_git_success(
        &["push", "htree://self/<repo>", "master"],
        &run_git(
            &["push", &format!("htree://self/{repo_name}"), "master"],
            repo.path(),
            &env_vars,
        ),
    );

    assert_eq!(
        events_of_kind_and_d(&relay, KIND_HASHTREE_ROOT as u64, repo_name).len(),
        1,
        "kind:30064 root push should still succeed when kind:30617 lookup times out"
    );
    assert!(
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name).is_empty(),
        "must not publish a blind kind:30617 when lookup did not complete on any relay"
    );
}

#[test]
fn test_ngit_single_push_updates_mirror_and_htree_without_clobbering_30617() {
    if skip_if_no_binary() {
        return;
    }
    let ngit_available = Command::new("ngit")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    if !ngit_available {
        println!("SKIP: ngit binary not found on PATH.");
        return;
    }

    let relay = TestRelay::new();
    let Some(server) = TestServer::new() else {
        println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
        return;
    };
    let test_env = server.writer_env(&relay.url());
    let repo = create_test_repo();
    let mirror_dir = tempfile::TempDir::new().expect("mirror dir");
    let mirror_path = mirror_dir.path().join("mirror.git");
    let ngit_cache_dir = tempfile::TempDir::new().expect("ngit cache dir");
    let repo_name = "ngit-htree-interop";
    let htree_clone_url = format!("htree://{}/{repo_name}", test_env.npub);

    let mut env_vars = test_env.env();
    // Point all ngit relay sets at the local TestRelay so the test has zero external network deps.
    for key in [
        "NGIT_RELAY_DEFAULT_SET",
        "NGIT_RELAY_ANNOUNCEMENT_INDEXER_SET",
        "NGIT_RELAY_BLASTER_SET",
        "NGIT_RELAY_SIGNER_FALLBACK_SET",
    ] {
        env_vars.push((key.to_string(), relay.url()));
    }
    env_vars.push((
        "NGIT_CACHE_DIR".to_string(),
        ngit_cache_dir.path().to_string_lossy().to_string(),
    ));
    env_vars.push(("NGIT_SECRET_STORAGE".to_string(), "file".to_string()));
    env_vars.push(("NGIT_RELAY_TIMEOUT_SECS".to_string(), "5".to_string()));
    env_vars.push((
        "NGIT_RELAY_CONNECT_TIMEOUT_SECS".to_string(),
        "3".to_string(),
    ));

    // Initialize a bare local Git mirror (simulating GitHub / external Git server).
    assert_git_success(
        &["init", "--bare"],
        &run_git(
            &["init", "--bare", mirror_path.to_str().unwrap()],
            mirror_dir.path(),
            &env_vars,
        ),
    );
    let mirror_url = format!("file://{}", mirror_path.display());

    // Configure global git protocol allowlist if needed and disable ngit skill reminders.
    assert_git_success(
        &["config", "nostr.skill-reminders", "false"],
        &run_git(
            &["config", "nostr.skill-reminders", "false"],
            repo.path(),
            &env_vars,
        ),
    );

    let run_ngit = |args: &[&str]| -> Output {
        Command::new("ngit")
            .args(args)
            .current_dir(repo.path())
            .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
            .unwrap_or_else(|err| panic!("failed to run ngit {:?}: {}", args, err))
    };

    // 1. Initialize repo announcement via ngit pointing at our local relay and mirror.
    let init_out = run_ngit(&[
        "--nsec",
        &test_env.nsec,
        "--repo-relay-only",
        "init",
        "--name",
        "Ngit Htree Interop",
        "--identifier",
        repo_name,
        "--description",
        "Dual hosted via ngit and htree",
        "--grasp-server",
        "",
        "--additional-relay",
        &relay.url(),
        "--additional-clone",
        &mirror_url,
        "--defaults",
        "--json",
    ]);
    assert!(
        init_out.status.success(),
        "ngit init failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );

    // 2. Add htree:// as an additional clone target in ngit's kind:30617 announcement.
    let edit_out = run_ngit(&[
        "--nsec",
        &test_env.nsec,
        "--repo-relay-only",
        "repo",
        "edit",
        "--add-additional-clone",
        &htree_clone_url,
        "--json",
    ]);
    assert!(
        edit_out.status.success(),
        "ngit repo edit failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&edit_out.stdout),
        String::from_utf8_lossy(&edit_out.stderr)
    );

    let announcements_before_push =
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name);
    assert!(
        !announcements_before_push.is_empty(),
        "ngit should have published a kind:30617 announcement"
    );
    let ngit_30617_id = announcements_before_push.last().expect("latest 30617")["id"]
        .as_str()
        .expect("30617 id")
        .to_string();

    // 3. Verify unannounced repo names still fail `git ls-remote`, while the announced
    // (never-pushed) htree:// target succeeds with empty refs so ngit can bootstrap it directly.
    let typo_ls = run_git(
        &[
            "ls-remote",
            &format!("htree://{}/never-announced-typo", test_env.npub),
        ],
        mirror_dir.path(),
        &env_vars,
    );
    assert!(
        !typo_ls.status.success(),
        "unannounced repo name must still fail git ls-remote"
    );
    assert!(
        String::from_utf8_lossy(&typo_ls.stderr).contains("No repository root observed"),
        "expected No repository root observed on typo, got:\n{}",
        String::from_utf8_lossy(&typo_ls.stderr)
    );

    // Pass nsec via git config nostr.nsec so git-remote-nostr signs 30618 non-interactively.
    assert_git_success(
        &["config", "nostr.nsec", "<nsec>"],
        &run_git(
            &["config", "nostr.nsec", &test_env.nsec],
            repo.path(),
            &env_vars,
        ),
    );

    // Bootstrap the brand-new, never-pushed htree:// target directly via `ngit sync` (zero manual seed push!).
    let sync_out = run_ngit(&[
        "--nsec",
        &test_env.nsec,
        "--repo-relay-only",
        "sync",
        "--json",
    ]);
    assert!(
        sync_out.status.success(),
        "ngit sync failed to bootstrap brand-new htree:// target:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&sync_out.stdout),
        String::from_utf8_lossy(&sync_out.stderr)
    );
    assert_eq!(
        events_of_kind_and_d(&relay, KIND_HASHTREE_ROOT as u64, repo_name).len(),
        1,
        "ngit sync should bootstrap kind:30064 on a brand-new htree:// target without manual seeding"
    );
    assert_eq!(
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name).len(),
        announcements_before_push.len(),
        "ngit sync invoking git-remote-htree must not clobber ngit's kind:30617"
    );

    // Make a new commit and push ONCE via ngit's nostr:// remote — should update BOTH
    // the bare Git mirror AND htree://, publish kind:30618 + kind:30064, and preserve 30617.
    std::fs::write(repo.path().join("via-ngit.txt"), "pushed via ngit\n").expect("write file");
    assert_git_success(
        &["add", "via-ngit.txt"],
        &run_git(&["add", "via-ngit.txt"], repo.path(), &env_vars),
    );
    assert_git_success(
        &["commit", "-m", "commit pushed via ngit"],
        &run_git(
            &["commit", "-m", "commit pushed via ngit"],
            repo.path(),
            &env_vars,
        ),
    );

    let push_out = run_git(&["push", "origin", "master"], repo.path(), &env_vars);
    assert!(
        push_out.status.success(),
        "git push to ngit nostr:// remote failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&push_out.stdout),
        String::from_utf8_lossy(&push_out.stderr)
    );

    // Verify all targets updated in one push:
    // (a) kind:30618 state published by ngit
    let states = events_of_kind_and_d(&relay, 30618, repo_name);
    assert!(
        !states.is_empty(),
        "ngit should have published a kind:30618 state event"
    );
    // (b) kind:30064 hashtree root published by git-remote-htree (ngit sync bootstrap + ngit push)
    let roots = events_of_kind_and_d(&relay, KIND_HASHTREE_ROOT as u64, repo_name);
    assert_eq!(
        roots.len(),
        2,
        "git-remote-htree should have published updated kind:30064 when invoked by ngit"
    );
    // (c) bare Git mirror received master
    let mirror_head = run_git(&["rev-parse", "refs/heads/master"], &mirror_path, &env_vars);
    assert_git_success(&["rev-parse", "refs/heads/master"], &mirror_head);
    let local_head = run_git(&["rev-parse", "HEAD"], repo.path(), &env_vars);
    assert_eq!(
        String::from_utf8_lossy(&mirror_head.stdout).trim(),
        String::from_utf8_lossy(&local_head.stdout).trim(),
        "bare Git mirror should match pushed HEAD"
    );
    // (d) ngit's kind:30617 announcement was NOT clobbered by git-remote-htree!
    let announcements_after_push =
        events_of_kind_and_d(&relay, KIND_REPO_ANNOUNCEMENT as u64, repo_name);
    assert_eq!(
        announcements_after_push.len(),
        announcements_before_push.len(),
        "git-remote-htree must not emit a replacement kind:30617 when invoked by ngit"
    );
    assert_eq!(
        announcements_after_push.last().unwrap()["id"].as_str(),
        Some(ngit_30617_id.as_str())
    );

    // (e) Fresh clone from htree://npub.../repo works and matches pushed HEAD!
    let clone_dir = tempfile::TempDir::new().expect("clone dir");
    let clone_path = clone_dir.path().join("cloned");
    let clone_out = Command::new("git")
        .args(["clone", &htree_clone_url, clone_path.to_str().unwrap()])
        .envs(env_vars.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("git clone htree://");
    assert_git_success(&["clone", &htree_clone_url], &clone_out);
    let cloned_head = run_git(&["rev-parse", "HEAD"], &clone_path, &env_vars);
    assert_eq!(
        String::from_utf8_lossy(&cloned_head.stdout).trim(),
        String::from_utf8_lossy(&local_head.stdout).trim(),
        "cloned htree repo should match HEAD pushed via ngit"
    );
}
