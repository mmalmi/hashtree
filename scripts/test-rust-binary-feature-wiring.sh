#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root"

grep -F 'default = ["lmdb", "git-remote-wrapper"]' rust/crates/hashtree-cli/Cargo.toml >/dev/null
grep -F 'fips-webrtc = ["hashtree-fips-transport/webrtc-endpoint"]' rust/crates/hashtree-cli/Cargo.toml >/dev/null
grep -F 'build_release_artifacts.sh' rust/scripts/release_to_htree.sh >/dev/null
grep -F 'build_linux_target_with_docker "$target"' rust/scripts/build_release_artifacts.sh >/dev/null
grep -F 'write_release_bootstrap_installer.sh' rust/scripts/release_to_htree.sh >/dev/null
grep -F 'bind_release_components.py' rust/scripts/release_to_htree.sh >/dev/null
if grep -F 'write_signed_release_checksums.sh' rust/scripts/release_to_htree.sh >/dev/null; then
    echo "local release must not publish legacy signed checksums" >&2
    exit 1
fi
if grep -F 'SHA256SUMS' rust/scripts/write_release_bootstrap_installer.sh >/dev/null; then
    echo "release bootstrap must not depend on legacy checksum manifests" >&2
    exit 1
fi
grep -F -- '--device /dev/fuse' rust/scripts/run_fuse_smoke_in_docker.sh >/dev/null
grep -F 'cargo test --locked -p hashtree-cli --features fuse --test fuse_mount_smoke -- --nocapture' rust/scripts/run_fuse_smoke_in_docker.sh >/dev/null

echo "Rust binary feature wiring checks passed."
