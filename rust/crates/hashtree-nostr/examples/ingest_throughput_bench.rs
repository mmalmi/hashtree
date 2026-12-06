use std::sync::{Arc, Mutex};
use std::time::Instant;

use hashtree_core::{sha256, MemoryStore, Store};
use hashtree_nostr::{NostrAppendPhase, NostrEventStore, NostrEventStoreOptions, StoredNostrEvent};

fn make_event(seq: usize, author_count: usize) -> StoredNostrEvent {
    let author_idx = seq % author_count;
    let pubkey = format!(
        "{:064x}",
        (author_idx as u128).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x1234_5678
    );
    let created_at = 1_780_000_000u64 + (seq as u64) * 3;
    let kind: u32 = match seq % 20 {
        0 => 0,
        1 => 30023,
        2 | 3 => 6,
        4 | 5 | 6 => 7,
        _ => 1,
    };
    let mut tags = Vec::with_capacity(6);
    if kind == 30023 {
        tags.push(vec!["d".to_string(), format!("slug-{}", seq % 64)]);
    }
    let target_p = format!(
        "{:064x}",
        ((seq.wrapping_mul(7) + 13) % (author_count * 4)) as u128 + 1
    );
    let target_e = format!("{:064x}", (seq.wrapping_mul(31) + 101) as u128);
    tags.push(vec!["p".to_string(), target_p]);
    tags.push(vec!["e".to_string(), target_e]);
    tags.push(vec!["t".to_string(), format!("topic{}", seq % 512)]);
    tags.push(vec!["t".to_string(), format!("lang{}", seq % 32)]);
    if seq % 2 == 0 {
        tags.push(vec!["t".to_string(), format!("tag{}", seq % 4096)]);
        tags.push(vec![
            "p".to_string(),
            format!("{:064x}", ((seq * 11) % 2048) as u128 + 1),
        ]);
    }
    let content = format!(
        "deterministic benchmark note #{seq} from author {author_idx} covering hashtree btree merge throughput"
    );
    let payload = serde_json::to_string(&(0u8, &pubkey, created_at, kind, &tags, &content))
        .expect("serialize canonical nostr payload");
    let id = hex::encode(sha256(payload.as_bytes()));
    let sig = format!(
        "{:064x}{:064x}",
        seq as u128 + 1,
        (seq as u128).wrapping_mul(3) + 7
    );
    StoredNostrEvent {
        id,
        pubkey,
        created_at,
        kind,
        tags,
        content,
        sig,
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base_count: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(40_000);
    let batch1_count: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let batch2_count: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(40_000);
    let author_count = 512usize;

    let gen_started = Instant::now();
    let base_events: Vec<StoredNostrEvent> = (0..base_count)
        .map(|i| make_event(i, author_count))
        .collect();
    let batch1_events: Vec<StoredNostrEvent> = (base_count..base_count + batch1_count)
        .map(|i| make_event(i, author_count))
        .collect();
    let batch2_events: Vec<StoredNostrEvent> = (base_count + batch1_count
        ..base_count + batch1_count + batch2_count)
        .map(|i| make_event(i, author_count))
        .collect();
    println!(
        "Generated {} + {} + {} events in {:.2}s",
        base_count,
        batch1_count,
        batch2_count,
        gen_started.elapsed().as_secs_f64()
    );

    let store = Arc::new(MemoryStore::new());
    let writer = NostrEventStore::with_options(
        Arc::clone(&store),
        NostrEventStoreOptions {
            index_commit_batch_size: Some(131_072),
            btree_update_concurrency: Some(16),
            ..Default::default()
        },
    )
    .with_index_read_concurrency(16)
    .with_index_write_buffer_bytes(512 * 1024 * 1024);

    let t0 = Instant::now();
    let base_report = writer
        .build_with_superseded_nodes(None, base_events)
        .await
        .expect("build base");
    let base_elapsed = t0.elapsed().as_secs_f64();
    let base_root = base_report.root.expect("base root");
    let stats_base = store.stats().await;
    println!(
        "BASE ({base_count} ev): {:.3}s ({:.1} ev/s) blobs={} bytes={} root={}:{}",
        base_elapsed,
        base_count as f64 / base_elapsed,
        stats_base.count,
        stats_base.bytes,
        hex::encode(base_root.hash),
        base_root.key.map(|k| k.to_hex()).unwrap_or_default()
    );

    let mut current_root = base_root;
    for (label, batch) in [("APPEND_10K", batch1_events), ("APPEND_40K", batch2_events)] {
        let count = batch.len();
        let before_stats = store.stats().await;
        let phases: Arc<Mutex<Vec<(String, f64)>>> = Arc::new(Mutex::new(Vec::new()));
        let t_start = Instant::now();
        let phases_cb = Arc::clone(&phases);
        let observer = move |p: hashtree_nostr::NostrAppendProgress| {
            let name = match p.phase {
                NostrAppendPhase::Collection(c) => format!("Collection({c:?})"),
                other => format!("{other:?}"),
            };
            phases_cb
                .lock()
                .unwrap()
                .push((name, t_start.elapsed().as_secs_f64() * 1000.0));
        };
        let report = writer
            .build_with_superseded_nodes_and_observer(Some(&current_root), batch, Some(&observer))
            .await
            .expect("append batch");
        let elapsed = t_start.elapsed().as_secs_f64();
        let after_stats = store.stats().await;
        let new_blobs = after_stats.count - before_stats.count;
        let new_bytes = after_stats.bytes - before_stats.bytes;
        current_root = report.root.expect("append root");
        println!(
            "{label} ({count} ev): {:.3}s ({:.1} ev/s) new_blobs={} ({:.1} blobs/s) new_bytes={:.2} MiB superseded={} root={}:{}",
            elapsed,
            count as f64 / elapsed,
            new_blobs,
            new_blobs as f64 / elapsed,
            new_bytes as f64 / (1024.0 * 1024.0),
            report.superseded_nodes.len(),
            hex::encode(current_root.hash),
            current_root.key.map(|k| k.to_hex()).unwrap_or_default()
        );
        let log = phases.lock().unwrap();
        for w in log.windows(2) {
            let dt = w[1].1 - w[0].1;
            if dt >= 5.0 {
                println!("  {:42} {:8.1} ms", w[0].0, dt);
            }
        }
        if let Some(last) = log.last() {
            println!("  {:42} {:8.1} ms", last.0, elapsed * 1000.0 - last.1);
        }
    }
}
