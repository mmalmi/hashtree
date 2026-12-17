use std::collections::HashSet;
use std::sync::Arc;

use super::{SocialGraphBackend, SocialGraphStats};

pub const DEFAULT_WRITE_OVERMUTE_THRESHOLD: f64 = 1.0;

#[derive(Clone)]
pub struct SocialGraphAccessControl {
    store: Arc<dyn SocialGraphBackend>,
    max_write_distance: u32,
    overmute_threshold: f64,
    allowed_pubkeys: HashSet<String>,
}

impl SocialGraphAccessControl {
    pub fn new(
        store: Arc<dyn SocialGraphBackend>,
        max_write_distance: u32,
        allowed_pubkeys: HashSet<String>,
    ) -> Self {
        Self {
            store,
            max_write_distance,
            overmute_threshold: DEFAULT_WRITE_OVERMUTE_THRESHOLD,
            allowed_pubkeys,
        }
    }

    pub fn with_overmute_threshold(mut self, threshold: f64) -> Self {
        self.overmute_threshold = if threshold.is_finite() {
            threshold.max(0.0)
        } else {
            DEFAULT_WRITE_OVERMUTE_THRESHOLD
        };
        self
    }

    pub fn overmute_threshold(&self) -> f64 {
        self.overmute_threshold
    }

    pub fn admitted_follow_distance_bytes(&self, pk: &[u8; 32]) -> Option<u32> {
        let distance = super::get_follow_distance(self.store.as_ref(), pk)?;
        if distance > self.max_write_distance {
            return None;
        }
        if self.overmute_threshold > 0.0
            && self
                .store
                .is_overmuted_user(pk, self.overmute_threshold)
                .unwrap_or(true)
        {
            return None;
        }
        Some(distance)
    }

    pub fn check_write_access(&self, pubkey_hex: &str) -> bool {
        if self.allowed_pubkeys.contains(pubkey_hex) {
            return true;
        }

        let Ok(pk_bytes) = hex::decode(pubkey_hex) else {
            return false;
        };
        let Ok(pk) = <[u8; 32]>::try_from(pk_bytes.as_slice()) else {
            return false;
        };

        self.admitted_follow_distance_bytes(&pk).is_some()
    }

    pub fn stats(&self) -> SocialGraphStats {
        self.store.stats().unwrap_or_else(|_| SocialGraphStats {
            enabled: true,
            max_depth: self.max_write_distance,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::{EventBuilder, Keys, Kind, Tag, Timestamp};
    use tempfile::TempDir;

    #[test]
    fn test_allowed_pubkey_passes() {
        let _guard = crate::socialgraph::test_lock_blocking();
        let tmp = TempDir::new().unwrap();
        let graph_store = crate::socialgraph::open_test_social_graph_store(tmp.path()).unwrap();
        let pk_hex = "aa".repeat(32);
        let mut allowed = HashSet::new();
        allowed.insert(pk_hex.clone());

        let access = SocialGraphAccessControl::new(graph_store, 1, allowed);
        assert!(access.check_write_access(&pk_hex));
    }

    #[test]
    fn test_overmuted_followed_user_is_denied_write_access() {
        let _guard = crate::socialgraph::test_lock_blocking();
        let tmp = TempDir::new().unwrap();
        let graph_store = crate::socialgraph::open_test_social_graph_store(tmp.path()).unwrap();
        let root_keys = Keys::generate();
        let friend_keys = Keys::generate();
        let friend_of_friend_keys = Keys::generate();

        crate::socialgraph::set_social_graph_root(&graph_store, &root_keys.public_key().to_bytes());

        let root_follows = EventBuilder::new(Kind::ContactList, "")
            .tags([Tag::public_key(friend_keys.public_key())])
            .custom_created_at(Timestamp::from_secs(10))
            .sign_with_keys(&root_keys)
            .unwrap();
        crate::socialgraph::ingest_parsed_event(&graph_store, &root_follows).unwrap();

        let friend_follows = EventBuilder::new(Kind::ContactList, "")
            .tags([Tag::public_key(friend_of_friend_keys.public_key())])
            .custom_created_at(Timestamp::from_secs(11))
            .sign_with_keys(&friend_keys)
            .unwrap();
        crate::socialgraph::ingest_parsed_event(&graph_store, &friend_follows).unwrap();

        let fof_hex = friend_of_friend_keys.public_key().to_hex();
        let fof_bytes = friend_of_friend_keys.public_key().to_bytes();

        let access = SocialGraphAccessControl::new(graph_store.clone(), 2, HashSet::new())
            .with_overmute_threshold(1.0);
        assert_eq!(access.admitted_follow_distance_bytes(&fof_bytes), Some(2));
        assert!(access.check_write_access(&fof_hex));

        // Root mutes friend-of-friend => overmuted => write access denied.
        let mute = EventBuilder::new(Kind::MuteList, "")
            .tags([Tag::public_key(friend_of_friend_keys.public_key())])
            .custom_created_at(Timestamp::from_secs(12))
            .sign_with_keys(&root_keys)
            .unwrap();
        crate::socialgraph::ingest_parsed_event(&graph_store, &mute).unwrap();

        assert_eq!(access.admitted_follow_distance_bytes(&fof_bytes), None);
        assert!(!access.check_write_access(&fof_hex));

        // Disabling overmute threshold restores access.
        let disabled = SocialGraphAccessControl::new(graph_store.clone(), 2, HashSet::new())
            .with_overmute_threshold(0.0);
        assert_eq!(disabled.admitted_follow_distance_bytes(&fof_bytes), Some(2));
        assert!(disabled.check_write_access(&fof_hex));

        // Explicit operator allowlist still overrides overmute.
        let mut allowed = HashSet::new();
        allowed.insert(fof_hex.clone());
        let explicit =
            SocialGraphAccessControl::new(graph_store, 2, allowed).with_overmute_threshold(1.0);
        assert!(explicit.check_write_access(&fof_hex));
    }
}
