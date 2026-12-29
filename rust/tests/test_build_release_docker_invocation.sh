#!/bin/bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RUST_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
BUILD_SCRIPT="${RUST_DIR}/scripts/build_release_artifacts.sh"

TMPDIR="$(mktemp -d)"
cleanup() {
    rm -rf "$TMPDIR"
}
trap cleanup EXIT

BIN_DIR="${TMPDIR}/bin"
SOURCE_REPO_DIR="${TMPDIR}/source-repo"
TARGET_DIR="${TMPDIR}/target"
OUTPUT_DIR="${TMPDIR}/out"
LOG_DIR="${TMPDIR}/logs"
mkdir -p \
    "$BIN_DIR" \
    "$LOG_DIR" \
    "${SOURCE_REPO_DIR}/rust" \
    "${TARGET_DIR}"
printf 'lockfile\n' >"${SOURCE_REPO_DIR}/rust/Cargo.lock"

cat >"${BIN_DIR}/docker" <<'EOF'
#!/bin/bash
set -euo pipefail

printf 'args:%s\n' "$*" >>"${TEST_LOG_DIR}/docker.log"

if [[ "$*" == *"sh /smoke.sh /release.tar.gz"* ]]; then
    [[ "$*" == *"--user 65534:65534 --network none"* ]]
    exit
fi
target_dir=""
target=""
for arg in "$@"; do
    case "$arg" in
        *:/target-dir)
            target_dir="${arg%:/target-dir}"
            ;;
    esac

    if [[ "$arg" == *"--target "* ]]; then
        target="$(printf '%s\n' "$arg" | sed -n '/--target /{s/.*--target \([^ ]*\).*/\1/p; q;}')"
    fi
done

if [ -z "$target_dir" ] || [ -z "$target" ]; then
    echo "missing target-dir mount or --target in docker command" >&2
    exit 1
fi

release_dir="${target_dir}/${target}/release"
mkdir -p "$release_dir"
for binary in git-remote-htree htree-cashu htree; do
    printf '%s\n' "#!/bin/sh" "echo ${binary}" "echo WebRTC transport started" >"${release_dir}/${binary}"
    chmod +x "${release_dir}/${binary}"
done
EOF
chmod +x "${BIN_DIR}/docker"

cat >"${BIN_DIR}/cargo" <<'EOF'
#!/bin/sh
printf '%s\n' 'cargo 1.97.1 (test fixture)'
EOF
chmod +x "${BIN_DIR}/cargo"

PATH="${BIN_DIR}:$PATH" TEST_LOG_DIR="${LOG_DIR}" "${BUILD_SCRIPT}" \
    --version v0.2.3 \
    --repo-dir "${SOURCE_REPO_DIR}" \
    --output-dir "${OUTPUT_DIR}" \
    --target-dir "${TARGET_DIR}" \
    --targets "x86_64-unknown-linux-musl" \
    --linux-builder docker \
    --docker-bin docker

grep -F -- "--platform linux/amd64" "${LOG_DIR}/docker.log" >/dev/null
grep -F -- "-v ${SOURCE_REPO_DIR}:/work" "${LOG_DIR}/docker.log" >/dev/null
grep -F -- "-v ${TARGET_DIR}:/target-dir" "${LOG_DIR}/docker.log" >/dev/null
! grep -F -- ":/fips" "${LOG_DIR}/docker.log" >/dev/null
! grep -F -- ":/cashu-service" "${LOG_DIR}/docker.log" >/dev/null
! grep -F -- ":/nostr-social-graph" "${LOG_DIR}/docker.log" >/dev/null
grep -F -- "rust:1.97-alpine3.22@sha256:df4efa4e0cdfb5245fa06e3f431387b2bcc96782ce5681b7fb6b0297d745bc29" "${LOG_DIR}/docker.log" >/dev/null
grep -F -- "--target x86_64-unknown-linux-musl" "${LOG_DIR}/docker.log" >/dev/null
grep -F -- "--jobs \"\${CARGO_BUILD_JOBS:-4}\"" "${LOG_DIR}/docker.log" >/dev/null
grep -F -- "--locked" "${LOG_DIR}/docker.log" >/dev/null
grep -F -- "--features hashtree-cli/fips-webrtc" "${LOG_DIR}/docker.log" >/dev/null
if grep -F -- 'hashtree-cli/fuse' "${LOG_DIR}/docker.log" >/dev/null; then
    echo "release Docker build must not enable optional FUSE support" >&2
    exit 1
fi
grep -F -- 'sha256sum -c -' "${LOG_DIR}/docker.log" >/dev/null
grep -F -- 'apk add --no-network' "${LOG_DIR}/docker.log" >/dev/null
! grep -F -- 'apk add --no-cache build-base' "${LOG_DIR}/docker.log" >/dev/null
grep -F -- 'export CARGO_HOME="/target-dir/.cargo-home"' "${LOG_DIR}/docker.log" >/dev/null
grep -F -- "mkdir -p /target-dir/release /target-dir/x86_64-unknown-linux-musl/release" "${LOG_DIR}/docker.log" >/dev/null

test -f "${OUTPUT_DIR}/hashtree-x86_64-unknown-linux-musl.tar.gz"
test ! -e "${OUTPUT_DIR}/hashtree-x86_64-unknown-linux-musl.sha256"
! tar -tzf "${OUTPUT_DIR}/hashtree-x86_64-unknown-linux-musl.tar.gz" | grep -F '/._' >/dev/null

echo "test_build_release_docker_invocation.sh passed"
