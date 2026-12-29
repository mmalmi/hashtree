//! Multi-branch and concurrent PR push regression tests.
//!
//! Verifies that:
//! 1. Concurrent pushes of multiple PR branches (both on the same host sharing
//!    storage and across isolated environments simulating separate machines)
//!    preserve every branch without overwriting each other.
//! 2. Multi-ref pushes where one branch is rejected (non-fast-forward) and
//!    another succeeds preserve the rejected branch on the remote instead of
//!    deleting it.
//! 3. Pushing a PR branch from a checkout that does not have the latest remote
//!    `HEAD` commit locally keeps `HEAD`, its working tree, and its objects.

use crate::common;

use common::{
    command_output_with_timeout, create_test_repo, skip_if_no_binary, test_relay::TestRelay,
    TestEnv, TestServer,
};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::time::Duration;
use tempfile::TempDir;

fn git_ok(dir: &Path, env: &[(String, String)], args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let output = command_output_with_timeout(&mut cmd, Duration::from_secs(60))
        .unwrap_or_else(|err| panic!("git {args:?} timed out: {err}"));
    assert!(
        output.status.success(),
        "git {:?} failed:\nstdout:\n{}\nstderr:\n{}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn configure_git_user(dir: &Path, env: &[(String, String)]) {
    git_ok(dir, env, &["config", "user.email", "test@example.com"]);
    git_ok(dir, env, &["config", "user.name", "Test User"]);
}

fn ls_remote_refs(dir: &Path, env: &[(String, String)], url: &str) -> HashMap<String, String> {
    let stdout = git_ok(dir, env, &["ls-remote", "--symref", url]);
    let mut refs = HashMap::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("ref: ") {
            if let Some((target, name)) = rest.split_once('\t') {
                refs.insert(name.to_string(), format!("ref: {target}"));
            }
        } else if let Some((sha, name)) = line.split_once('\t') {
            if name == "HEAD" && refs.contains_key("HEAD") {
                continue;
            }
            refs.insert(name.to_string(), sha.to_string());
        }
    }
    refs
}

#[test]
fn test_concurrent_pushes_preserve_all_pr_branches() {
    if skip_if_no_binary() {
        return;
    }

    let relay = TestRelay::new();
    let server = match TestServer::new() {
        Some(s) => s,
        None => {
            println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
            return;
        }
    };

    let shared_env = server.writer_env(&relay.url());
    let shared_vars = shared_env.env();
    let repo_name = "concurrent-pr-pushes";
    let push_url = format!("htree://self/{repo_name}");
    let clone_url = format!("htree://{}/{repo_name}", shared_env.npub);

    let seed_repo = create_test_repo();
    git_ok(
        seed_repo.path(),
        &shared_vars,
        &["push", &push_url, "master"],
    );
    let master_sha = git_ok(seed_repo.path(), &shared_vars, &["rev-parse", "master"]);

    // Part A: 4 parallel pushes sharing the same HOME / HTREE_DATA_DIR (same host).
    let mut expected_branches: HashMap<String, String> = HashMap::new();
    expected_branches.insert("refs/heads/master".to_string(), master_sha.clone());

    let mut local_workdirs = Vec::new();
    for idx in 1..=4 {
        let dir = TempDir::new().expect("temp clone dir");
        git_ok(
            dir.path(),
            &shared_vars,
            &["clone", seed_repo.path().to_str().unwrap(), "."],
        );
        configure_git_user(dir.path(), &shared_vars);
        let branch = format!("pr-local-{idx}");
        git_ok(dir.path(), &shared_vars, &["checkout", "-q", "-b", &branch]);
        let filename = format!("pr-local-{idx}.txt");
        std::fs::write(dir.path().join(&filename), format!("local pr {idx}\n")).unwrap();
        git_ok(dir.path(), &shared_vars, &["add", &filename]);
        git_ok(dir.path(), &shared_vars, &["commit", "-q", "-m", &branch]);
        let tip = git_ok(dir.path(), &shared_vars, &["rev-parse", "HEAD"]);
        expected_branches.insert(format!("refs/heads/{branch}"), tip);
        local_workdirs.push((dir, branch));
    }

    let barrier = Arc::new(Barrier::new(local_workdirs.len()));
    let handles: Vec<_> = local_workdirs
        .into_iter()
        .map(|(dir, branch)| {
            let barrier = Arc::clone(&barrier);
            let env = shared_vars.clone();
            let url = push_url.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut cmd = Command::new("git");
                cmd.args(["push", &url, &format!("{branch}:refs/heads/{branch}")])
                    .current_dir(dir.path())
                    .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
                let out = command_output_with_timeout(&mut cmd, Duration::from_secs(90))
                    .expect("parallel shared-env git push");
                (branch, out, dir)
            })
        })
        .collect();

    for handle in handles {
        let (branch, out, _dir) = handle.join().expect("join shared-env push thread");
        assert!(
            out.status.success(),
            "parallel shared-env push for {branch} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Part B: 3 parallel pushes from completely isolated TestEnvs (separate hosts),
    // exercising relay CAS detection + automatic reload & merge retry.
    let mut remote_workdirs = Vec::new();
    for idx in 1..=3 {
        let env = TestEnv::with_nsec(
            Some(&server.base_url()),
            Some(&relay.url()),
            &shared_env.nsec,
        );
        let vars = env.env();
        let dir = TempDir::new().expect("temp isolated clone dir");
        git_ok(
            dir.path(),
            &vars,
            &["clone", seed_repo.path().to_str().unwrap(), "."],
        );
        configure_git_user(dir.path(), &vars);
        let branch = format!("pr-remote-{idx}");
        git_ok(dir.path(), &vars, &["checkout", "-q", "-b", &branch]);
        let filename = format!("pr-remote-{idx}.txt");
        std::fs::write(dir.path().join(&filename), format!("remote pr {idx}\n")).unwrap();
        git_ok(dir.path(), &vars, &["add", &filename]);
        git_ok(dir.path(), &vars, &["commit", "-q", "-m", &branch]);
        let tip = git_ok(dir.path(), &vars, &["rev-parse", "HEAD"]);
        expected_branches.insert(format!("refs/heads/{branch}"), tip);
        remote_workdirs.push((env, vars, dir, branch));
    }

    let barrier = Arc::new(Barrier::new(remote_workdirs.len()));
    let handles: Vec<_> = remote_workdirs
        .into_iter()
        .map(|(env, vars, dir, branch)| {
            let barrier = Arc::clone(&barrier);
            let url = push_url.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let mut cmd = Command::new("git");
                cmd.args(["push", &url, &format!("{branch}:refs/heads/{branch}")])
                    .current_dir(dir.path())
                    .envs(vars.iter().map(|(k, v)| (k.as_str(), v.as_str())));
                let out = command_output_with_timeout(&mut cmd, Duration::from_secs(90))
                    .expect("parallel isolated-env git push");
                (branch, out, env, dir)
            })
        })
        .collect();

    for handle in handles {
        let (branch, out, _env, _dir) = handle.join().expect("join isolated-env push thread");
        assert!(
            out.status.success(),
            "parallel isolated-env push for {branch} failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Verify from a fresh consumer that EVERY branch and object survived intact.
    let consumer = TestEnv::new(Some(&server.base_url()), Some(&relay.url()));
    let consumer_vars = consumer.env();
    let verify_dir = TempDir::new().expect("verify dir");
    let listed = ls_remote_refs(verify_dir.path(), &consumer_vars, &clone_url);
    assert_eq!(
        listed.get("HEAD").map(String::as_str),
        Some("ref: refs/heads/master"),
        "HEAD must stay refs/heads/master: {listed:?}"
    );
    for (ref_name, expected_sha) in &expected_branches {
        assert_eq!(
            listed.get(ref_name),
            Some(expected_sha),
            "missing or overwritten ref {ref_name} after concurrent pushes: {listed:?}"
        );
    }

    let clone_path = verify_dir.path().join("clone");
    git_ok(
        verify_dir.path(),
        &consumer_vars,
        &["clone", &clone_url, clone_path.to_str().unwrap()],
    );
    git_ok(&clone_path, &consumer_vars, &["fsck", "--full"]);
}

#[test]
fn test_multi_ref_push_with_rejected_branch_preserves_rejected_branch() {
    if skip_if_no_binary() {
        return;
    }

    let relay = TestRelay::new();
    let server = match TestServer::new() {
        Some(s) => s,
        None => {
            println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
            return;
        }
    };

    let env_a = server.writer_env(&relay.url());
    let vars_a = env_a.env();
    let repo_name = "multi-ref-partial-reject";
    let push_url = format!("htree://self/{repo_name}");
    let clone_url = format!("htree://{}/{repo_name}", env_a.npub);

    let repo_a = create_test_repo();
    git_ok(repo_a.path(), &vars_a, &["checkout", "-q", "-b", "pr-1"]);
    std::fs::write(repo_a.path().join("pr1.txt"), "v1\n").unwrap();
    git_ok(repo_a.path(), &vars_a, &["add", "pr1.txt"]);
    git_ok(repo_a.path(), &vars_a, &["commit", "-q", "-m", "pr1 v1"]);
    git_ok(repo_a.path(), &vars_a, &["checkout", "-q", "master"]);
    git_ok(
        repo_a.path(),
        &vars_a,
        &["push", &push_url, "master", "pr-1"],
    );
    let master_sha = git_ok(repo_a.path(), &vars_a, &["rev-parse", "master"]);

    // Clone to repo_b before advancing pr-1 on repo_a.
    let env_b = TestEnv::with_nsec(Some(&server.base_url()), Some(&relay.url()), &env_a.nsec);
    let vars_b = env_b.env();
    let repo_b = TempDir::new().expect("repo_b");
    git_ok(repo_b.path(), &vars_b, &["clone", &clone_url, "."]);
    configure_git_user(repo_b.path(), &vars_b);
    git_ok(
        repo_b.path(),
        &vars_b,
        &["checkout", "-q", "-b", "pr-1", "origin/pr-1"],
    );
    std::fs::write(repo_b.path().join("pr1-b.txt"), "divergent\n").unwrap();
    git_ok(repo_b.path(), &vars_b, &["add", "pr1-b.txt"]);
    git_ok(
        repo_b.path(),
        &vars_b,
        &["commit", "-q", "-m", "pr1 divergent"],
    );

    git_ok(
        repo_b.path(),
        &vars_b,
        &["checkout", "-q", "-b", "pr-2", "master"],
    );
    std::fs::write(repo_b.path().join("pr2.txt"), "new pr2\n").unwrap();
    git_ok(repo_b.path(), &vars_b, &["add", "pr2.txt"]);
    git_ok(repo_b.path(), &vars_b, &["commit", "-q", "-m", "pr2"]);
    let pr2_sha = git_ok(repo_b.path(), &vars_b, &["rev-parse", "pr-2"]);

    // Advance pr-1 on repo_a so repo_b's pr-1 is non-fast-forward.
    git_ok(repo_a.path(), &vars_a, &["checkout", "-q", "pr-1"]);
    std::fs::write(repo_a.path().join("pr1.txt"), "v2 from a\n").unwrap();
    git_ok(repo_a.path(), &vars_a, &["add", "pr1.txt"]);
    git_ok(repo_a.path(), &vars_a, &["commit", "-q", "-m", "pr1 v2"]);
    let pr1_v2_sha = git_ok(repo_a.path(), &vars_a, &["rev-parse", "pr-1"]);
    git_ok(repo_a.path(), &vars_a, &["push", &push_url, "pr-1"]);

    // Push BOTH pr-1 (diverged -> rejected) and pr-2 (new -> accepted) in one command.
    let mut push_cmd = Command::new("git");
    push_cmd
        .args(["push", &push_url, "pr-1", "pr-2"])
        .current_dir(repo_b.path())
        .envs(vars_b.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let push_out =
        command_output_with_timeout(&mut push_cmd, Duration::from_secs(60)).expect("push");
    let stderr = String::from_utf8_lossy(&push_out.stderr);
    assert!(
        !push_out.status.success(),
        "push with a rejected ref must exit non-zero:\n{stderr}"
    );
    assert!(
        stderr.contains("non-fast-forward") || stderr.contains("fast-forward-check-failed"),
        "expected non-fast-forward rejection for pr-1:\n{stderr}"
    );

    // Fresh reader confirms pr-1 is STILL at pr1_v2_sha (NOT deleted!) and pr-2 is published.
    let reader = TestEnv::new(Some(&server.base_url()), Some(&relay.url()));
    let reader_vars = reader.env();
    let verify_dir = TempDir::new().expect("verify dir");
    let listed = ls_remote_refs(verify_dir.path(), &reader_vars, &clone_url);
    assert_eq!(
        listed.get("HEAD").map(String::as_str),
        Some("ref: refs/heads/master")
    );
    assert_eq!(listed.get("refs/heads/master"), Some(&master_sha));
    assert_eq!(
        listed.get("refs/heads/pr-1"),
        Some(&pr1_v2_sha),
        "rejected pr-1 must remain intact on remote: {listed:?}"
    );
    assert_eq!(
        listed.get("refs/heads/pr-2"),
        Some(&pr2_sha),
        "accepted pr-2 must be published on remote: {listed:?}"
    );

    let clone_path = verify_dir.path().join("clone");
    git_ok(
        verify_dir.path(),
        &reader_vars,
        &["clone", &clone_url, clone_path.to_str().unwrap()],
    );
    git_ok(&clone_path, &reader_vars, &["fsck", "--full"]);
}

#[test]
fn test_pushing_pr_branch_when_remote_master_is_ahead_keeps_head_and_master_files() {
    if skip_if_no_binary() {
        return;
    }

    let relay = TestRelay::new();
    let server = match TestServer::new() {
        Some(s) => s,
        None => {
            println!("SKIP: htree binary not found. Run `cargo build --bin htree` first.");
            return;
        }
    };

    let env_a = server.writer_env(&relay.url());
    let vars_a = env_a.env();
    let repo_name = "pr-push-stale-head";
    let push_url = format!("htree://self/{repo_name}");
    let clone_url = format!("htree://{}/{repo_name}", env_a.npub);

    let repo_a = create_test_repo();
    git_ok(repo_a.path(), &vars_a, &["push", &push_url, "master"]);

    // Clone to repo_b at M1, then advance master to M2 on repo_a.
    let env_b = TestEnv::with_nsec(Some(&server.base_url()), Some(&relay.url()), &env_a.nsec);
    let vars_b = env_b.env();
    let repo_b = TempDir::new().expect("repo_b");
    git_ok(repo_b.path(), &vars_b, &["clone", &clone_url, "."]);
    configure_git_user(repo_b.path(), &vars_b);

    std::fs::write(repo_a.path().join("master-v2.txt"), "latest master\n").unwrap();
    git_ok(repo_a.path(), &vars_a, &["add", "master-v2.txt"]);
    git_ok(repo_a.path(), &vars_a, &["commit", "-q", "-m", "master v2"]);
    let master_v2 = git_ok(repo_a.path(), &vars_a, &["rev-parse", "master"]);
    git_ok(repo_a.path(), &vars_a, &["push", &push_url, "master"]);

    // Push pr-feature from repo_b (which has never fetched master_v2).
    git_ok(
        repo_b.path(),
        &vars_b,
        &["checkout", "-q", "-b", "pr-feature"],
    );
    std::fs::write(repo_b.path().join("pr-feature.txt"), "feature\n").unwrap();
    git_ok(repo_b.path(), &vars_b, &["add", "pr-feature.txt"]);
    git_ok(
        repo_b.path(),
        &vars_b,
        &["commit", "-q", "-m", "add feature"],
    );
    let pr_sha = git_ok(repo_b.path(), &vars_b, &["rev-parse", "pr-feature"]);
    git_ok(repo_b.path(), &vars_b, &["push", &push_url, "pr-feature"]);

    // Verify HEAD is still master at M2, master's working tree is intact, and pr-feature is present.
    let reader = TestEnv::new(Some(&server.base_url()), Some(&relay.url()));
    let reader_vars = reader.env();
    let verify_dir = TempDir::new().expect("verify dir");
    let listed = ls_remote_refs(verify_dir.path(), &reader_vars, &clone_url);
    assert_eq!(
        listed.get("HEAD").map(String::as_str),
        Some("ref: refs/heads/master"),
        "HEAD must stay refs/heads/master even when pusher lacks latest master locally"
    );
    assert_eq!(listed.get("refs/heads/master"), Some(&master_v2));
    assert_eq!(listed.get("refs/heads/pr-feature"), Some(&pr_sha));

    let clone_path = verify_dir.path().join("clone");
    git_ok(
        verify_dir.path(),
        &reader_vars,
        &["clone", &clone_url, clone_path.to_str().unwrap()],
    );
    git_ok(&clone_path, &reader_vars, &["fsck", "--full"]);
    assert_eq!(
        std::fs::read_to_string(clone_path.join("master-v2.txt")).unwrap(),
        "latest master\n"
    );
    assert!(
        !clone_path.join("pr-feature.txt").exists(),
        "default checkout must be master, not pr-feature"
    );
}
