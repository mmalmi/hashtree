#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
rust_dir="$(cd "${script_dir}/.." && pwd)"
core_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-core/Cargo.toml")"
: "${core_version:?missing hashtree-core package version}"
config_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-config/Cargo.toml")"
: "${config_version:?missing hashtree-config package version}"
fs_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-fs/Cargo.toml")"
: "${fs_version:?missing hashtree-fs package version}"
resolver_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-resolver/Cargo.toml")"
: "${resolver_version:?missing hashtree-resolver package version}"
client_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-client/Cargo.toml")"
: "${client_version:?missing hashtree-client package version}"
index_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-index/Cargo.toml")"
: "${index_version:?missing hashtree-index package version}"
collection_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-collection/Cargo.toml")"
: "${collection_version:?missing hashtree-collection package version}"
nostr_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-nostr/Cargo.toml")"
: "${nostr_version:?missing hashtree-nostr package version}"
nostr_pubsub_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-nostr-pubsub/Cargo.toml")"
: "${nostr_pubsub_version:?missing hashtree-nostr-pubsub package version}"
git_remote_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/git-remote-htree/Cargo.toml")"
: "${git_remote_version:?missing git-remote-htree package version}"
blossom_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-blossom/Cargo.toml")"
: "${blossom_version:?missing hashtree-blossom package version}"
lmdb_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/crates/hashtree-lmdb/Cargo.toml")"
: "${lmdb_version:?missing hashtree-lmdb package version}"
lmdb_master_sys_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/vendor/lmdb-master-sys/Cargo.toml")"
: "${lmdb_master_sys_version:?missing hashtree-lmdb-master-sys package version}"
heed_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/vendor/heed/Cargo.toml")"
: "${heed_version:?missing hashtree-heed package version}"
social_graph_heed_version="$(awk -F '"' '/^version = / { print $2; exit }' "${rust_dir}/vendor/nostr-social-graph-heed/Cargo.toml")"
: "${social_graph_heed_version:?missing hashtree-nostr-social-graph-heed package version}"

assert_one_lmdb_implementation() {
    local tree_file=$1
    local scope=$2
    local sys_packages
    local heed_packages
    local social_graph_packages

    sys_packages="$(
        awk '$1 ~ /lmdb.*-sys$/ { print $1 " " $2 }' "$tree_file" |
            sort -u
    )"
    heed_packages="$(
        awk '$1 == "heed" || $1 == "hashtree-heed" { print $1 " " $2 }' "$tree_file" |
            sort -u
    )"
    social_graph_packages="$(
        awk '$1 == "nostr-social-graph-heed" || $1 == "hashtree-nostr-social-graph-heed" {
            print $1 " " $2
        }' "$tree_file" |
            sort -u
    )"

    if [[ "$sys_packages" != "hashtree-lmdb-master-sys v${lmdb_master_sys_version}" ]]; then
        echo "${scope} must resolve exactly one hardened native LMDB package; found:" >&2
        printf '%s\n' "${sys_packages:-<none>}" >&2
        return 1
    fi
    if [[ "$heed_packages" != "hashtree-heed v${heed_version}" ]]; then
        echo "${scope} must resolve exactly one heed wrapper; found:" >&2
        printf '%s\n' "${heed_packages:-<none>}" >&2
        return 1
    fi
    if [[ "$social_graph_packages" != \
        "hashtree-nostr-social-graph-heed v${social_graph_heed_version}" ]]; then
        echo "${scope} resolved an unexpected social-graph LMDB adapter:" >&2
        printf '%s\n' "${social_graph_packages:-<none>}" >&2
        return 1
    fi
}

cd "$rust_dir"

workspace_tree="$(mktemp "${TMPDIR:-/tmp}/hashtree-workspace-lmdb-tree.XXXXXX")"
downstream_dir="$(mktemp -d "${TMPDIR:-/tmp}/hashtree-downstream-lmdb.XXXXXX")"
downstream_dir="$(cd "$downstream_dir" && pwd -P)"
cleanup() {
    rm -f -- "$workspace_tree"
    rm -rf -- "$downstream_dir"
}
trap cleanup EXIT

cargo tree --workspace --locked --prefix none >"$workspace_tree"
assert_one_lmdb_implementation "$workspace_tree" "workspace"

# Package the unpublished dependency set together, then link a consumer only
# against the extracted `.crate` contents. The local patches stand in for the
# same ordered crates.io releases while retaining Cargo's normalized publish
# manifests and package file selection.
package_target="$downstream_dir/package-target"
CARGO_TARGET_DIR="$package_target" cargo package \
    --locked \
    --allow-dirty \
    --no-verify \
    -p hashtree-lmdb-master-sys \
    -p hashtree-heed \
    -p hashtree-nostr-social-graph-heed \
    -p hashtree-config \
    -p hashtree-core \
    -p hashtree-lmdb \
    -p hashtree-fs \
    -p hashtree-blossom \
    -p hashtree-resolver \
    -p hashtree-client \
    -p hashtree-index \
    -p hashtree-collection \
    -p hashtree-nostr \
    -p hashtree-nostr-pubsub \
    -p git-remote-htree

package_dir="$downstream_dir/packages"
mkdir -p "$package_dir"
for archive in \
    "hashtree-lmdb-master-sys-${lmdb_master_sys_version}.crate" \
    "hashtree-heed-${heed_version}.crate" \
    "hashtree-nostr-social-graph-heed-${social_graph_heed_version}.crate" \
    "hashtree-config-${config_version}.crate" \
    "hashtree-core-${core_version}.crate" \
    "hashtree-lmdb-${lmdb_version}.crate" \
    "hashtree-fs-${fs_version}.crate" \
    "hashtree-blossom-${blossom_version}.crate" \
    "hashtree-resolver-${resolver_version}.crate" \
    "hashtree-client-${client_version}.crate" \
    "hashtree-index-${index_version}.crate" \
    "hashtree-collection-${collection_version}.crate" \
    "hashtree-nostr-${nostr_version}.crate" \
    "hashtree-nostr-pubsub-${nostr_pubsub_version}.crate" \
    "git-remote-htree-${git_remote_version}.crate"
do
    test -f "$package_target/package/$archive"
    tar -xzf "$package_target/package/$archive" -C "$package_dir"
done

mkdir -p "$downstream_dir/src"
cat >"$downstream_dir/Cargo.toml" <<EOF
[package]
name = "hashtree-unified-lmdb-downstream"
version = "0.0.0"
edition = "2021"
publish = false

[dependencies]
hashtree-lmdb = { path = "${package_dir}/hashtree-lmdb-${lmdb_version}" }
heed = { package = "hashtree-heed", path = "${package_dir}/hashtree-heed-${heed_version}" }
nostr-social-graph-heed = { package = "hashtree-nostr-social-graph-heed", path = "${package_dir}/hashtree-nostr-social-graph-heed-${social_graph_heed_version}" }
git-remote-htree = { path = "${package_dir}/git-remote-htree-${git_remote_version}" }

[patch.crates-io]
hashtree-blossom = { path = "${package_dir}/hashtree-blossom-${blossom_version}" }
hashtree-client = { path = "${package_dir}/hashtree-client-${client_version}" }
hashtree-collection = { path = "${package_dir}/hashtree-collection-${collection_version}" }
hashtree-config = { path = "${package_dir}/hashtree-config-${config_version}" }
hashtree-core = { path = "${package_dir}/hashtree-core-${core_version}" }
hashtree-fs = { path = "${package_dir}/hashtree-fs-${fs_version}" }
hashtree-heed = { path = "${package_dir}/hashtree-heed-${heed_version}" }
hashtree-index = { path = "${package_dir}/hashtree-index-${index_version}" }
hashtree-lmdb = { path = "${package_dir}/hashtree-lmdb-${lmdb_version}" }
hashtree-lmdb-master-sys = { path = "${package_dir}/hashtree-lmdb-master-sys-${lmdb_master_sys_version}" }
hashtree-nostr = { path = "${package_dir}/hashtree-nostr-${nostr_version}" }
hashtree-nostr-pubsub = { path = "${package_dir}/hashtree-nostr-pubsub-${nostr_pubsub_version}" }
hashtree-resolver = { path = "${package_dir}/hashtree-resolver-${resolver_version}" }
EOF
cat >"$downstream_dir/src/main.rs" <<'EOF'
use hashtree_lmdb::LmdbBlobStore;
use nostr_social_graph_heed::HeedSocialGraph;

const ROOT: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args().nth(1).ok_or("missing runtime directory")?;

    let direct_path = std::path::Path::new(&root).join("direct-heed");
    std::fs::create_dir_all(&direct_path)?;
    let mut options = heed::EnvOpenOptions::new();
    options.map_size(16 * 1024 * 1024).max_dbs(1);
    let direct_env = unsafe { options.open(&direct_path)? };
    drop(direct_env);

    let graph = HeedSocialGraph::open(
        std::path::Path::new(&root).join("social-graph"),
        ROOT,
    )?;
    drop(graph);

    let store = LmdbBlobStore::new(std::path::Path::new(&root).join("blobs"))?;
    drop(store);
    let _generated_key = git_remote_htree::generate_secret_key();
    Ok(())
}
EOF

downstream_tree="$downstream_dir/dependency-tree.txt"
cargo tree --manifest-path "$downstream_dir/Cargo.toml" --prefix none >"$downstream_tree"
assert_one_lmdb_implementation "$downstream_tree" "downstream"
for extracted_package in \
    "$package_dir/hashtree-lmdb-master-sys-${lmdb_master_sys_version}" \
    "$package_dir/hashtree-heed-${heed_version}" \
    "$package_dir/hashtree-nostr-social-graph-heed-${social_graph_heed_version}" \
    "$package_dir/hashtree-core-${core_version}" \
    "$package_dir/hashtree-lmdb-${lmdb_version}" \
    "$package_dir/hashtree-blossom-${blossom_version}" \
    "$package_dir/git-remote-htree-${git_remote_version}"
do
    grep -F "($extracted_package)" "$downstream_tree" >/dev/null
done

downstream_target="${CARGO_TARGET_DIR:-$rust_dir/target}/unified-lmdb-downstream"
cargo build --manifest-path "$downstream_dir/Cargo.toml" \
    --locked \
    --target-dir "$downstream_target"

runtime_dir="$downstream_dir/runtime"
mkdir -p "$runtime_dir"
"$downstream_target/debug/hashtree-unified-lmdb-downstream" "$runtime_dir"

echo "unified LMDB workspace and downstream link checks passed"
