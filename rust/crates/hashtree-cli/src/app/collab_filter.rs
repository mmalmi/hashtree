//! Social-graph trust annotation, ranking, and adaptive spam filtering for
//! NIP-34 CLI commands (`htree pr list/view`, `htree issue list/view`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use git_remote_htree::nostr_client::resolve_identity;

/// In default human text mode (when a populated local social graph exists),
/// up to this many unconnected items are shown inline so quiet repos never
/// hide newcomers. Above this threshold, unconnected items are truncated with
/// a one-line summary pointing to `--all` / `--max-distance`.
pub(crate) const UNCONNECTED_TRUNCATE_THRESHOLD: usize = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CollabSocialFilterOptions {
    pub(crate) max_distance: Option<u32>,
    pub(crate) all: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HiddenReason {
    ExplicitMaxDistance(u32),
    AdaptiveTruncation,
}

#[derive(Debug, Clone)]
pub(crate) struct CollabPartition<T> {
    pub(crate) visible: Vec<T>,
    pub(crate) hidden_count: usize,
    pub(crate) hidden_reason: Option<HiddenReason>,
}

#[derive(Debug, Clone)]
pub(crate) struct SocialTrustContext {
    pub(crate) populated: bool,
    pub(crate) default_max_distance: u32,
    pub(crate) self_pubkey: Option<String>,
    distances: HashMap<String, u32>,
}

impl SocialTrustContext {
    /// Load follow distances for `pubkeys` from an existing local social graph
    /// store (read-only, zero writes, never fails if absent or unreadable).
    pub(crate) fn from_data_dir(data_dir: &Path, pubkeys: &[String]) -> Self {
        let config = hashtree_config::Config::load_or_default();
        let default_max_distance = config.nostr.max_write_distance;
        let self_pubkey = resolve_identity("self")
            .ok()
            .map(|(pk, _)| pk.trim().to_ascii_lowercase())
            .filter(|pk| !pk.is_empty());

        match hashtree_cli::socialgraph::read_follow_distances_read_only(data_dir, pubkeys) {
            Ok(Some(snapshot)) => Self {
                populated: snapshot.has_follows,
                default_max_distance,
                self_pubkey,
                distances: snapshot.distances,
            },
            Ok(None) => Self {
                populated: false,
                default_max_distance,
                self_pubkey,
                distances: HashMap::new(),
            },
            Err(err) => {
                tracing::debug!("Skipping local social graph lookup: {err:#}");
                Self {
                    populated: false,
                    default_max_distance,
                    self_pubkey,
                    distances: HashMap::new(),
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        populated: bool,
        default_max_distance: u32,
        self_pubkey: Option<&str>,
        distances: HashMap<String, u32>,
    ) -> Self {
        Self {
            populated,
            default_max_distance,
            self_pubkey: self_pubkey.map(|pk| pk.trim().to_ascii_lowercase()),
            distances: distances
                .into_iter()
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v))
                .collect(),
        }
    }

    pub(crate) fn follow_distance(&self, pubkey_hex: &str) -> Option<u32> {
        let key = pubkey_hex.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        if let Some(&distance) = self.distances.get(&key) {
            return Some(distance);
        }
        if self.self_pubkey.as_deref() == Some(key.as_str()) {
            return Some(0);
        }
        None
    }

    pub(crate) fn effective_max_distance(&self, opts: CollabSocialFilterOptions) -> u32 {
        opts.max_distance.unwrap_or(self.default_max_distance)
    }

    pub(crate) fn is_in_social_graph(
        &self,
        pubkey_hex: &str,
        always_trusted: &[&str],
        max_distance: u32,
    ) -> bool {
        let key = pubkey_hex.trim().to_ascii_lowercase();
        if key.is_empty() {
            return false;
        }
        if self.self_pubkey.as_deref() == Some(key.as_str()) {
            return true;
        }
        if always_trusted
            .iter()
            .any(|trusted| trusted.trim().eq_ignore_ascii_case(&key))
        {
            return true;
        }
        self.follow_distance(&key)
            .is_some_and(|distance| distance <= max_distance)
    }

    pub(crate) fn format_distance_tag(&self, pubkey_hex: &str) -> Option<String> {
        match self.follow_distance(pubkey_hex) {
            Some(0) => Some("[you]".to_string()),
            Some(1) => Some("[following]".to_string()),
            Some(d) => Some(format!("[{d} hops]")),
            None if self.populated => Some("[unconnected]".to_string()),
            None => None,
        }
    }

    pub(crate) fn format_author(&self, pubkey_hex: &str, npub: &str) -> String {
        match self.format_distance_tag(pubkey_hex) {
            Some(tag) => format!("{npub} {tag}"),
            None => npub.to_string(),
        }
    }
}

pub(crate) fn partition_collab_items<T, F>(
    items: Vec<T>,
    author_of: F,
    always_trusted_pubkeys: &[&str],
    ctx: &SocialTrustContext,
    opts: CollabSocialFilterOptions,
    json_mode: bool,
    preserve_order_when_uncollapsed: bool,
) -> CollabPartition<T>
where
    F: Fn(&T) -> &str,
{
    if items.is_empty() {
        return CollabPartition {
            visible: items,
            hidden_count: 0,
            hidden_reason: None,
        };
    }

    let max_distance = ctx.effective_max_distance(opts);
    let mut trusted_set: HashSet<String> = always_trusted_pubkeys
        .iter()
        .map(|pk| pk.trim().to_ascii_lowercase())
        .filter(|pk| !pk.is_empty())
        .collect();
    if let Some(ref self_pk) = ctx.self_pubkey {
        trusted_set.insert(self_pk.clone());
    }

    let is_trusted = |item: &T| -> bool {
        let key = author_of(item).trim().to_ascii_lowercase();
        if key.is_empty() {
            return false;
        }
        if trusted_set.contains(&key) {
            return true;
        }
        ctx.follow_distance(&key)
            .is_some_and(|distance| distance <= max_distance)
    };

    // Explicit `--max-distance`: filter strictly in both text and JSON modes.
    if let Some(explicit_max) = opts.max_distance {
        let mut connected = Vec::with_capacity(items.len());
        let mut hidden_count = 0usize;
        for item in items {
            if is_trusted(&item) {
                connected.push(item);
            } else {
                hidden_count += 1;
            }
        }
        return CollabPartition {
            visible: connected,
            hidden_count,
            hidden_reason: (hidden_count > 0)
                .then_some(HiddenReason::ExplicitMaxDistance(explicit_max)),
        };
    }

    // Without a populated local social graph, never drop or reorder away from
    // relay order on fresh installs / CI / agents.
    if !ctx.populated {
        return CollabPartition {
            visible: items,
            hidden_count: 0,
            hidden_reason: None,
        };
    }

    let unconnected_count = items.iter().filter(|item| !is_trusted(item)).count();

    // Adaptive truncation applies only to default human text output when
    // unconnected volume exceeds the threshold.
    if !opts.all && !json_mode && unconnected_count > UNCONNECTED_TRUNCATE_THRESHOLD {
        let connected = items.into_iter().filter(is_trusted).collect();
        return CollabPartition {
            visible: connected,
            hidden_count: unconnected_count,
            hidden_reason: Some(HiddenReason::AdaptiveTruncation),
        };
    }

    if preserve_order_when_uncollapsed || unconnected_count == 0 {
        return CollabPartition {
            visible: items,
            hidden_count: 0,
            hidden_reason: None,
        };
    }

    // Rank connected authors ahead of unconnected authors while preserving
    // chronological order within each tier.
    let mut connected = Vec::with_capacity(items.len() - unconnected_count);
    let mut unconnected = Vec::with_capacity(unconnected_count);
    for item in items {
        if is_trusted(&item) {
            connected.push(item);
        } else {
            unconnected.push(item);
        }
    }
    connected.extend(unconnected);
    CollabPartition {
        visible: connected,
        hidden_count: 0,
        hidden_reason: None,
    }
}

pub(crate) fn format_hidden_footer(
    hidden_count: usize,
    reason: Option<HiddenReason>,
    noun_singular: &str,
    noun_plural: &str,
) -> Option<String> {
    if hidden_count == 0 {
        return None;
    }
    let noun = if hidden_count == 1 {
        noun_singular
    } else {
        noun_plural
    };
    match reason? {
        HiddenReason::ExplicitMaxDistance(max_d) => Some(format!(
            "... {hidden_count} {noun} beyond follow distance {max_d} hidden (use --all to show)"
        )),
        HiddenReason::AdaptiveTruncation => Some(format!(
            "... and {hidden_count} {noun} from outside your social graph (use --all to show, or --max-distance <N> to filter)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Item {
        id: &'static str,
        author: &'static str,
    }

    const OWNER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SELF_PK: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const FRIEND: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const HOP2: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
    const HOP4: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const S1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const S2: &str = "2222222222222222222222222222222222222222222222222222222222222222";
    const S3: &str = "3333333333333333333333333333333333333333333333333333333333333333";
    const S4: &str = "4444444444444444444444444444444444444444444444444444444444444444";

    fn populated_ctx() -> SocialTrustContext {
        SocialTrustContext::for_test(
            true,
            3,
            Some(SELF_PK),
            HashMap::from([
                (SELF_PK.to_string(), 0),
                (FRIEND.to_string(), 1),
                (HOP2.to_string(), 2),
                (HOP4.to_string(), 4),
            ]),
        )
    }

    #[test]
    fn empty_local_graph_never_hides_items_by_default() {
        let ctx = SocialTrustContext::for_test(false, 3, None, HashMap::new());
        let items = vec![
            Item {
                id: "1",
                author: S1,
            },
            Item {
                id: "2",
                author: S2,
            },
            Item {
                id: "3",
                author: S3,
            },
            Item {
                id: "4",
                author: S4,
            },
        ];
        let result = partition_collab_items(
            items.clone(),
            |i| i.author,
            &[OWNER],
            &ctx,
            CollabSocialFilterOptions::default(),
            false,
            false,
        );
        assert_eq!(result.visible, items);
        assert_eq!(result.hidden_count, 0);
        assert_eq!(result.hidden_reason, None);
    }

    #[test]
    fn populated_graph_ranks_connected_first_when_unconnected_at_or_below_threshold() {
        let ctx = populated_ctx();
        let items = vec![
            Item {
                id: "s1",
                author: S1,
            },
            Item {
                id: "f1",
                author: FRIEND,
            },
            Item {
                id: "s2",
                author: S2,
            },
            Item {
                id: "o1",
                author: OWNER,
            },
            Item {
                id: "s3",
                author: S3,
            },
        ];
        let list_res = partition_collab_items(
            items.clone(),
            |i| i.author,
            &[OWNER],
            &ctx,
            CollabSocialFilterOptions::default(),
            false,
            false,
        );
        assert_eq!(list_res.hidden_count, 0);
        let ids: Vec<&str> = list_res.visible.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec!["f1", "o1", "s1", "s2", "s3"]);

        // Comments preserve chronological order when uncollapsed.
        let comment_res = partition_collab_items(
            items,
            |i| i.author,
            &[OWNER],
            &ctx,
            CollabSocialFilterOptions::default(),
            false,
            true,
        );
        let comment_ids: Vec<&str> = comment_res.visible.iter().map(|i| i.id).collect();
        assert_eq!(comment_ids, vec!["s1", "f1", "s2", "o1", "s3"]);
    }

    #[test]
    fn populated_graph_truncates_unconnected_flood_in_text_but_not_json_or_all() {
        let ctx = populated_ctx();
        let items = vec![
            Item {
                id: "s1",
                author: S1,
            },
            Item {
                id: "f1",
                author: FRIEND,
            },
            Item {
                id: "s2",
                author: S2,
            },
            Item {
                id: "s3",
                author: S3,
            },
            Item {
                id: "s4",
                author: S4,
            },
            Item {
                id: "h2",
                author: HOP2,
            },
        ];

        // Default text mode: truncates all 4 unconnected items
        let text_res = partition_collab_items(
            items.clone(),
            |i| i.author,
            &[OWNER],
            &ctx,
            CollabSocialFilterOptions::default(),
            false,
            false,
        );
        assert_eq!(
            text_res.visible.iter().map(|i| i.id).collect::<Vec<_>>(),
            vec!["f1", "h2"]
        );
        assert_eq!(text_res.hidden_count, 4);
        assert_eq!(
            text_res.hidden_reason,
            Some(HiddenReason::AdaptiveTruncation)
        );

        // `--all` text mode: shows everything, connected first
        let all_res = partition_collab_items(
            items.clone(),
            |i| i.author,
            &[OWNER],
            &ctx,
            CollabSocialFilterOptions {
                max_distance: None,
                all: true,
            },
            false,
            false,
        );
        assert_eq!(all_res.hidden_count, 0);
        assert_eq!(
            all_res.visible.iter().map(|i| i.id).collect::<Vec<_>>(),
            vec!["f1", "h2", "s1", "s2", "s3", "s4"]
        );

        // Default `--json` mode: never drops items, ranks connected first
        let json_res = partition_collab_items(
            items,
            |i| i.author,
            &[OWNER],
            &ctx,
            CollabSocialFilterOptions::default(),
            true,
            false,
        );
        assert_eq!(json_res.hidden_count, 0);
        assert_eq!(
            json_res.visible.iter().map(|i| i.id).collect::<Vec<_>>(),
            vec!["f1", "h2", "s1", "s2", "s3", "s4"]
        );
    }

    #[test]
    fn explicit_max_distance_filters_both_text_and_json_while_preserving_owner_and_self() {
        let ctx = populated_ctx();
        let items = vec![
            Item {
                id: "owner",
                author: OWNER,
            },
            Item {
                id: "self",
                author: SELF_PK,
            },
            Item {
                id: "f1",
                author: FRIEND,
            },
            Item {
                id: "h2",
                author: HOP2,
            },
            Item {
                id: "h4",
                author: HOP4,
            },
            Item {
                id: "s1",
                author: S1,
            },
        ];

        let json_res = partition_collab_items(
            items,
            |i| i.author,
            &[OWNER],
            &ctx,
            CollabSocialFilterOptions {
                max_distance: Some(1),
                all: false,
            },
            true,
            false,
        );
        assert_eq!(
            json_res.visible.iter().map(|i| i.id).collect::<Vec<_>>(),
            vec!["owner", "self", "f1"]
        );
        assert_eq!(json_res.hidden_count, 3);
        assert_eq!(
            json_res.hidden_reason,
            Some(HiddenReason::ExplicitMaxDistance(1))
        );
    }

    #[test]
    fn distance_tags_format_clearly_for_populated_and_empty_graphs() {
        let populated = populated_ctx();
        assert_eq!(
            populated.format_distance_tag(SELF_PK).as_deref(),
            Some("[you]")
        );
        assert_eq!(
            populated.format_distance_tag(FRIEND).as_deref(),
            Some("[following]")
        );
        assert_eq!(
            populated.format_distance_tag(HOP2).as_deref(),
            Some("[2 hops]")
        );
        assert_eq!(
            populated.format_distance_tag(S1).as_deref(),
            Some("[unconnected]")
        );

        let empty = SocialTrustContext::for_test(false, 3, Some(SELF_PK), HashMap::new());
        assert_eq!(empty.format_distance_tag(SELF_PK).as_deref(), Some("[you]"));
        assert_eq!(empty.format_distance_tag(S1), None);
    }

    #[test]
    fn from_data_dir_reads_populated_lmdb_without_mutating_missing_dirs() {
        use nostr::{EventBuilder, Keys, Kind, Tag};

        let root_keys = Keys::generate();
        let friend_keys = Keys::generate();
        let hop2_keys = Keys::generate();
        let stranger_keys = Keys::generate();

        let root_hex = root_keys.public_key().to_hex();
        let friend_hex = friend_keys.public_key().to_hex();
        let hop2_hex = hop2_keys.public_key().to_hex();
        let stranger_hex = stranger_keys.public_key().to_hex();

        let empty_dir = tempfile::tempdir().unwrap();
        let query = vec![
            root_hex.clone(),
            friend_hex.clone(),
            hop2_hex.clone(),
            stranger_hex.clone(),
        ];
        let missing_ctx = SocialTrustContext::from_data_dir(empty_dir.path(), &query);
        assert!(!missing_ctx.populated);
        assert_eq!(missing_ctx.follow_distance(&friend_hex), None);
        assert!(
            !empty_dir.path().join("socialgraph").exists(),
            "read-only lookup must not create socialgraph directory"
        );

        let populated_dir = tempfile::tempdir().unwrap();
        {
            let store = hashtree_cli::socialgraph::open_social_graph_store_with_mapsize(
                populated_dir.path(),
                Some(64 * 1024 * 1024),
            )
            .unwrap();
            hashtree_cli::socialgraph::set_social_graph_root(
                &store,
                &root_keys.public_key().to_bytes(),
            );

            let root_follows = EventBuilder::new(Kind::ContactList, "")
                .tag(Tag::public_key(friend_keys.public_key()))
                .sign_with_keys(&root_keys)
                .unwrap();
            let friend_follows = EventBuilder::new(Kind::ContactList, "")
                .tag(Tag::public_key(hop2_keys.public_key()))
                .sign_with_keys(&friend_keys)
                .unwrap();

            hashtree_cli::socialgraph::ingest_parsed_event(store.as_ref(), &root_follows).unwrap();
            hashtree_cli::socialgraph::ingest_parsed_event(store.as_ref(), &friend_follows)
                .unwrap();
        }

        let loaded_ctx = SocialTrustContext::from_data_dir(populated_dir.path(), &query);
        assert!(loaded_ctx.populated);
        assert_eq!(loaded_ctx.follow_distance(&root_hex), Some(0));
        assert_eq!(loaded_ctx.follow_distance(&friend_hex), Some(1));
        assert_eq!(loaded_ctx.follow_distance(&hop2_hex), Some(2));
        assert_eq!(loaded_ctx.follow_distance(&stranger_hex), None);
    }
}
