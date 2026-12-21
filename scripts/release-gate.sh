#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
mode="full"
lane="all"
TEMP_PATHS=()

cleanup_temp_paths() {
  local path
  for path in "${TEMP_PATHS[@]:-}"; do
    if [[ -n "$path" && -e "$path" ]]; then
      rm -rf "$path"
    fi
  done
}
trap cleanup_temp_paths EXIT

usage() {
  cat <<'EOF'
Usage: scripts/release-gate.sh [--fast] [--lane static|typescript|rust|rust-peripheral|fips|pool-migration-systemd]

Runs the complete pre-publish gate by default. Independent static and
TypeScript checks overlap the main Rust lane; dependency-heavy peripheral and
FIPS WebRTC Rust packages use independent lanes. --fast compiles Rust tests
without executing them. --lane runs one CI-shardable portion of the gate.
EOF
}

while (( $# > 0 )); do
  case "$1" in
    --fast) mode="fast" ;;
    --lane)
      shift
      lane="${1:-}"
      if [[ -z "$lane" ]]; then
        echo "--lane requires a value" >&2
        exit 1
      fi
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
  shift
done

case "$lane" in
  all|static|typescript|rust|rust-peripheral|fips|pool-migration-systemd) ;;
  *)
    echo "Unknown release gate lane: $lane" >&2
    exit 1
    ;;
esac

# Let Cargo use its normal workspace target when the caller supplies no override.
# Exporting a checkout-specific default fragments sccache's Rust cache keys.
if [[ -z "${CARGO_TARGET_DIR:-}" ]]; then
  unset CARGO_TARGET_DIR
fi
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"

# The CLI test binary exercises hundreds of LMDB/server fixtures in one
# process. Linux shells commonly default to 1,024 file descriptors, which can
# turn otherwise-passing tests into late, order-dependent EMFILE failures.
ensure_test_fd_limit() {
  local minimum=8192
  local current
  current="$(ulimit -Sn)"
  if [[ "$current" == "unlimited" ]] || { [[ "$current" =~ ^[0-9]+$ ]] && (( current >= minimum )); }; then
    return
  fi
  if ! ulimit -Sn "$minimum" 2>/dev/null; then
    echo "Rust tests require an open-file limit of at least ${minimum} (found ${current})" >&2
    return 1
  fi
}

require_rust_tools() {
  command -v cargo >/dev/null || {
    echo "Missing required command: cargo" >&2
    return 1
  }
  command -v cargo-nextest >/dev/null || {
    echo "Missing required command: cargo-nextest (install from https://nexte.st)" >&2
    return 1
  }
}

run_static_gate() {
  git -C "$repo_root" diff --check || return $?
  python3 "$repo_root/rust/scripts/test_release_inputs.py" || return $?
  python3 -B "$repo_root/rust/scripts/test_build_haps_payload.py" || return $?
  python3 "$repo_root/rust/scripts/test_published_install.py" || return $?

  bash "$repo_root/scripts/test-release-script-defaults.sh" || return $?
  bash "$repo_root/scripts/tests/test_publish_release_wrapper.sh" || return $?
  bash "$repo_root/scripts/test-rust-binary-feature-wiring.sh" || return $?
  bash "$repo_root/scripts/test-release-gate-wiring.sh" || return $?
  bash "$repo_root/rust/tests/test_build_release_artifacts.sh" || return $?
  bash "$repo_root/rust/tests/test_build_release_invocation.sh" || return $?
  bash "$repo_root/rust/tests/test_build_release_docker_invocation.sh" || return $?
  bash "$repo_root/rust/tests/test_fuse_smoke_docker_invocation.sh" || return $?
  bash "$repo_root/rust/tests/test_release_webrtc_smoke.sh" || return $?
  bash "$repo_root/packaging/systemd/tests/test_pool_migration_service.sh" || return $?
  node --test "$repo_root/rust/tests/test_build_windows_vm_artifacts.mjs" || return $?
}

run_pool_migration_systemd_gate() {
  if [[ "$(uname -s)" != "Linux" ]]; then
    echo "Pool migration systemd gate is Linux-only; skipped on $(uname -s)"
    return
  fi
  [[ -d /run/systemd/system ]] || {
    echo "Pool migration systemd gate requires a running system manager" >&2
    return 1
  }
  command -v sudo >/dev/null || {
    echo "Pool migration systemd gate requires passwordless sudo" >&2
    return 1
  }
  (
    cd "$repo_root/rust" || exit $?
    cargo build --locked -p hashtree-cli --bin htree --features ops || exit $?
    bash tests/test_unified_lmdb_link.sh || exit $?
    cargo test --locked -p hashtree-lmdb \
      c_open_rejects_data_and_lock_swapped_after_rust_precheck \
      -- --test-threads=1 || exit $?
    cargo test --locked -p hashtree-lmdb \
      pinned_external_ \
      -- --test-threads=1 || exit $?
    cargo test --locked -p hashtree-lmdb \
      exact_offline_stale_pending_cleanup_is_atomic_and_idempotent \
      -- --test-threads=1 || exit $?
    cargo test --locked -p hashtree-cli --bin htree --features ops \
      cursor_parent_lease_serializes_independent_open_descriptions \
      -- --test-threads=1 || exit $?
    cargo test --locked -p hashtree-cli --bin htree --features ops \
      fd_census::tests -- --test-threads=1 || exit $?
    local controller_fixture_bin
    controller_fixture_bin="$(
      cargo test --locked -p hashtree-cli --bin htree --features ops --no-run --message-format=json \
        | python3 -c '
import json, sys
found = None
for line in sys.stdin:
    try:
        artifact = json.loads(line)
    except json.JSONDecodeError:
        continue
    if (
        found is None
        and artifact.get("reason") == "compiler-artifact"
        and artifact.get("target", {}).get("name") == "htree"
        and artifact.get("profile", {}).get("test") is True
        and artifact.get("executable")
    ):
        found = artifact["executable"]
if found:
    print(found)
'
    )"
    HTREE_POOL_CONTROLLER_FIXTURE_BIN="$controller_fixture_bin" \
      cargo test --locked -p hashtree-cli --test pool_migration --features ops \
      -- --ignored --test-threads=1 || exit $?
  )
}

run_typescript_gate() {
  command -v pnpm >/dev/null || {
    echo "Missing required command: pnpm" >&2
    return 1
  }
  pnpm --dir "$repo_root/ts" install --frozen-lockfile || return $?
  pnpm --dir "$repo_root/ts" test || return $?
  pnpm --dir "$repo_root/ts" run verify:fips-transport || return $?
  pnpm --dir "$repo_root/ts" lint || return $?
}

run_rust_gate() {
  require_rust_tools || return $?
  (
    cd "$repo_root/rust" || exit $?
    cargo fmt --all --check || exit $?
    if [[ "$mode" == "fast" ]]; then
      cargo nextest run --workspace --locked \
        --exclude git-remote-htree \
        --exclude hashtree-fuser \
        --exclude hashtree-embedded \
        --exclude hashtree-embedded-ffi \
        --exclude hashtree-s3 \
        --exclude hashtree-ffi \
        --exclude hashtree-cashu-cli \
        --exclude tauri-plugin-hashtree-updater \
        --no-run || exit $?
      cargo nextest run --locked -p git-remote-htree --no-run || exit $?
    else
      ensure_test_fd_limit || exit $?
      cargo nextest run --workspace --locked \
        --exclude git-remote-htree \
        --exclude hashtree-fuser \
        --exclude hashtree-embedded \
        --exclude hashtree-embedded-ffi \
        --exclude hashtree-s3 \
        --exclude hashtree-ffi \
        --exclude hashtree-cashu-cli \
        --exclude tauri-plugin-hashtree-updater || exit $?
      cargo nextest run --locked -p git-remote-htree || exit $?
      # The library READMEs are included in Rustdoc, so these exercise the guides.
      cargo test --locked -p hashtree-core -p hashtree-lmdb -p hashtree-blossom \
        -p hashtree-resolver -p hashtree-nostr --features hashtree-resolver/nostr --doc || exit $?
      RUSTDOCFLAGS="${RUSTDOCFLAGS:+$RUSTDOCFLAGS }-D warnings" \
        cargo doc --locked -p hashtree-core -p hashtree-lmdb -p hashtree-blossom \
          -p hashtree-resolver --features hashtree-resolver/nostr --no-deps || exit $?
    fi
  )
}

run_rust_peripheral_gate() {
  require_rust_tools || return $?
  (
    cd "$repo_root/rust" || exit $?
    if [[ "$mode" == "fast" ]]; then
      cargo nextest run --locked \
        -p hashtree-s3 \
        -p hashtree-ffi \
        -p hashtree-cashu-cli \
        -p tauri-plugin-hashtree-updater \
        --no-run || exit $?
      cargo nextest run --locked \
        -p hashtree-cli \
        --features cashu-simulation \
        --lib \
        -E 'test(paid_retrieval::durable_tests::) | test(server::storage_lease_tests::)' \
        --no-run || exit $?
    else
      ensure_test_fd_limit || exit $?
      local htree_cashu_bin
      htree_cashu_bin="$(
        cargo build --locked -p hashtree-cashu-cli --bin htree-cashu --message-format=json \
          | python3 -c '
import json, sys
found = None
for line in sys.stdin:
    try:
        artifact = json.loads(line)
    except json.JSONDecodeError:
        continue
    if (
        found is None
        and artifact.get("reason") == "compiler-artifact"
        and artifact.get("target", {}).get("name") == "htree-cashu"
        and artifact.get("executable")
    ):
        found = artifact["executable"]
if found:
    print(found)
'
      )" || exit $?
      cargo nextest run --locked \
        -p hashtree-s3 \
        -p hashtree-ffi \
        -p hashtree-cashu-cli \
        -p tauri-plugin-hashtree-updater || exit $?
      CASHU_SERVICE_HELPER="$htree_cashu_bin" REQUIRE_HTREE_CASHU_BIN=1 cargo nextest run --locked \
        -p hashtree-cli \
        --features cashu-simulation \
        --lib \
        -E 'test(paid_retrieval::durable_tests::) | test(server::storage_lease_tests::)' || exit $?
    fi
  )
}

run_fips_gate() {
  require_rust_tools || return $?
  (
    cd "$repo_root/rust" || exit $?
    if [[ "$mode" == "fast" ]]; then
      cargo nextest run --locked \
        -p hashtree-embedded \
        -p hashtree-embedded-ffi \
        --test-threads 4 \
        --no-run || exit $?
    else
      ensure_test_fd_limit || exit $?
      cargo nextest run --locked \
        -p hashtree-embedded \
        -p hashtree-embedded-ffi \
        --test-threads 4 || exit $?
    fi
  )
}

run_all_gates() {
  local log_dir static_pid typescript_pid peripheral_pid rust_status static_status
  local typescript_status peripheral_status fips_status
  log_dir="$(mktemp -d "${TMPDIR:-/tmp}/hashtree-release-gate.XXXXXX")"
  TEMP_PATHS+=("$log_dir")

  run_static_gate >"$log_dir/static.log" 2>&1 &
  static_pid=$!
  run_typescript_gate >"$log_dir/typescript.log" 2>&1 &
  typescript_pid=$!

  rust_status=0
  run_rust_gate || rust_status=$?
  static_status=0
  wait "$static_pid" || static_status=$?
  typescript_status=0
  wait "$typescript_pid" || typescript_status=$?

  cat "$log_dir/static.log"
  cat "$log_dir/typescript.log"

  if (( rust_status != 0 || static_status != 0 || typescript_status != 0 )); then
    echo "Release gate lane failed (rust=$rust_status static=$static_status typescript=$typescript_status)" >&2
    rm -rf "$log_dir"
    return 1
  fi

  run_rust_peripheral_gate >"$log_dir/rust-peripheral.log" 2>&1 &
  peripheral_pid=$!
  fips_status=0
  run_fips_gate || fips_status=$?
  peripheral_status=0
  wait "$peripheral_pid" || peripheral_status=$?
  cat "$log_dir/rust-peripheral.log"
  rm -rf "$log_dir"
  if (( fips_status != 0 || peripheral_status != 0 )); then
    echo "Release gate lane failed (fips=$fips_status rust-peripheral=$peripheral_status)" >&2
    return 1
  fi
  run_pool_migration_systemd_gate || return $?
}

case "$lane" in
  all) run_all_gates ;;
  static) run_static_gate ;;
  typescript) run_typescript_gate ;;
  rust) run_rust_gate ;;
  rust-peripheral) run_rust_peripheral_gate ;;
  fips) run_fips_gate ;;
  pool-migration-systemd) run_pool_migration_systemd_gate ;;
esac

echo "Hashtree ${mode} release gate (${lane}) passed"
