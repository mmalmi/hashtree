//! Git remote helper launcher binary - dispatches to the sibling `htree` binary.
//!
//! Included by default. Disable with `--no-default-features` to exclude.
//! Standalone installations without `htree` can install the `git-remote-htree` crate directly.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[cfg(windows)]
const HTREE_BINARY_NAME: &str = "htree.exe";
#[cfg(not(windows))]
const HTREE_BINARY_NAME: &str = "htree";

fn resolve_htree_binary() -> PathBuf {
    if let Ok(current_exe) = env::current_exe() {
        if let Some(sibling) = current_exe
            .parent()
            .map(|dir| dir.join(HTREE_BINARY_NAME))
            .filter(|path| path.is_file())
        {
            return sibling;
        }
        if let Ok(canonical) = fs::canonicalize(&current_exe) {
            if let Some(sibling) = canonical
                .parent()
                .map(|dir| dir.join(HTREE_BINARY_NAME))
                .filter(|path| path.is_file())
            {
                return sibling;
            }
        }
    }
    PathBuf::from(HTREE_BINARY_NAME)
}

fn main() {
    let htree = resolve_htree_binary();
    let mut cmd = Command::new(&htree);
    cmd.arg("__git-remote-htree");
    cmd.args(env::args_os().skip(1));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        eprintln!(
            "Error: failed to execute {} for git-remote-htree: {err}",
            htree.display()
        );
        std::process::exit(127);
    }

    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(err) => {
                eprintln!(
                    "Error: failed to execute {} for git-remote-htree: {err}",
                    htree.display()
                );
                std::process::exit(127);
            }
        }
    }
}
