#!/bin/bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUST_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

cli_tree="$(cd "${RUST_DIR}" && cargo tree -p hashtree-cli -e features)"
cli_webrtc_tree="$(cd "${RUST_DIR}" && cargo tree -p hashtree-cli --features fips-webrtc -e features)"
cli_fuse_tree="$(cd "${RUST_DIR}" && cargo tree -p hashtree-cli -e features --features fuse)"
cli_torrent_tree="$(cd "${RUST_DIR}" && cargo tree -p hashtree-cli -e features --features bittorrent)"
git_remote_tree="$(cd "${RUST_DIR}" && cargo tree -p git-remote-htree -e features)"
cashu_tree="$(cd "${RUST_DIR}" && cargo tree -p hashtree-cashu-cli -e features)"

if printf '%s\n' "$cli_tree" | grep -F 'hashtree-fuse v' >/dev/null; then
    echo "hashtree-cli should not resolve hashtree-fuse by default" >&2
    exit 1
fi

cli_torrent_default_features="$(cd "${RUST_DIR}" && cargo tree -p hashtree-cli -e features -i hashtree-bittorrent)"
cli_torrent_enabled_features="$(cd "${RUST_DIR}" && cargo tree -p hashtree-cli -e features --features bittorrent -i hashtree-bittorrent)"

if printf '%s\n' "$cli_torrent_default_features" | grep -F 'hashtree-bittorrent feature "libtorrent"' >/dev/null; then
    echo "hashtree-cli must not resolve C++ libtorrent by default" >&2
    exit 1
fi
printf '%s\n' "$cli_tree" | grep -F 'hashtree-nvpn-exit v' >/dev/null || {
    echo "hashtree-cli default build must include pure-Rust hashtree-nvpn-exit" >&2
    exit 1
}
printf '%s\n' "$cli_torrent_enabled_features" | grep -F 'hashtree-bittorrent feature "libtorrent"' >/dev/null || {
    echo "hashtree-cli must resolve libtorrent when --features bittorrent is enabled" >&2
    exit 1
}

printf '%s\n' "$cli_fuse_tree" | grep -F 'hashtree-fuse v' >/dev/null || {
    echo "hashtree-cli should resolve hashtree-fuse when fuse is enabled explicitly" >&2
    exit 1
}

if printf '%s\n' "$cashu_tree" | grep -F 'hashtree-fuse v' >/dev/null; then
    echo "hashtree-cashu-cli should not pull in hashtree-fuse by default" >&2
    exit 1
fi

if printf '%s\n' "$cashu_tree" | grep -F 'hashtree-cli v' >/dev/null; then
    echo "hashtree-cashu-cli should not depend on hashtree-cli" >&2
    exit 1
fi

for tree_name in cli_tree cli_webrtc_tree git_remote_tree cashu_tree; do
    if printf '%s\n' "${!tree_name}" | grep -F 'aws-lc-rs v' >/dev/null; then
        echo "${tree_name} must not pull in aws-lc-rs alongside ring" >&2
        exit 1
    fi
done

if printf '%s\n' "$cli_webrtc_tree" | grep -F 'cdk v' >/dev/null; then
    echo "hashtree-cli release graph must not pull in cdk" >&2
    exit 1
fi

if printf '%s\n' "$cli_webrtc_tree" | grep -F 'zstd-sys v' >/dev/null; then
    echo "hashtree-cli release graph must not pull in zstd-sys" >&2
    exit 1
fi

echo "test_cli_default_features.sh passed"
