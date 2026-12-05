use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use base64::Engine;
use hashtree_blossom::BlossomClient;
use hashtree_config::StorageBackend;
use hashtree_core::{sha256, DirEntry, HashTree, HashTreeConfig, MemoryStore, Store};
use nostr::{EventBuilder, Keys, Kind, Tag, TagKind, Timestamp};

use super::BLOSSOM_AUTH_KIND;
use crate::{HashtreeServer, HashtreeStore};

fn delete_auth(keys: &Keys, hash: &str) -> Result<String> {
    let expires = Timestamp::now().as_secs() + 300;
    let event = EventBuilder::new(Kind::Custom(BLOSSOM_AUTH_KIND), "")
        .tags([
            Tag::custom(TagKind::Custom("t".into()), ["delete"]),
            Tag::custom(TagKind::Custom("x".into()), [hash]),
            Tag::custom(TagKind::Custom("expiration".into()), [expires.to_string()]),
        ])
        .sign_with_keys(keys)?;
    Ok(format!(
        "Nostr {}",
        base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&event)?)
    ))
}

#[tokio::test]
async fn two_uploaders_retain_one_backup_after_delete_and_eviction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let capacity = 1024 * 1024;
    let open_store = || {
        HashtreeStore::with_options_and_backend(
            dir.path(),
            None,
            capacity,
            true,
            &StorageBackend::Fs,
        )
    };
    let store = Arc::new(open_store()?);
    let alice = Keys::generate();
    let bob = Keys::generate();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server = HashtreeServer::new(store.clone(), addr.to_string())
        .with_allowed_pubkeys([alice.public_key().to_hex(), bob.public_key().to_hex()].into())
        .with_optimistic_blossom_uploads(true);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.run_with_listener_until(listener, async {
        let _ = stopped.await;
    }));
    let url = format!("http://{addr}");
    let client = |keys| {
        BlossomClient::new_empty(keys)
            .with_servers(vec![url.clone()])
            .with_confirmed_upload_receipts()
    };
    let alice_client = client(alice.clone());
    let bob_client = client(bob.clone());

    let source = Arc::new(MemoryStore::new());
    let tree = HashTree::new(HashTreeConfig::new(source.clone()));
    let file = b"same encrypted backup for two uploaders";
    let (file_cid, size) = tree.put(file).await?;
    let root = tree
        .put_directory(vec![
            DirEntry::from_cid("shared.txt", &file_cid).with_size(size)
        ])
        .await?;
    let hashes: HashSet<_> = source.keys().into_iter().collect();
    assert!(hashes.len() >= 2);
    for hash in &hashes {
        let bytes = source.get(hash).await?.unwrap();
        tokio::try_join!(alice_client.upload(&bytes), bob_client.upload(&bytes))?;
    }
    assert_eq!(store.router().writable_stats()?.count, hashes.len());
    for writer in [&alice_client, &bob_client] {
        assert!(writer
            .unconfirmed_owners_on_server(&url, &hashes)
            .await?
            .is_empty());
    }

    let http = reqwest::Client::new();
    for hash in &hashes {
        let hex = hex::encode(hash);
        http.delete(format!("{url}/{hex}"))
            .header("Authorization", delete_auth(&alice, &hex)?)
            .send()
            .await?
            .error_for_status()?;
    }
    assert_eq!(
        alice_client
            .unconfirmed_owners_on_server(&url, &hashes)
            .await?,
        hashes
    );
    assert!(bob_client
        .unconfirmed_owners_on_server(&url, &hashes)
        .await?
        .is_empty());
    let disposable = b"cache eviction witness";
    store.put_cached_blob(disposable)?;
    assert!(store.make_room_for_cached_blob(capacity)? > 0);
    assert!(!store.blob_exists(&sha256(disposable))?);

    let _ = stop.send(());
    task.await??;
    drop(store);

    // Reopen the store and restore through a cold HTTP server and a fresh client.
    let reopened = Arc::new(open_store()?);
    let (port, server) = crate::server::tests::spawn_test_server(reopened).await?;
    let url = format!("http://127.0.0.1:{port}");
    let bob_client = BlossomClient::new_empty(bob).with_servers(vec![url.clone()]);
    assert!(bob_client
        .unconfirmed_owners_on_server(&url, &hashes)
        .await?
        .is_empty());
    let restored = Arc::new(MemoryStore::new());
    for hash in &hashes {
        let bytes = bob_client.download(&hex::encode(hash)).await?;
        assert_eq!(sha256(&bytes), *hash);
        restored.put(*hash, bytes).await?;
    }
    let reader = HashTree::new(HashTreeConfig::new(restored));
    let entry = reader.resolve(&root, "shared.txt").await?.unwrap();
    assert_eq!(reader.get(&entry, None).await?.unwrap(), file);
    server.abort();
    Ok(())
}
