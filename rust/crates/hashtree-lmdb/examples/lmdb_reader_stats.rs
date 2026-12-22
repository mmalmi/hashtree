use hashtree_lmdb::{ExternalBlobOptions, LmdbBlobReader};
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    if !(args.len() == 2 || args.len() == 3) {
        return Err("usage: lmdb_reader_stats LMDB_DIR [EXTERNAL_DIR]".into());
    }
    let external = args.get(2).map(|path| ExternalBlobOptions {
        base_path: PathBuf::from(path),
        min_bytes: 1,
        sync: false,
        pack_target_bytes: None,
    });
    let reader = LmdbBlobReader::open(&args[1], external)?;
    let stats = reader.stats()?;
    let (blob_entries, metadata_entries) = reader.database_entry_counts()?;
    println!("counter_count={}", stats.count);
    println!("counter_total_bytes={}", stats.total_bytes);
    println!("blob_entries={blob_entries}");
    println!("metadata_entries={metadata_entries}");
    if args.len() == 3 {
        let audit = reader.audit_external_packs()?;
        println!("packed_blobs={}", audit.packed_blobs);
        println!("loose_external_blobs={}", audit.loose_external_blobs);
        println!("inline_blobs={}", audit.inline_blobs);
        println!("live_pack_files={}", audit.live_pack_files);
        println!("live_pack_bytes_on_disk={}", audit.live_pack_bytes_on_disk);
        println!(
            "live_pack_referenced_bytes={}",
            audit.live_pack_referenced_bytes
        );
        println!("unreferenced_pack_files={}", audit.unreferenced_pack_files);
        println!("unreferenced_pack_bytes={}", audit.unreferenced_pack_bytes);
    }
    Ok(())
}
