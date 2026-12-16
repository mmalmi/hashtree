use crate::common;

use common::htree_bin;
use nostr::nips::nip19::ToBech32;
use nostr::Keys;
use std::process::Command;
use tempfile::TempDir;

fn run_user_command(config_dir: &std::path::Path, home_dir: &std::path::Path) -> (String, String) {
    let output = Command::new(htree_bin())
        .arg("user")
        .env("HOME", home_dir)
        .env("HTREE_CONFIG_DIR", config_dir)
        .output()
        .expect("run htree user");

    assert!(
        output.status.success(),
        "htree user failed.\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    (
        String::from_utf8(output.stdout).expect("stdout utf-8"),
        String::from_utf8(output.stderr).expect("stderr utf-8"),
    )
}

#[test]
fn user_lists_default_signer_first_and_aliases_separately() {
    let tmp = TempDir::new().expect("temp dir");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("create config dir");

    let work = Keys::generate();
    let default = Keys::generate();
    let alias = Keys::generate();

    let work_nsec = work.secret_key().to_bech32().expect("work nsec");
    let default_nsec = default.secret_key().to_bech32().expect("default nsec");
    let work_npub = work.public_key().to_bech32().expect("work npub");
    let default_npub = default.public_key().to_bech32().expect("default npub");
    let alias_npub = alias.public_key().to_bech32().expect("alias npub");

    std::fs::write(
        config_dir.join("keys"),
        format!("{work_nsec} work\n{default_nsec} default\n"),
    )
    .expect("write keys");
    std::fs::write(
        config_dir.join("aliases"),
        format!("{alias_npub} coworker\n"),
    )
    .expect("write aliases");

    let (stdout, stderr) = run_user_command(&config_dir, tmp.path());
    let lines: Vec<&str> = stdout.lines().collect();

    assert_eq!(lines[0], format!("{default_npub} (default)"));
    assert_eq!(lines[1], format!("{work_npub} (work)"));
    assert_eq!(lines[2], "");
    assert_eq!(lines[3], "Aliases:");
    assert_eq!(lines[4], format!("{alias_npub} (coworker)"));
    assert!(
        !stdout.contains("nsec1"),
        "stdout should not include secret keys:\n{stdout}"
    );
    assert!(
        !stderr.contains("Generated new identity"),
        "existing signing keys should not trigger generation:\n{stderr}"
    );
}

#[test]
fn user_generates_and_shows_a_signing_identity_when_missing() {
    let tmp = TempDir::new().expect("temp dir");
    let config_dir = tmp.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("create config dir");

    std::fs::write(config_dir.join("keys"), "# comment without newline").unwrap();
    let (stdout, stderr) = run_user_command(&config_dir, tmp.path());
    assert!(std::fs::read_to_string(config_dir.join("keys"))
        .unwrap()
        .starts_with("# comment without newline\nnsec1"));
    let first_line = stdout.lines().next().expect("npub output");

    assert!(
        first_line.starts_with("npub1"),
        "expected npub on first line, got:\n{stdout}"
    );
    assert!(
        first_line.contains("(self)"),
        "generated key should retain the default self alias:\n{stdout}"
    );
    assert!(
        !stdout.contains("nsec1"),
        "stdout should not include secret keys:\n{stdout}"
    );
    assert!(
        stderr.contains("Generated new identity"),
        "generation should still be reported on stderr:\n{stderr}"
    );
}

fn invoke(tmp: &TempDir, args: &[&str]) -> std::process::Output {
    Command::new(htree_bin())
        .env("HOME", tmp.path())
        .env("HTREE_CONFIG_DIR", tmp.path().join("config"))
        .env("HTREE_DATA_DIR", tmp.path().join("data"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn user_list_and_explicit_signer_never_bootstrap_or_replace_keys() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("config");
    let list = invoke(&tmp, &["user", "list", "--json"]);
    assert!(list.status.success());
    assert_eq!(String::from_utf8_lossy(&list.stdout).trim(), "[]");
    assert!(!invoke(&tmp, &["--as", "self", "user"]).status.success());
    assert!(!dir.exists());

    std::fs::create_dir(&dir).unwrap();
    let first = Keys::generate().secret_key().to_bech32().unwrap();
    let second = Keys::generate().secret_key().to_bech32().unwrap();
    let original = format!("# saved\n{first} work\n");
    std::fs::write(dir.join("keys"), &original).unwrap();
    let refused = invoke(&tmp, &["user", &second]);
    assert!(!refused.status.success());
    assert!(!String::from_utf8_lossy(&refused.stderr).contains(&second));
    assert_eq!(std::fs::read_to_string(dir.join("keys")).unwrap(), original);
    assert!(!dir.join("aliases").exists());
}

#[test]
fn user_json_and_signer_selection_distinguish_aliases_and_default() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("config");
    std::fs::create_dir(&dir).unwrap();
    let work = Keys::generate();
    let default = Keys::generate();
    let work_npub = work.public_key().to_bech32().unwrap();
    let default_npub = default.public_key().to_bech32().unwrap();
    let other = Keys::generate().public_key().to_bech32().unwrap();
    let keys = format!(
        "{} work\n{} self\n",
        work.secret_key().to_bech32().unwrap(),
        default.secret_key().to_bech32().unwrap()
    );
    std::fs::write(dir.join("keys"), &keys).unwrap();
    let aliases =
        format!("{other} guest\n{work_npub} team\n{other} conflict\n{work_npub} conflict\n");
    std::fs::write(dir.join("aliases"), &aliases).unwrap();
    let output = invoke(&tmp, &["user", "list", "--json"]);
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("nsec1"));
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows[0]["npub"], default_npub);
    assert_eq!(rows[0]["default"], true);
    assert_eq!(rows[1]["alias"], "work");
    assert_eq!(rows[1]["can_sign"], true);
    assert_eq!(rows[2]["can_sign"], false);
    assert_eq!(rows[3]["can_sign"], true);
    assert!(!invoke(&tmp, &["--as", "work", "user", "--as=self"])
        .status
        .success());
    for who in ["work", "team", &work_npub] {
        let out = invoke(&tmp, &["user", "--as", who]);
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), work_npub);
    }
    for who in [
        "missing",
        "guest",
        "conflict",
        &other,
        &default.secret_key().to_bech32().unwrap(),
    ] {
        let out = invoke(&tmp, &["--as", who, "profile", "--name", "Never"]);
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("nsec1"));
    }
    assert_eq!(std::fs::read_to_string(dir.join("keys")).unwrap(), keys);
    assert_eq!(
        std::fs::read_to_string(dir.join("aliases")).unwrap(),
        aliases
    );
}

#[test]
fn user_add_reads_stdin_and_preserves_existing_keys_and_comments() {
    use std::io::Write;
    use std::process::Stdio;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("config");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("keys");
    let original = format!(
        "# saved\n{} self",
        Keys::generate().secret_key().to_bech32().unwrap()
    );
    std::fs::write(&path, &original).unwrap();
    let add = |secret: &str| {
        let mut child = Command::new(htree_bin())
            .env("HOME", tmp.path())
            .env("HTREE_CONFIG_DIR", &dir)
            .args(["user", "add", "work", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{secret}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!String::from_utf8_lossy(&out.stdout).contains(secret));
        assert!(!String::from_utf8_lossy(&out.stderr).contains(secret));
        out
    };
    let work = Keys::generate();
    let nsec = work.secret_key().to_bech32().unwrap();
    assert!(!add("nsec1invalid").status.success());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    let out = add(&nsec);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        work.public_key().to_bech32().unwrap()
    );
    assert!(!add(&nsec).status.success());
    assert!(!add(&Keys::generate().secret_key().to_bech32().unwrap())
        .status
        .success());
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{original}\n{nsec} work\n")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
