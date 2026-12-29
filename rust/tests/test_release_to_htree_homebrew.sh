#!/bin/bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SOURCE_REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
PUBLISHER_NPUB="$(node -p "require('${SOURCE_REPO_ROOT}/haps-release.json').publisher")"
RELEASE_INSTALL_CMD="curl -fsSL https://upload.iris.to/${PUBLISHER_NPUB}/releases%2Fhashtree/latest/install.sh | sh"

TMPDIR="$(mktemp -d)"
REPO_ROOT="${TMPDIR}/hashtree-release-worktree"
cleanup() {
    rm -rf "$TMPDIR"
}
trap cleanup EXIT

mkdir -p \
    "${REPO_ROOT}/rust/scripts" \
    "${REPO_ROOT}/scripts" \
    "${REPO_ROOT}/packaging/homebrew" \
    "${TMPDIR}/source-repo" \
    "${TMPDIR}/bin" \
    "${TMPDIR}/logs" \
    "${TMPDIR}/out" \
    "${TMPDIR}/release-stage"

cp "${SOURCE_REPO_ROOT}/rust/scripts/release_to_htree.sh" "${REPO_ROOT}/rust/scripts/release_to_htree.sh"
cp "${SOURCE_REPO_ROOT}/rust/scripts/release_common.sh" "${REPO_ROOT}/rust/scripts/release_common.sh"
cp "${SOURCE_REPO_ROOT}/rust/scripts/write_release_bootstrap_installer.sh" "${REPO_ROOT}/rust/scripts/write_release_bootstrap_installer.sh"
cp "${SOURCE_REPO_ROOT}/scripts/stage_repo_release.mjs" "${REPO_ROOT}/scripts/stage_repo_release.mjs"
cp "${SOURCE_REPO_ROOT}/rust/scripts/bind_release_components.py" "${REPO_ROOT}/rust/scripts/"
# These fixtures simulate the builders and have no native SDKs.
cat >"${REPO_ROOT}/rust/scripts/record_release_inputs.py" <<'PYTHON'
from pathlib import Path
import sys
(Path(sys.argv[2]) / "build-inputs.json").write_text("{}")
PYTHON
for crate in hashtree-cli git-remote-htree hashtree-core hashtree-cashu-cli; do
    mkdir -p "${REPO_ROOT}/rust/crates/$crate"
    printf '[package]\nname = "%s"\nversion = "0.2.3"\n' "$crate" >"${REPO_ROOT}/rust/crates/$crate/Cargo.toml"
done
chmod +x "${REPO_ROOT}/rust/scripts/release_to_htree.sh"
chmod +x "${REPO_ROOT}/rust/scripts/write_release_bootstrap_installer.sh"
cat >"${REPO_ROOT}/rust/CHANGELOG.md" <<'EOF'
# Changelog

## 0.2.3 - 2026-04-16

Changes since the previous release.

### Improved

- Added release changelog coverage to the staged repo notes.
EOF
git init "${REPO_ROOT}" >/dev/null
git -C "${REPO_ROOT}" config user.name "Test User"
git -C "${REPO_ROOT}" config user.email "test@example.com"
git -C "${REPO_ROOT}" remote add origin htree://self/hashtree

SOURCE_REPO="${TMPDIR}/source-repo"
git init "${SOURCE_REPO}" >/dev/null
git -C "${SOURCE_REPO}" config user.name "Source User"
git -C "${SOURCE_REPO}" config user.email "source@example.com"
printf 'tagged source\n' >"${SOURCE_REPO}/README.md"
mkdir -p "${SOURCE_REPO}/rust/scripts"
cp -R "${REPO_ROOT}/rust/crates" "${SOURCE_REPO}/rust/"
git -C "${SOURCE_REPO}" add README.md rust/crates >/dev/null
git -C "${SOURCE_REPO}" commit -m "Tagged source" >/dev/null
SOURCE_COMMIT="$(git -C "${SOURCE_REPO}" rev-parse HEAD)"

cat >"${REPO_ROOT}/rust/scripts/build_release_artifacts.sh" <<'EOF'
#!/bin/bash
set -euo pipefail

output_dir=""
while [ $# -gt 0 ]; do
    case "$1" in
        --output-dir)
            output_dir="$2"
            shift 2
            ;;
        *)
            shift
            ;;
    esac
done

mkdir -p "$output_dir"
make_unix_archive() {
    local target="$1"
    local stage_dir package_dir
    stage_dir="$(mktemp -d)"
    package_dir="${stage_dir}/hashtree"
    mkdir -p "${package_dir}"

    cat >"${package_dir}/install.sh" <<'SCRIPT'
#!/bin/bash
set -euo pipefail
install_dir="${1:-$HOME/.local/bin}"
mkdir -p "$install_dir"
install -m 755 htree htree-cashu git-remote-htree "$install_dir/"
SCRIPT
    chmod +x "${package_dir}/install.sh"

    for binary in htree htree-cashu git-remote-htree; do
        printf '#!/bin/sh\necho %s\n' "$binary" >"${package_dir}/${binary}"
        chmod +x "${package_dir}/${binary}"
    done

    (
        cd "$stage_dir"
        tar -czf "${output_dir}/hashtree-${target}.tar.gz" hashtree
    )
    rm -rf "$stage_dir"
}

for target in \
    aarch64-apple-darwin \
    x86_64-apple-darwin \
    aarch64-unknown-linux-musl \
    x86_64-unknown-linux-musl
do
    make_unix_archive "$target"
    printf 'deadbeef  hashtree-%s.tar.gz\n' "$target" >"${output_dir}/hashtree-${target}.sha256"
done
printf 'windows zip\n' >"${output_dir}/hashtree-x86_64-pc-windows-msvc.zip"

echo "build:$*" >>"${TEST_LOG_DIR}/calls.log"
EOF
chmod +x "${REPO_ROOT}/rust/scripts/build_release_artifacts.sh"

cat >"${REPO_ROOT}/rust/scripts/publish_release.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
echo "publish_release:$*" >>"${TEST_LOG_DIR}/calls.log"
EOF
chmod +x "${REPO_ROOT}/rust/scripts/publish_release.sh"

cat >"${REPO_ROOT}/packaging/homebrew/publish_tap.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
echo "publish_tap:$*" >>"${TEST_LOG_DIR}/calls.log"
if [ "${FAIL_HOME_TAP:-0}" = "1" ]; then
    exit 1
fi
EOF
chmod +x "${REPO_ROOT}/packaging/homebrew/publish_tap.sh"

cat >"${REPO_ROOT}/rust/scripts/publish.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
echo "cargo_publish:$*" >>"${TEST_LOG_DIR}/calls.log"
EOF
chmod +x "${REPO_ROOT}/rust/scripts/publish.sh"
mkdir -p "${SOURCE_REPO}/rust/scripts"
cp "${REPO_ROOT}/rust/scripts/publish.sh" "${SOURCE_REPO}/rust/scripts/publish.sh"

cat >"${REPO_ROOT}/rust/scripts/test_install_matrix.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
echo "install_matrix:$*" >>"${TEST_LOG_DIR}/calls.log"
if [ "${FAIL_INSTALL_MATRIX:-0}" = "1" ]; then
    exit 1
fi
EOF
chmod +x "${REPO_ROOT}/rust/scripts/test_install_matrix.sh"

cat >"${TMPDIR}/bin/htree" <<EOF
#!/bin/bash
set -euo pipefail
case "\${1:-}" in
    add)
        echo "htree_add:\$2" >>"\${TEST_LOG_DIR}/calls.log"
        printf '  url: nhash1release\n'
        ;;
    push)
        echo "htree_push:\$*" >>"\${TEST_LOG_DIR}/calls.log"
        ;;
    user)
        printf '2026-03-31T10:00:00Z INFO loading profile\n'
        printf '${PUBLISHER_NPUB} (Release Owner)\n'
        ;;
    *)
        echo "unexpected htree command: \$*" >&2
        exit 1
        ;;
esac
EOF
chmod +x "${TMPDIR}/bin/htree"

cat >"${TMPDIR}/bin/curl" <<'EOF'
#!/bin/bash
set -euo pipefail
echo "curl:$*" >>"${TEST_LOG_DIR}/calls.log"
if [ "${FAIL_RELEASE_URL_GATE:-0}" = "1" ]; then
    echo "forced release URL gate failure" >&2
    exit 22
fi
exit 0
EOF
chmod +x "${TMPDIR}/bin/curl"

cat >"${TMPDIR}/bin/haps" <<'EOF'
#!/bin/bash
set -euo pipefail
echo "haps:$*" >>"${TEST_LOG_DIR}/calls.log"
[[ "${!#}" != "${FAIL_HAPS_PHASE:-not-a-phase}" ]]
EOF
chmod +x "${TMPDIR}/bin/haps"

PATH="${TMPDIR}/bin:$PATH" TEST_LOG_DIR="${TMPDIR}/logs" \
    "${REPO_ROOT}/rust/scripts/release_to_htree.sh" \
    --version v0.2.3 \
    --repo-dir "${SOURCE_REPO}" \
    --output-dir "${TMPDIR}/out" \
    --release-stage-dir "${TMPDIR}/release-stage" >/dev/null

grep -F "htree_add:${TMPDIR}/release-stage" "${TMPDIR}/logs/calls.log" >/dev/null
grep -E '^haps:import-release .* --publish$' "${TMPDIR}/logs/calls.log" >/dev/null
check_line="$(grep -nE '^haps:.* --check$' "${TMPDIR}/logs/calls.log" | cut -d: -f1)"
source_line="$(grep -nE '^haps:.* --publish-source$' "${TMPDIR}/logs/calls.log" | cut -d: -f1)"
add_line="$(grep -n '^htree_add:' "${TMPDIR}/logs/calls.log" | cut -d: -f1)"
test "$check_line" -lt "$source_line"
test "$source_line" -lt "$add_line"
grep -F -- "--config ${SOURCE_REPO}/haps-release.json" "${TMPDIR}/logs/calls.log" >/dev/null
test -f "${TMPDIR}/release-stage/release.json"
test -f "${TMPDIR}/release-stage/notes.md"
test -f "${TMPDIR}/release-stage/install.sh"
test -f "${TMPDIR}/release-stage/assets/hashtree-aarch64-apple-darwin.tar.gz"
test -f "${TMPDIR}/release-stage/assets/hashtree-x86_64-pc-windows-msvc.zip"
test -f "${TMPDIR}/release-stage/assets/build-inputs.json"
grep -F '"hashtree-cli": "0.2.3"' "${TMPDIR}/release-stage/release.json" >/dev/null
grep -F "\"commit\": \"${SOURCE_COMMIT}\"" "${TMPDIR}/release-stage/release.json" >/dev/null
grep -F "## Changelog" "${TMPDIR}/release-stage/notes.md" >/dev/null
grep -F "Added release changelog coverage to the staged repo notes." "${TMPDIR}/release-stage/notes.md" >/dev/null

grep -F "publish_release:v0.2.3 nhash1release releases/hashtree" "${TMPDIR}/logs/calls.log" >/dev/null
grep -F "publish_tap:--version v0.2.3 --release-base-url https://upload.iris.to/${PUBLISHER_NPUB}/releases%2Fhashtree/v0.2.3/assets --assets-dir ${TMPDIR}/out --tap-repo homebrew-hashtree" "${TMPDIR}/logs/calls.log" >/dev/null
grep -F "install_matrix:" "${TMPDIR}/logs/calls.log" >/dev/null
grep -F "curl:-fsSL --max-time 30 https://upload.iris.to/api/resolve/${PUBLISHER_NPUB}/releases%2Fhashtree?refresh=1" "${TMPDIR}/logs/calls.log" >/dev/null
grep -F "curl:-fsSIL --max-time 30 https://upload.iris.to/${PUBLISHER_NPUB}/releases%2Fhashtree/latest/install.sh" "${TMPDIR}/logs/calls.log" >/dev/null
test -f "${TMPDIR}/out/install.sh"
grep -F "BASE_URL=\"https://upload.iris.to/${PUBLISHER_NPUB}/releases%2Fhashtree/v0.2.3\"" "${TMPDIR}/out/install.sh" >/dev/null

PORT_FILE="${TMPDIR}/http-port"
SERVER_LOG="${TMPDIR}/http-server.log"
python3 - <<'PY' "${TMPDIR}/release-stage" "${PORT_FILE}" >"${SERVER_LOG}" 2>&1 &
import functools
import http.server
import socketserver
import sys

directory = sys.argv[1]
port_file = sys.argv[2]
handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=directory)

with socketserver.TCPServer(("127.0.0.1", 0), handler) as httpd:
    with open(port_file, "w", encoding="utf-8") as fh:
        fh.write(str(httpd.server_address[1]))
    httpd.serve_forever()
PY
SERVER_PID=$!
cleanup() {
    if [ -n "${SERVER_PID:-}" ]; then
        kill "${SERVER_PID}" 2>/dev/null || true
        wait "${SERVER_PID}" 2>/dev/null || true
    fi
    rm -rf "$TMPDIR"
}
while [ ! -s "${PORT_FILE}" ]; do
    kill -0 "$SERVER_PID" 2>/dev/null || { cat "$SERVER_LOG" >&2; exit 1; }
    sleep 0.1
done
PORT="$(cat "${PORT_FILE}")"
perl -0pi -e "s|^BASE_URL=.*$|BASE_URL=\"http://127.0.0.1:${PORT}\"|m; s|^ASSET_BASE_URL=.*$|ASSET_BASE_URL=\"http://127.0.0.1:${PORT}/assets\"|m" "${TMPDIR}/release-stage/install.sh"
BOOTSTRAP_HOME="${TMPDIR}/bootstrap-home"
BOOTSTRAP_BIN="${TMPDIR}/bootstrap-bin"
mkdir -p "${BOOTSTRAP_HOME}"
env HOME="${BOOTSTRAP_HOME}" PATH="/usr/bin:/bin" /bin/bash "${TMPDIR}/release-stage/install.sh" "${BOOTSTRAP_BIN}"
test -x "${BOOTSTRAP_BIN}/htree"
test -x "${BOOTSTRAP_BIN}/htree-cashu"
test -x "${BOOTSTRAP_BIN}/git-remote-htree"
kill "${SERVER_PID}" 2>/dev/null || true
wait "${SERVER_PID}" 2>/dev/null || true
SERVER_PID=""

README_GATEWAY_ROOT="${TMPDIR}/readme-gateway"
README_RELEASE_ROOTS=(
    "${README_GATEWAY_ROOT}/${PUBLISHER_NPUB}/releases%2Fhashtree"
    "${README_GATEWAY_ROOT}/${PUBLISHER_NPUB}/releases/hashtree"
)
for README_RELEASE_ROOT in "${README_RELEASE_ROOTS[@]}"; do
    mkdir -p "${README_RELEASE_ROOT}/latest" "${README_RELEASE_ROOT}/v0.2.3/assets"
    cp "${TMPDIR}/out/install.sh" "${README_RELEASE_ROOT}/latest/install.sh"
    cp "${TMPDIR}/out"/hashtree-* "${README_RELEASE_ROOT}/v0.2.3/assets/"
done

PORT_FILE="${TMPDIR}/readme-http-port"
SERVER_LOG="${TMPDIR}/readme-http-server.log"
python3 - <<'PY' "${README_GATEWAY_ROOT}" "${PORT_FILE}" >"${SERVER_LOG}" 2>&1 &
import functools
import http.server
import socketserver
import sys

directory = sys.argv[1]
port_file = sys.argv[2]
handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=directory)

with socketserver.TCPServer(("127.0.0.1", 0), handler) as httpd:
    with open(port_file, "w", encoding="utf-8") as fh:
        fh.write(str(httpd.server_address[1]))
    httpd.serve_forever()
PY
SERVER_PID=$!
while [ ! -s "${PORT_FILE}" ]; do
    kill -0 "$SERVER_PID" 2>/dev/null || { cat "$SERVER_LOG" >&2; exit 1; }
    sleep 0.1
done
PORT="$(cat "${PORT_FILE}")"
for README_RELEASE_ROOT in "${README_RELEASE_ROOTS[@]}"; do
    perl -0pi -e "s|https://upload\\.iris\\.to|http://127.0.0.1:${PORT}|g" "${README_RELEASE_ROOT}/latest/install.sh"
done
LOCAL_RELEASE_INSTALL_CMD="$(printf '%s\n' "${RELEASE_INSTALL_CMD}" | sed "s|https://upload.iris.to|http://127.0.0.1:${PORT}|")"
README_HOME="${TMPDIR}/readme-home"
mkdir -p "${README_HOME}"
env HOME="${README_HOME}" PATH="/usr/bin:/bin" /bin/bash -lc "${LOCAL_RELEASE_INSTALL_CMD}"
test -x "${README_HOME}/.local/bin/htree"
test -x "${README_HOME}/.local/bin/htree-cashu"
test -x "${README_HOME}/.local/bin/git-remote-htree"
kill "${SERVER_PID}" 2>/dev/null || true
wait "${SERVER_PID}" 2>/dev/null || true
SERVER_PID=""

grep -Fx "cargo_publish:--version v0.2.3" "${TMPDIR}/logs/calls.log" >/dev/null
publish_release_line="$(grep -n '^publish_release:' "${TMPDIR}/logs/calls.log" | cut -d: -f1)"
publish_tap_line="$(grep -n '^publish_tap:' "${TMPDIR}/logs/calls.log" | cut -d: -f1)"
install_matrix_line="$(grep -n '^install_matrix:' "${TMPDIR}/logs/calls.log" | cut -d: -f1)"
cargo_publish_line="$(grep -n '^cargo_publish:' "${TMPDIR}/logs/calls.log" | cut -d: -f1)"

if [ -z "$publish_release_line" ] || [ -z "$publish_tap_line" ] || [ -z "$install_matrix_line" ] || [ -z "$cargo_publish_line" ]; then
    echo "Expected publish_release, publish_tap, install_matrix, and cargo_publish calls" >&2
    exit 1
fi

if [ "$publish_tap_line" -le "$publish_release_line" ] || [ "$install_matrix_line" -le "$publish_tap_line" ] || [ "$cargo_publish_line" -le "$install_matrix_line" ]; then
    echo "Expected cargo publish to run after release publication, tap publication, and live install checks" >&2
    exit 1
fi

rm -f "${TMPDIR}/logs/calls.log"
STDOUT_FILE="${TMPDIR}/release_to_htree_homebrew.out"
STDERR_FILE="${TMPDIR}/release_to_htree_homebrew.err"
PATH="${TMPDIR}/bin:$PATH" TEST_LOG_DIR="${TMPDIR}/logs" FAIL_HOME_TAP=1 \
    "${REPO_ROOT}/rust/scripts/release_to_htree.sh" \
    --version v0.2.3 \
    --skip-cargo-publish --output-dir "${TMPDIR}/out" >"${STDOUT_FILE}" 2>"${STDERR_FILE}"

if grep -F "cargo_publish:" "${TMPDIR}/logs/calls.log" >/dev/null; then
    echo "Artifacts-only release published to Cargo" >&2
    exit 1
fi

grep -F "Warning: Homebrew tap update failed; release artifacts are still published." "${STDERR_FILE}" >/dev/null

rm -f "${TMPDIR}/logs/calls.log"
STDOUT_FILE="${TMPDIR}/release_to_htree_install_checks.out"
STDERR_FILE="${TMPDIR}/release_to_htree_install_checks.err"
if PATH="${TMPDIR}/bin:$PATH" TEST_LOG_DIR="${TMPDIR}/logs" FAIL_INSTALL_MATRIX=1 \
    "${REPO_ROOT}/rust/scripts/release_to_htree.sh" \
    --version v0.2.3 \
    --output-dir "${TMPDIR}/out" >"${STDOUT_FILE}" 2>"${STDERR_FILE}"
then
    echo "release_to_htree should fail when post-publish install checks fail" >&2
    exit 1
fi

grep -F "Release gate failed: post-publish install checks reported failures." "${STDERR_FILE}" >/dev/null

rm -f "${TMPDIR}/logs/calls.log"
STDOUT_FILE="${TMPDIR}/release_to_htree_url_gate.out"
STDERR_FILE="${TMPDIR}/release_to_htree_url_gate.err"
if PATH="${TMPDIR}/bin:$PATH" TEST_LOG_DIR="${TMPDIR}/logs" FAIL_RELEASE_URL_GATE=1 RELEASE_URL_GATE_ATTEMPTS=1 RELEASE_URL_GATE_DELAY_SECONDS=0 \
    "${REPO_ROOT}/rust/scripts/release_to_htree.sh" \
    --version v0.2.3 \
    --output-dir "${TMPDIR}/out" >"${STDOUT_FILE}" 2>"${STDERR_FILE}"
then
    echo "release_to_htree should fail when live release asset URLs are missing" >&2
    exit 1
fi

grep -F "Release gate failed:" "${STDERR_FILE}" >/dev/null
if grep -F "install_matrix:" "${TMPDIR}/logs/calls.log" >/dev/null; then
    echo "install matrix should not run when live release asset URL gate fails" >&2
    exit 1
fi

grep -E '^haps:import-release .* --check$' "${TMPDIR}/logs/calls.log" >/dev/null
for phase in --check --publish-source --publish; do
    : >"${TMPDIR}/logs/calls.log"
    if PATH="${TMPDIR}/bin:$PATH" TEST_LOG_DIR="${TMPDIR}/logs" FAIL_HAPS_PHASE="$phase" \
        "${REPO_ROOT}/rust/scripts/release_to_htree.sh" --version v0.2.3 \
        --repo-dir "${SOURCE_REPO}" --output-dir "${TMPDIR}/out" \
        --release-stage-dir "${TMPDIR}/release-stage" >/dev/null 2>&1; then
        echo "Haps failure must fail release" >&2
        exit 1
    fi
    if [ "$phase" != --publish ]; then
        ! grep -Eq '^(htree_add:|htree_push:|publish_release:|publish_tap:|cargo_publish:)' "${TMPDIR}/logs/calls.log"
    else
        grep -q '^publish_release:' "${TMPDIR}/logs/calls.log"
    fi
done
echo "test_release_to_htree_homebrew.sh passed"
