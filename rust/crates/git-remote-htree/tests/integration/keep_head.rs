//! Pushing branches other than the default one keeps the remote HEAD, and the
//! root keeps the default branch's files. Each push starts from a fresh helper
//! state, as from another machine, so the root is built from what was
//! published rather than from objects left from an earlier push.

use crate::common;

use common::{create_test_repo, skip_if_no_binary, test_relay::TestRelay, TestServer};
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, env: &[(String, String)], args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("Failed to run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn remote_head(dir: &Path, env: &[(String, String)], url: &str) -> Option<String> {
    git(dir, env, &["ls-remote", "--symref", url, "HEAD"])
        .lines()
        .find_map(|line| line.strip_prefix("ref: "))
        .and_then(|rest| rest.split('\t').next())
        .map(str::to_string)
}

fn commit(dir: &Path, env: &[(String, String)], file: &str) {
    std::fs::write(dir.join(file), format!("{file}\n")).unwrap();
    git(dir, env, &["add", "-A"]);
    git(dir, env, &["commit", "-q", "-m", file]);
}

/// Every file below `dir`, relative to it, leaving out `.git`.
fn files(dir: &Path, base: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let rel = path
            .strip_prefix(base)
            .unwrap()
            .to_string_lossy()
            .to_string();
        if rel == ".git" {
            continue;
        }
        if path.is_dir() {
            files(&path, base, out);
        } else {
            out.push(rel);
        }
    }
}

/// HEAD names `branch`, and the published root holds exactly its files.
fn assert_head(dir: &Path, env: &[(String, String)], url: &str, branch: &str, step: &str) {
    assert_eq!(
        remote_head(dir, env, url).as_deref(),
        Some(format!("refs/heads/{branch}").as_str()),
        "{step}: HEAD"
    );
    let fetched = TempDir::new().expect("fetch dir");
    let output = fetched.path().join("root");
    let get = Command::new(common::find_htree_binary().expect("htree used by TestServer"))
        .arg("--data-dir")
        .arg(fetched.path().join("data"))
        .args(["get", url, "--output"])
        .arg(&output)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .output()
        .expect("run htree get");
    assert!(
        get.status.success(),
        "{step}: htree get failed: {}",
        String::from_utf8_lossy(&get.stderr)
    );
    let mut got = Vec::new();
    files(&output, &output, &mut got);
    got.sort();
    let mut want: Vec<String> = git(dir, env, &["ls-tree", "-r", "--name-only", branch])
        .lines()
        .map(str::to_string)
        .collect();
    want.sort();
    assert_eq!(got, want, "{step}: the root's files");
    for file in &want {
        assert_eq!(
            std::fs::read_to_string(output.join(file)).unwrap(),
            git(dir, env, &["show", &format!("{branch}:{file}")]) + "\n",
            "{step}: {file}"
        );
    }
}

#[test]
fn test_pushing_other_branches_keeps_head() {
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
    let test_env = server.writer_env(&relay.url());
    let env = test_env.env();
    let repo = create_test_repo();
    let dir = repo.path();
    let url = "htree://self/keep-head-test";

    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &["push", url, "master:refs/heads/master"],
    );
    assert_head(dir, &env, url, "master", "first push");

    git(dir, &env, &["checkout", "-q", "-b", "feature"]);
    commit(dir, &env, "feature.txt");
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &["push", url, "feature:refs/heads/feature"],
    );
    assert_head(dir, &env, url, "master", "another branch alone");

    commit(dir, &env, "feature2.txt");
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &["push", url, "feature:refs/heads/feature"],
    );
    assert_head(dir, &env, url, "master", "that branch again");

    git(dir, &env, &["checkout", "-q", "-b", "zzz", "master"]);
    commit(dir, &env, "zzz.txt");
    git(dir, &env, &["checkout", "-q", "feature"]);
    commit(dir, &env, "feature3.txt");
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &[
            "push",
            url,
            "feature:refs/heads/feature",
            "zzz:refs/heads/zzz",
        ],
    );
    assert_head(dir, &env, url, "master", "two branches without HEAD's");

    git(dir, &env, &["checkout", "-q", "master"]);
    commit(dir, &env, "master2.txt");
    git(dir, &env, &["checkout", "-q", "zzz"]);
    commit(dir, &env, "zzz2.txt");
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &[
            "push",
            url,
            "master:refs/heads/master",
            "zzz:refs/heads/zzz",
        ],
    );
    assert_head(dir, &env, url, "master", "HEAD's branch with another");

    // Single-ref lightweight and annotated tag pushes on another branch must
    // also keep HEAD and the root working tree on master.
    git(dir, &env, &["tag", "v-light", "zzz"]);
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &["push", url, "refs/tags/v-light"],
    );
    assert_head(dir, &env, url, "master", "single lightweight tag");

    git(
        dir,
        &env,
        &["tag", "-a", "v-annot", "-m", "annotated tag", "zzz"],
    );
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &["push", url, "refs/tags/v-annot"],
    );
    assert_head(dir, &env, url, "master", "single annotated tag");

    // Lightweight and annotated tags pointing directly at HEAD (master) must
    // also preserve the root working tree even when zero new Git objects are
    // listed for the push.
    git(dir, &env, &["tag", "v-light-head", "master"]);
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &["push", url, "refs/tags/v-light-head"],
    );
    assert_head(dir, &env, url, "master", "single lightweight tag on HEAD");

    git(
        dir,
        &env,
        &["tag", "-a", "v-annot-head", "-m", "head release", "master"],
    );
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &["push", url, "refs/tags/v-annot-head"],
    );
    assert_head(dir, &env, url, "master", "single annotated tag on HEAD");
}

#[test]
fn test_first_push_of_several_branches_takes_the_checked_out_one() {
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
    let test_env = server.writer_env(&relay.url());
    let env = test_env.env();
    let repo = create_test_repo();
    let dir = repo.path();
    let url = "htree://self/keep-head-all-test";

    git(dir, &env, &["checkout", "-q", "-b", "zzz"]);
    commit(dir, &env, "zzz.txt");
    git(dir, &env, &["checkout", "-q", "master"]);
    git(
        dir,
        &server.writer_env(&relay.url()).env(),
        &["push", url, "--all"],
    );
    assert_head(dir, &env, url, "master", "push --all");
}
