//! Hashtree CLI and daemon.
//!
//! Usage:
//!   htree start [--addr 127.0.0.1:8080] [--daemon]
//!   htree reload [--pid-file <path>]
//!   htree stop [--pid-file <path>]
//!   htree add <path> [--only-hash] [--unencrypted] [--no-ignore] [--publish <ref_name>]
//!   htree load <cid>
//!   htree get <cid> [-o output]
//!   htree cat <cid>
//!   htree pins
//!   htree pin <cid>
//!   htree unpin <cid>
//!   htree info <cid>
//!   htree stats
//!   htree gc
//!   htree user [<nsec>]
//!   htree publish <ref_name> <hash> [--key <key>]
//!   htree release publish <tree_name> <version_path> <cid> [--expected-root <cid>] [--draft] [--local]
//!
//! `--draft` writes the sibling `draft` pointer; final publishes write `latest`.

#![allow(unexpected_cfgs)]

mod app;

use anyhow::Result;
use std::env;

const WORKER_THREADS_ENV: &str = "TOKIO_WORKER_THREADS";

fn env_usize(name: &str) -> Option<usize> {
    env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
}

#[cfg(windows)]
const WINDOWS_STACK_SIZE_BYTES: usize = 8 * 1024 * 1024;

fn main() -> Result<()> {
    #[cfg(windows)]
    {
        // Windows defaults to a 1 MiB main-thread stack (vs 8 MiB on Unix),
        // which debug builds of the CLI/daemon future tree can overflow.
        let handle = std::thread::Builder::new()
            .name("htree-main".to_string())
            .stack_size(WINDOWS_STACK_SIZE_BYTES)
            .spawn(run_main)?;
        match handle.join() {
            Ok(result) => result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
    #[cfg(not(windows))]
    {
        run_main()
    }
}

fn run_main() -> Result<()> {
    #[cfg(feature = "git-remote-wrapper")]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__git-remote-htree")) {
        let args = std::iter::once(std::ffi::OsString::from("git-remote-htree"))
            .chain(std::env::args_os().skip(2));
        git_remote_htree::main_entry_with_args(args);
        return Ok(());
    }

    // Parse arguments and apply process-wide settings first, while this is
    // still the only thread: some commands adjust environment variables.
    let command = app::run()?;

    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();

    #[cfg(windows)]
    runtime.thread_stack_size(WINDOWS_STACK_SIZE_BYTES);

    if let Some(worker_threads) = env_usize(WORKER_THREADS_ENV) {
        runtime.worker_threads(worker_threads);
    }
    runtime.max_blocking_threads(
        hashtree_cli::runtime_config::runtime_capacity().max_blocking_threads,
    );

    runtime.build()?.block_on(command)
}
