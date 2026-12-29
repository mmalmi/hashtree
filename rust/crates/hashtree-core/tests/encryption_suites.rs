#![allow(deprecated)]
use hashtree_core::encryption::{decrypt_object, encrypt_object, EncryptionMode, ObjectKey};
use hashtree_core::{crypto, sha256};

#[test]
fn legacy_and_versioned_chk_preserve_ciphertext() {
    let (legacy, old_key) = crypto::encrypt_chk(b"hello").unwrap();
    let (versioned, key) = encrypt_object(b"hello", EncryptionMode::ChkV1).unwrap();
    assert_eq!(legacy, versioned);
    assert_eq!(key.as_bytes()[0], 1);
    assert_eq!(&key.as_bytes()[1..], &old_key);
    assert_eq!(
        decrypt_object(&legacy, &ObjectKey::from(old_key)).unwrap(),
        b"hello"
    );
    assert_eq!(decrypt_object(&versioned, &key).unwrap(), b"hello");
}

#[test]
fn random_suite_matches_published_vector_and_randomizes_new_writes() {
    let key = ObjectKey::from_bytes(&[2; 33]).unwrap();
    let bytes =
        hex::decode("000102030405060708090a0b216d8e96be582844fc3a4e2a23eecfbe1a29cd5b6b").unwrap();
    assert_eq!(decrypt_object(&bytes, &key).unwrap(), b"hello");
    assert_eq!(
        hex::encode(sha256(&bytes)),
        "819b3a52aa2550b762399299892a6b613b7071c57d95787a1915310afd50fc7b"
    );
    let (a, ka) = encrypt_object(b"hello", EncryptionMode::RndV1).unwrap();
    let (b, kb) = encrypt_object(b"hello", EncryptionMode::RndV1).unwrap();
    assert_ne!(a, b);
    assert_ne!(ka, kb);
    assert_eq!(decrypt_object(&a, &ka).unwrap(), b"hello");
    let mut bad = a;
    bad[12] ^= 1;
    assert!(decrypt_object(&bad, &ka).is_err());
}

#[test]
fn invalid_keys_never_fall_back_to_plaintext_or_chk() {
    for len in [0, 1, 31, 34, 64] {
        assert!(ObjectKey::from_bytes(&vec![1; len]).is_err());
    }
    for suite in [0, 5, 255] {
        let mut key = [1; 33];
        key[0] = suite;
        assert!(ObjectKey::from_bytes(&key).is_err());
    }
}

#[test]
fn compressed_suites_match_published_spec_vectors_and_enforce_bounds() {
    use hashtree_core::encryption::{
        decrypt_object_with_expected_size, encrypt_leaf_object, MAX_COMPRESSED_CHUNK_OUTPUT,
    };

    let expected = b"hello hello hello hello hello hello hello hello";

    // chk-deflate-v1 (suite 03)
    let chk_key =
        ObjectKey::from_hex("033b5a6262aa129244644e8ce77744dd42d99838642cb52d5e2c3efe0761db9ab7")
            .unwrap();
    assert_eq!(chk_key.mode(), EncryptionMode::ChkDeflateV1);
    let chk_ct = hex::decode("979b95402c9eb35316c7a5173276f6d55b2f4b37d8ba7b9857b583").unwrap();
    assert_eq!(
        hex::encode(sha256(&chk_ct)),
        "27021ef9ccaa078474c567a01dcf8ef659c3c0ff73460766379124a7f87a93df"
    );
    assert_eq!(
        decrypt_object_with_expected_size(&chk_ct, &chk_key, Some(expected.len() as u64)).unwrap(),
        expected
    );
    assert_eq!(decrypt_object(&chk_ct, &chk_key).unwrap(), expected);

    // rnd-deflate-v1 (suite 04)
    let rnd_key = ObjectKey::from_bytes(&[4; 33]).unwrap();
    assert_eq!(rnd_key.mode(), EncryptionMode::RndDeflateV1);
    let rnd_ct = hex::decode(
        "000102030405060708090a0bf0ccdeb85d379ab8c1a33824d3ba52af95a8aeec6a0ef8a5d1727a",
    )
    .unwrap();
    assert_eq!(
        hex::encode(sha256(&rnd_ct)),
        "d47e504f66cbf9a115898a27629771b9485e03b108e91a1881f0e4b818b4ef55"
    );
    assert_eq!(
        decrypt_object_with_expected_size(&rnd_ct, &rnd_key, Some(expected.len() as u64)).unwrap(),
        expected
    );

    // Declared length mismatch & over-cap rejection
    assert!(
        decrypt_object_with_expected_size(&chk_ct, &chk_key, Some(expected.len() as u64 - 1))
            .is_err()
    );
    assert!(
        decrypt_object_with_expected_size(&chk_ct, &chk_key, Some(expected.len() as u64 + 1))
            .is_err()
    );
    assert!(decrypt_object_with_expected_size(
        &chk_ct,
        &chk_key,
        Some(MAX_COMPRESSED_CHUNK_OUTPUT as u64 + 1),
    )
    .is_err());

    // Trailing byte after valid DEFLATE EOS must be rejected
    let mut deflated_with_trailing = hex::decode("cb48cdc9c957c820960400").unwrap();
    deflated_with_trailing.push(0x00);
    let (bad_ct, bad_raw) = crypto::encrypt_chk(&deflated_with_trailing).unwrap();
    let mut bad_key_bytes = [0u8; 33];
    bad_key_bytes[0] = 3;
    bad_key_bytes[1..].copy_from_slice(&bad_raw);
    let bad_key = ObjectKey::from_bytes(&bad_key_bytes).unwrap();
    assert!(decrypt_object(&bad_ct, &bad_key).is_err());

    // Leaf writer policy: tiny & incompressible fall back to ChkV1; compressible >= 2 KiB uses ChkDeflateV1
    let tiny = b"hello hello hello hello";
    let (_, tiny_key) = encrypt_leaf_object(tiny, EncryptionMode::ChkV1, true).unwrap();
    assert_eq!(tiny_key.mode(), EncryptionMode::ChkV1);

    let compressible = "const modulePayload = 'compressible javascript bundle';\n"
        .repeat(200)
        .into_bytes();
    let (comp_ct, comp_key) =
        encrypt_leaf_object(&compressible, EncryptionMode::ChkV1, true).unwrap();
    assert_eq!(comp_key.mode(), EncryptionMode::ChkDeflateV1);
    assert!(comp_ct.len() * 8 <= compressible.len() * 7 + 16);
    assert_eq!(
        decrypt_object_with_expected_size(&comp_ct, &comp_key, Some(compressible.len() as u64))
            .unwrap(),
        compressible
    );

    // Pseudo-random incompressible 8 KiB chunk must fall back to ChkV1
    let mut state = 0x1234_5678_9abc_def0u64;
    let incompressible: Vec<u8> = (0..8192)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 56) as u8
        })
        .collect();
    let (_, incomp_key) =
        encrypt_leaf_object(&incompressible, EncryptionMode::ChkV1, true).unwrap();
    assert_eq!(incomp_key.mode(), EncryptionMode::ChkV1);

    // Explicit RndV1 + compress uses RndDeflateV1 on compressible leaves, and 32-byte link secret is rejected
    let (rnd_comp_ct, rnd_comp_key) =
        encrypt_leaf_object(&compressible, EncryptionMode::RndV1, true).unwrap();
    assert_eq!(rnd_comp_key.mode(), EncryptionMode::RndDeflateV1);
    assert_eq!(
        decrypt_object(&rnd_comp_ct, &rnd_comp_key).unwrap(),
        compressible
    );
    assert!(hashtree_core::mask_object_key(&comp_key, &[7; 32]).is_err());
    assert!(hashtree_core::mask_object_key(&rnd_comp_key, &[7; 32]).is_err());
}

#[tokio::test]
async fn compressed_tree_keeps_manifests_uncompressed_and_supports_ranges_and_streams() {
    use futures::TryStreamExt;
    use hashtree_core::{
        decode_tree_node_by_cid, encode_tree_node, tree_walk::WalkContext, Cid, DirEntry, HashTree,
        HashTreeConfig, Link, LinkType, MemoryStore, TreeNode,
    };
    use std::sync::Arc;

    let store = Arc::new(MemoryStore::new());
    let writer = HashTree::new(HashTreeConfig::new(store.clone()).with_chunk_size(4096))
        .with_compression(true);
    let reader = HashTree::new(HashTreeConfig::new(store.clone()));

    let payload = "export const bundle = 'repeated text for compression';\n"
        .repeat(300)
        .into_bytes();
    let (file_cid, size) = writer.put(&payload).await.unwrap();
    assert_eq!(size, payload.len() as u64);
    // File manifest node itself MUST remain uncompressed ChkV1
    assert_eq!(file_cid.key.unwrap().mode(), EncryptionMode::ChkV1);
    let file_node = decode_tree_node_by_cid(
        &file_cid,
        reader.get_blob(&file_cid.hash).await.unwrap().unwrap(),
    )
    .unwrap()
    .unwrap();
    assert!(file_node.links.len() > 1);
    for link in &file_node.links {
        let expected_mode = if link.size >= 2048 {
            EncryptionMode::ChkDeflateV1
        } else {
            EncryptionMode::ChkV1
        };
        assert_eq!(link.key.unwrap().mode(), expected_mode);
        if expected_mode == EncryptionMode::ChkDeflateV1 {
            assert!(WalkContext::FileChunk(link.size).is_literal_file_chunk(
                &Cid {
                    hash: link.hash,
                    key: link.key
                },
                10,
            ));
        }
    }

    assert_eq!(reader.get(&file_cid, None).await.unwrap().unwrap(), payload);
    assert_eq!(
        reader
            .read_file_range_cid(&file_cid, 123, Some(5000))
            .await
            .unwrap()
            .unwrap(),
        payload[123..5000]
    );
    let streamed: Vec<Vec<u8>> = reader.get_stream(&file_cid).try_collect().await.unwrap();
    assert_eq!(streamed.concat(), payload);

    // Single-chunk compressed file root (parentless nhash) + directory manifest stays ChkV1
    let single_payload = "single chunk compressible payload\n"
        .repeat(100)
        .into_bytes();
    let (single_cid, single_size) = writer.put(&single_payload).await.unwrap();
    assert_eq!(single_cid.key.unwrap().mode(), EncryptionMode::ChkDeflateV1);
    assert_eq!(
        reader.get(&single_cid, None).await.unwrap().unwrap(),
        single_payload
    );
    assert_eq!(reader.get_size_cid(&single_cid).await.unwrap(), single_size);
    assert_eq!(
        decode_tree_node_by_cid(
            &single_cid,
            reader.get_blob(&single_cid.hash).await.unwrap().unwrap(),
        )
        .unwrap(),
        None
    );

    let root = writer
        .put_directory(vec![
            DirEntry::from_cid("multi.js", &file_cid)
                .with_size(size)
                .with_link_type(LinkType::File),
            DirEntry::from_cid("single.js", &single_cid).with_size(single_size),
        ])
        .await
        .unwrap();
    assert_eq!(root.key.unwrap().mode(), EncryptionMode::ChkV1);
    let resolved = reader.resolve(&root, "single.js").await.unwrap().unwrap();
    assert_eq!(
        reader.get(&resolved, None).await.unwrap().unwrap(),
        single_payload
    );

    // Compressed key on a non-Blob link MUST be rejected by codec
    let bad_node = TreeNode::dir(vec![Link {
        hash: [1u8; 32],
        name: Some("dir".into()),
        size: 0,
        key: single_cid.key,
        link_type: LinkType::Dir,
        meta: None,
    }]);
    assert!(encode_tree_node(&bad_node).is_err());
}

#[tokio::test]
async fn all_suites_and_legacy_data_work_through_default_tree_readers() {
    use futures::TryStreamExt;
    use hashtree_core::{
        nhash_decode, nhash_encode_full, DirEntry, HashTree, HashTreeConfig, LinkType, MemoryStore,
        NHashData,
    };
    use std::sync::Arc;
    let store = Arc::new(MemoryStore::new());
    let reader = HashTree::new(HashTreeConfig::new(store.clone()).with_max_links(2));
    let data = b"A file spanning several chunks.";
    let mut entries = Vec::new();
    for (i, mode) in [
        EncryptionMode::LegacyChk,
        EncryptionMode::ChkV1,
        EncryptionMode::RndV1,
    ]
    .into_iter()
    .enumerate()
    {
        let writer = HashTree::new(
            HashTreeConfig::new(store.clone())
                .with_chunk_size(7)
                .with_max_links(2),
        )
        .with_encryption_mode(mode);
        let (cid, size) = writer.put(data).await.unwrap();
        assert_eq!(cid.key.unwrap().mode(), mode);
        assert_eq!(reader.get(&cid, None).await.unwrap().unwrap(), data);
        assert_eq!(
            reader
                .read_file_range_cid(&cid, 5, Some(23))
                .await
                .unwrap()
                .unwrap(),
            data[5..23]
        );
        let chunks: Vec<Vec<u8>> = reader.get_stream(&cid).try_collect().await.unwrap();
        assert_eq!(chunks.concat(), data);
        let reference = NHashData {
            hash: cid.hash,
            decrypt_key: cid.key,
        };
        assert_eq!(
            nhash_decode(&nhash_encode_full(&reference).unwrap()).unwrap(),
            reference
        );
        let (streamed, _) = writer
            .put_stream(futures::io::Cursor::new(data))
            .await
            .unwrap();
        assert_eq!(streamed.key.unwrap().mode(), mode);
        assert_eq!(reader.get(&streamed, None).await.unwrap().unwrap(), data);
        entries.push(
            DirEntry::from_cid(i.to_string(), &cid)
                .with_size(size)
                .with_link_type(LinkType::File),
        );
    }
    let public = HashTree::new(HashTreeConfig::new(store.clone()).public());
    let (plain, size) = public.put(data).await.unwrap();
    entries.push(DirEntry::from_cid("plain", &plain).with_size(size));
    let root = reader.put_directory(entries.clone()).await.unwrap();
    assert_eq!(root.key.unwrap().mode(), EncryptionMode::ChkV1);
    for entry in reader.list_directory(&root).await.unwrap() {
        assert_eq!(
            reader
                .get(
                    &hashtree_core::Cid {
                        hash: entry.hash,
                        key: entry.key
                    },
                    None
                )
                .await
                .unwrap()
                .unwrap(),
            data
        );
    }
    let random =
        HashTree::new(HashTreeConfig::new(store)).with_encryption_mode(EncryptionMode::RndV1);
    let root = random.put_directory(entries).await.unwrap();
    let edited = reader
        .set_entry(&root, &[], "added", &plain, size, LinkType::Blob)
        .await
        .unwrap();
    assert_eq!(edited.key.unwrap().mode(), EncryptionMode::RndV1);
}

#[test]
fn versioned_keys_do_not_enable_legacy_plaintext_fallback() {
    use hashtree_core::{decode_tree_node_by_cid, encode_and_hash, xor_key_bytes, Cid, TreeNode};
    let (bytes, hash) = encode_and_hash(&TreeNode::dir(vec![])).unwrap();
    for mode in [EncryptionMode::ChkV1, EncryptionMode::RndV1] {
        let (_, key) = encrypt_object(b"hello", mode).unwrap();
        assert!(decode_tree_node_by_cid(&Cid::encrypted(hash, key), bytes.clone()).is_err());
        let secret = [7; 33];
        let masked = xor_key_bytes(key.as_bytes(), &secret).unwrap();
        assert_eq!(xor_key_bytes(&masked, &secret).unwrap(), key.as_bytes());
        assert!(xor_key_bytes(key.as_bytes(), &[7; 32]).is_err());
    }
}

#[tokio::test]
async fn mixed_chunks_are_independently_readable_under_plain_and_encrypted_roots() {
    use futures::TryStreamExt;
    use hashtree_core::{encode_and_hash, HashTree, HashTreeConfig, Link, MemoryStore, TreeNode};
    use std::sync::Arc;
    let store = Arc::new(MemoryStore::new());
    let reader = HashTree::new(HashTreeConfig::new(store.clone()));
    let plain = HashTree::new(HashTreeConfig::new(store.clone()).public());
    let raw_reader = hashtree_core::reader::TreeReader::new(store.clone());
    let mut links = Vec::new();
    for (i, mode) in [
        None,
        Some(EncryptionMode::LegacyChk),
        Some(EncryptionMode::ChkV1),
        Some(EncryptionMode::RndV1),
    ]
    .into_iter()
    .enumerate()
    {
        let part = [i as u8; 2];
        let (cid, size) = match mode {
            Some(mode) => HashTree::new(HashTreeConfig::new(store.clone()))
                .with_encryption_mode(mode)
                .put(&part)
                .await
                .unwrap(),
            None => plain.put(&part).await.unwrap(),
        };
        let mut link = Link::new(cid.hash).with_size(size);
        link.key = cid.key;
        links.push(link);
    }
    let (manifest, _) = encode_and_hash(&TreeNode::file(links)).unwrap();
    let expected = [0, 0, 1, 1, 2, 2, 3, 3];
    for writer in [&reader, &plain] {
        let (cid, _) = writer.put(&manifest).await.unwrap();
        assert_eq!(reader.get(&cid, None).await.unwrap().unwrap(), expected);
        assert_eq!(raw_reader.get(&cid).await.unwrap().unwrap(), expected);
        assert_eq!(
            reader
                .read_file_range_cid(&cid, 1, Some(7))
                .await
                .unwrap()
                .unwrap(),
            expected[1..7]
        );
        let chunks: Vec<Vec<u8>> = reader.get_stream(&cid).try_collect().await.unwrap();
        assert_eq!(chunks.concat(), expected);
    }
}
