#[path = "../common/mod.rs"]
mod common;

#[cfg(feature = "lmdb")]
mod adaptive_io;
mod add_ignore;
#[cfg(feature = "git-remote-wrapper")]
mod add_packed_git;
mod add_publish;
mod blossom_access;
#[cfg(feature = "lmdb")]
mod catchup_payload_flush;
#[cfg(unix)]
mod daemon_reload;
mod directory_upload_sizes;
mod embedded_daemon;
mod eviction;
mod get_command;
mod info_command;
mod link_key_reads;
mod mirror;
mod nostr_index_catchup;
mod nostr_index_catchup_best_effort;
mod nostr_index_catchup_pipeline;
#[cfg(feature = "lmdb")]
mod nostr_index_repair_id;
mod pool_audit_start;
mod pool_delete_protection;
mod pr_create;
mod pr_list;
mod profile;
mod repos_list;
mod social_discovery;
mod socialgraph_filter;
mod socialgraph_snapshot;
#[cfg(any(unix, windows))]
mod startup_stack;
#[cfg(feature = "lmdb")]
mod storage_access_stress;
mod storage_compact;
#[cfg(feature = "lmdb")]
mod storage_quota_report;
mod storage_streaming;
mod two_instances;
mod user_command;
