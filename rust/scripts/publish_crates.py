"""Publish workspace crates in dependency order, resuming an interrupted release."""
import argparse
from email.utils import parsedate_to_datetime
from graphlib import TopologicalSorter
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import time
from urllib.error import HTTPError
import urllib.request


RATE_LIMIT_RE = re.compile(r"status 429\b|429 Too Many Requests")
RETRY_AFTER_RE = re.compile(
    r"Please try again after ([A-Za-z]{3},\s+\d{1,2}\s+[A-Za-z]{3}\s+\d{4}\s+\d{2}:\d{2}:\d{2}\s+GMT)"
)
DEFAULT_RATE_LIMIT_WAIT_SECONDS = 65.0
MAX_RATE_LIMIT_WAIT_SECONDS = 900.0
MAX_RATE_LIMIT_RETRIES = 5
INDEX_VISIBILITY_TIMEOUT_SECONDS = 120.0
INDEX_POLL_INTERVAL_SECONDS = 2.0


def registry_read(url):
    request = urllib.request.Request(url, headers={"User-Agent": "hashtree-crate-publisher"})
    with urllib.request.urlopen(request, timeout=30) as response:
        return response.read()


def registry_checksum(name, version):
    lower = name.lower()
    prefix = (str(len(lower)) if len(lower) <= 2 else
              f"3/{lower[0]}" if len(lower) == 3 else f"{lower[:2]}/{lower[2:4]}")
    try:
        index = registry_read(f"https://index.crates.io/{prefix}/{lower}")
    except HTTPError as error:
        if error.code == 404:
            return None
        raise
    versions = [entry for line in index.splitlines() if line
                for entry in [json.loads(line)] if entry["vers"] == version]
    if not versions:
        return None
    if len(versions) != 1 or versions[0]["name"] != name or versions[0]["yanked"] is not False:
        raise ValueError(f"ambiguous, incorrect or yanked index record for {name}@{version}")
    checksum = versions[0]["cksum"]
    if not isinstance(checksum, str) or not re.fullmatch("[0-9a-f]{64}", checksum):
        raise ValueError(f"invalid registry checksum for {name}@{version}")
    return checksum


def package_members(data, root):
    """Compare the files Cargo ships, including executable modes and generated locks."""
    members = {}
    revision = None
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
        for member in archive:
            if not member.name.startswith(root + "/"):
                raise ValueError(f"unexpected path in {root} package")
            path = member.name[len(root) + 1:]
            if path in members or any(part in ("", ".", "..") for part in path.split("/")):
                raise ValueError(f"invalid or duplicate member in {root} package")
            if member.isdir():
                members[path] = ("directory", member.mode)
                continue
            if not member.isfile():
                raise ValueError(f"unsupported archive member {path}")
            with archive.extractfile(member) as content:
                body = content.read()
            if path == ".cargo_vcs_info.json":
                # Cargo records the workspace checkout, even for a crate whose
                # inputs were carried forward byte-for-byte from an earlier tag.
                vcs = json.loads(body)
                revision = vcs["git"].pop("sha1")
                if not isinstance(revision, str) or not re.fullmatch("[0-9a-f]{40}", revision) or vcs["git"].get("dirty", False):
                    raise ValueError(f"invalid or dirty Cargo VCS record for {root}")
                body = json.dumps(vcs, sort_keys=True).encode()
            members[path] = ("file", member.mode, hashlib.sha256(body).digest())
    if "Cargo.toml" not in members:
        raise ValueError(f"missing packaged manifest in {root}")
    return members, revision


def verified_existing(name, version, package_dir):
    spec = f"{name}@{version}"
    checksum = registry_checksum(name, version)
    if checksum is None:
        return False
    root = f"{name}-{version}"
    local = (package_dir / f"{root}.crate").read_bytes()
    if hashlib.sha256(local).hexdigest() == checksum:
        print(f"{spec} already published with matching SHA-256 {checksum}")
        return True
    public = registry_read(f"https://static.crates.io/crates/{name}/{root}.crate")
    if hashlib.sha256(public).hexdigest() != checksum:
        raise ValueError(f"registry download checksum mismatch for {spec}")
    wanted, current_revision = package_members(local, root)
    existing, published_revision = package_members(public, root)
    if wanted != existing:
        paths = sorted(path for path in wanted.keys() | existing.keys() if wanted.get(path) != existing.get(path))
        raise ValueError(f"{spec} already exists with different package contents: {', '.join(paths[:10])}")
    print(f"{spec} retaining registry SHA-256 {checksum}; packaged files match "
          f"(registry checkout {published_revision}, candidate checkout {current_revision})")
    return True


def rate_limit_delay(output, now=None):
    if not RATE_LIMIT_RE.search(output):
        return None
    match = RETRY_AFTER_RE.search(output)
    if match:
        current_time = time.time if now is None else now
        retry_at = parsedate_to_datetime(match.group(1)).timestamp()
        delay = retry_at - current_time() + 2.0
        return max(5.0, min(delay, MAX_RATE_LIMIT_WAIT_SECONDS))
    return DEFAULT_RATE_LIMIT_WAIT_SECONDS


def wait_for_registry(name, version, timeout=INDEX_VISIBILITY_TIMEOUT_SECONDS,
                      interval=INDEX_POLL_INTERVAL_SECONDS,
                      sleep=None, monotonic=None):
    sleep_fn = time.sleep if sleep is None else sleep
    monotonic_fn = time.monotonic if monotonic is None else monotonic
    deadline = monotonic_fn() + timeout
    while True:
        if registry_checksum(name, version) is not None:
            return
        remaining = deadline - monotonic_fn()
        if remaining <= 0:
            raise TimeoutError(
                f"{name}@{version} did not appear on crates.io index within {int(timeout)}s"
            )
        sleep_fn(min(interval, remaining))


def publish_env():
    env = os.environ.copy()
    env.setdefault("CARGO_INCREMENTAL", "0")
    env.setdefault("CARGO_PROFILE_DEV_DEBUG", "0")
    return env


def publish_release(plan, crates, flags, graph=None, sleep=None,
                    now=None, monotonic=None, allow_dirty=False):
    # Stage unpublished packages together so Cargo can resolve dependencies
    # which have yet to be published. Verify already-published crates whose
    # workspace dependencies are also on crates.io in isolation so Cargo keeps
    # the registry checksums in their generated Cargo.lock rather than
    # substituting a freshly packaged local sibling with a new VCS sha1.
    sleep_fn = time.sleep if sleep is None else sleep
    env = publish_env()
    package_flags = ["cargo", "package", "--locked", "--no-verify", "--registry", "crates-io"]
    if allow_dirty:
        package_flags.append("--allow-dirty")

    existing = {name: registry_checksum(name, crates[name]["version"]) for name in plan}
    isolated_existing = set()
    for name in plan:
        deps = () if graph is None else graph.get(name, ())
        if existing[name] is not None and all(dep in isolated_existing for dep in deps):
            isolated_existing.add(name)

    with tempfile.TemporaryDirectory(prefix="hashtree-publish-") as target:
        target_path = Path(target)
        for index, name in enumerate(plan):
            if name not in isolated_existing:
                continue
            version = crates[name]["version"]
            crate_target = target_path / f"existing-{index}"
            subprocess.run(
                package_flags + ["--target-dir", str(crate_target), "-p", name],
                check=True, env=env,
            )
            if not verified_existing(name, version, crate_target / "package"):
                raise ValueError(f"{name}@{version} disappeared from crates.io index during verification")

        remaining = [name for name in plan if name not in isolated_existing]
        pending = []
        package_dir = target_path / "package"
        if remaining:
            subprocess.run(
                package_flags + ["--target-dir", target]
                + [arg for name in remaining for arg in ("-p", name)],
                check=True, env=env,
            )
            for name in remaining:
                version = crates[name]["version"]
                if not verified_existing(name, version, package_dir):
                    pending.append((name, version))

        for index, (name, version) in enumerate(pending):
            spec = f"{name}@{version}"
            duplicate = rf"^error: crate {re.escape(spec)} already exists on crates\.io index$"
            attempts = 0
            published_now = False
            while True:
                print(f"Publishing {spec}", flush=True)
                result = subprocess.run(flags + ["-p", name], stdout=subprocess.PIPE,
                                        stderr=subprocess.STDOUT, text=True, env=env)
                if result.returncode == 0:
                    print(result.stdout, end="")
                    published_now = True
                    break
                if re.search(duplicate, result.stdout, re.MULTILINE) and verified_existing(name, version, package_dir):
                    break
                delay = rate_limit_delay(result.stdout, now=now)
                if delay is not None and attempts < MAX_RATE_LIMIT_RETRIES:
                    attempts += 1
                    print(f"Rate limited publishing {spec}; waiting {delay:.0f}s before retry {attempts}/{MAX_RATE_LIMIT_RETRIES}",
                          flush=True)
                    sleep_fn(delay)
                    continue
                sys.exit(result.stdout)

            needs_index_wait = (
                name == "hashtree-cli"
                or (graph is None and index < len(pending) - 1)
                or (graph is not None and any(name in graph.get(other, ()) for other, _ in pending[index + 1:]))
            )
            if published_now and needs_index_wait:
                wait_for_registry(name, version, sleep=sleep_fn, monotonic=monotonic)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--plan", action="store_true")
    mode.add_argument("--dry-run", action="store_true")
    parser.add_argument("--version", metavar="TAG", help="Expected CLI release tag")
    args = parser.parse_args()
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
    ))
    crates = {p["name"]: p for p in metadata["packages"]
              if p["publish"] is None or "crates-io" in p["publish"]}
    version = crates["hashtree-cli"]["version"]
    if args.version and args.version != "v" + version:
        parser.error(f"requested {args.version}, but hashtree-cli is v{version}")

    graph = {name: sorted({d["name"] for d in p["dependencies"]
                           if d.get("path") and d["name"] in crates
                           and (d["kind"] != "dev" or d["req"] != "*")})
             for name, p in sorted(crates.items())}
    plan = list(TopologicalSorter(graph).static_order())
    if args.plan:
        print("\n".join(plan))
        return

    flags = ["cargo", "publish", "--color", "never", "--locked", "--registry", "crates-io"]
    if args.dry_run:
        # Cargo stages the unpublished dependencies together for verification.
        subprocess.run(flags + ["--dry-run", "--allow-dirty"] +
                       [arg for name in plan for arg in ("-p", name)], check=True, env=publish_env())
        return

    try:
        publish_release(plan, crates, flags, graph=graph)
    except (OSError, ValueError, KeyError, tarfile.TarError, TimeoutError) as error:
        sys.exit(f"Cannot verify registry release: {error}")


if __name__ == "__main__":
    main()
