#!/bin/bash
set -euo pipefail

SOURCE_REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TMPDIR="$(mktemp -d)"
REPO_ROOT="${TMPDIR}/hashtree-release-worktree"
cleanup() {
    rm -rf "$TMPDIR"
}
trap cleanup EXIT

mkdir -p \
    "${REPO_ROOT}/rust/scripts" \
    "${REPO_ROOT}/scripts" \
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
git -C "${REPO_ROOT}" remote add origin htree://self/hashtree

cat >"${REPO_ROOT}/rust/scripts/build_release_artifacts.sh" <<'EOF'
#!/bin/bash
set -euo pipefail

original_args=("$@")
output_dir=""
windows_artifacts_dir=""
while [ $# -gt 0 ]; do
    case "$1" in
        --output-dir)
            output_dir="$2"
            shift 2
            ;;
        --windows-artifacts-dir)
            windows_artifacts_dir="$2"
            shift 2
            ;;
        *)
            shift
            ;;
    esac
done

mkdir -p "$output_dir"
printf 'build:%s\n' "${original_args[*]}" >>"${TEST_LOG_DIR}/calls.log"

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
    tar -czf "${output_dir}/hashtree-aarch64-apple-darwin.tar.gz" hashtree
)
printf 'deadbeef  hashtree-aarch64-apple-darwin.tar.gz\n' >"${output_dir}/hashtree-aarch64-apple-darwin.sha256"
rm -rf "$stage_dir"

if [ -n "$windows_artifacts_dir" ]; then
    for binary in htree.exe htree-cashu.exe git-remote-htree.exe; do
        test -f "${windows_artifacts_dir}/${binary}"
    done
    stage_dir="$(mktemp -d)"
    package_dir="${stage_dir}/hashtree"
    mkdir -p "${package_dir}"
    cp "${windows_artifacts_dir}/"*.exe "${package_dir}/"
    printf 'windows readme\n' >"${package_dir}/README.txt"
    python3 - <<'PY' "${stage_dir}" "${output_dir}"
import pathlib
import sys
import zipfile

stage_dir = pathlib.Path(sys.argv[1])
output_dir = pathlib.Path(sys.argv[2])
with zipfile.ZipFile(output_dir / "hashtree-x86_64-pc-windows-msvc.zip", "w", compression=zipfile.ZIP_DEFLATED) as zf:
    for path in sorted((stage_dir / "hashtree").rglob("*")):
        if path.is_file():
            zf.write(path, path.relative_to(stage_dir).as_posix())
PY
    printf 'beadfeed  hashtree-x86_64-pc-windows-msvc.zip\n' >"${output_dir}/hashtree-x86_64-pc-windows-msvc.sha256"
    rm -rf "$stage_dir"
fi
EOF
chmod +x "${REPO_ROOT}/rust/scripts/build_release_artifacts.sh"

cat >"${REPO_ROOT}/rust/scripts/build_windows_vm_artifacts.mjs" <<'EOF'
#!/usr/bin/env node

import { mkdirSync, writeFileSync } from 'node:fs'

const args = process.argv.slice(2)
let outputDir = ''

for (let index = 0; index < args.length; index += 1) {
  if (args[index] === '--output-dir') {
    outputDir = args[index + 1] ?? ''
    index += 1
  }
}

if (!outputDir) {
  throw new Error('missing --output-dir')
}

mkdirSync(outputDir, { recursive: true })
for (const name of ['htree.exe', 'htree-cashu.exe', 'git-remote-htree.exe']) {
  writeFileSync(`${outputDir}/${name}`, `${name}\n`)
}
process.stdout.write(`windows_helper:${outputDir}\n`)
EOF
chmod +x "${REPO_ROOT}/rust/scripts/build_windows_vm_artifacts.mjs"

cat >"${REPO_ROOT}/rust/scripts/publish_release.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
echo "publish_release:$*" >>"${TEST_LOG_DIR}/calls.log"
EOF
chmod +x "${REPO_ROOT}/rust/scripts/publish_release.sh"

cat >"${TMPDIR}/bin/htree" <<'EOF'
#!/bin/bash
set -euo pipefail
case "${1:-}" in
    add)
        echo "htree_add:$2" >>"${TEST_LOG_DIR}/calls.log"
        printf '  url: nhash1release\n'
        ;;
    push)
        echo "htree_push:$*" >>"${TEST_LOG_DIR}/calls.log"
        ;;
    user)
        printf 'npub1qqqqqqqqqqqqqqqqqqqqq\n'
        ;;
    *)
        echo "unexpected htree command: $*" >&2
        exit 1
        ;;
esac
EOF
chmod +x "${TMPDIR}/bin/htree"

cat >"${TMPDIR}/bin/haps" <<'EOF'
#!/bin/bash
set -euo pipefail
echo "haps:$*" >>"${TEST_LOG_DIR}/calls.log"
EOF
chmod +x "${TMPDIR}/bin/haps"

STDOUT_FILE="${TMPDIR}/release_to_htree_windows.stdout"
STDERR_FILE="${TMPDIR}/release_to_htree_windows.stderr"
PATH="${TMPDIR}/bin:$PATH" TEST_LOG_DIR="${TMPDIR}/logs" \
    "${REPO_ROOT}/rust/scripts/release_to_htree.sh" \
    --version v0.2.3 \
    --output-dir "${TMPDIR}/out" \
    --release-stage-dir "${TMPDIR}/release-stage" \
    --skip-cargo-publish \
    --skip-homebrew-tap \
    --skip-post-publish-install-checks >"${STDOUT_FILE}" 2>"${STDERR_FILE}"

grep -F "build:--version v0.2.3 --output-dir ${TMPDIR}/out --windows-artifacts-dir" "${TMPDIR}/logs/calls.log" >/dev/null
grep -F "windows_helper:" "${STDOUT_FILE}" >/dev/null
grep -F "Warning: skipping release installer generation because the full macOS/Linux archive set is not present." "${STDERR_FILE}" >/dev/null
test ! -f "${TMPDIR}/out/install.sh"
test -f "${TMPDIR}/out/hashtree-x86_64-pc-windows-msvc.zip"
test ! -f "${TMPDIR}/release-stage/install.sh"
test -f "${TMPDIR}/release-stage/assets/hashtree-x86_64-pc-windows-msvc.zip"
test -f "${TMPDIR}/release-stage/assets/build-inputs.json"
grep -F '"hashtree-cli": "0.2.3"' "${TMPDIR}/release-stage/release.json" >/dev/null
grep -F 'Windows x64 CLI' "${TMPDIR}/release-stage/notes.md" >/dev/null
grep -F "## Changelog" "${TMPDIR}/release-stage/notes.md" >/dev/null
grep -F "publish_release:v0.2.3 nhash1release releases/hashtree" "${TMPDIR}/logs/calls.log" >/dev/null

echo "test_release_to_htree_windows_vm.sh passed"
