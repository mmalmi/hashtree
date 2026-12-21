pub(crate) mod add;
pub(crate) mod args;
pub(crate) mod blossom;
pub(crate) mod cache_warm;
pub(crate) mod cashu_delegate;
pub(crate) mod ci;
pub(crate) mod collab_filter;
pub(crate) mod content;
pub(crate) mod daemonize;
mod deferred_subcommand;
mod discovery;
pub(crate) mod issue;
pub(crate) mod lists;
#[cfg(feature = "fuse")]
pub(crate) mod mount;
pub(crate) mod mount_publish;
pub(crate) mod mount_registry;
pub(crate) mod mount_target;
pub(crate) mod mounts;
pub(crate) mod nostr_index;
pub(crate) mod paid;
pub(crate) mod peers;
pub(crate) mod pool_migration_checkpoint;
pub(crate) mod pool_migration_controller;
pub(crate) mod pool_migration_evidence;
pub(crate) mod pool_migration_launch;
pub(crate) mod pool_migration_mount;
pub(crate) mod pool_migration_mount_lifecycle;
pub(crate) mod pool_migration_online_audit;
pub(crate) mod pool_migration_pinned;
pub(crate) mod pool_migration_protocol;
pub(crate) mod pool_migration_receipt;
pub(crate) mod pool_migration_teardown;
pub(crate) mod pool_migration_terminal_publication;
pub(crate) mod post_search_sync;
pub(crate) mod pr;
pub(crate) mod pwa;
pub(crate) mod release;
pub(crate) mod repos;
pub(crate) mod resolve;
pub(crate) mod signer_socket;
pub(crate) mod socialgraph;
pub(crate) mod storage_stats;
mod torrent;
mod torrent_args;
mod torrent_bridge;
#[cfg(feature = "bittorrent")]
mod torrent_paid;
pub(crate) mod update;
pub(crate) mod user;
pub(crate) mod util;

mod run;

pub(crate) use run::run;

#[cfg(test)]
mod tests;
