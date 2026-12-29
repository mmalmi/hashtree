#!/usr/bin/env python3
"""Bind a staged binary release to the component versions in its tagged source."""
import json
from pathlib import Path
import sys
import tomllib


def bind(root, stage):
    versions = {}
    for name in ("hashtree-cli", "git-remote-htree", "hashtree-core", "hashtree-cashu-cli"):
        package = tomllib.loads((root / "rust/crates" / name / "Cargo.toml").read_text())["package"]
        if package["name"] != name:
            raise ValueError(f"Unexpected package in {name}")
        versions[name] = package["version"]
    path = stage / "release.json"
    manifest = json.loads(path.read_text())
    if manifest["tag"] != "v" + versions["hashtree-cli"]:
        raise ValueError("Release tag differs from hashtree-cli version")
    manifest["components"] = versions
    path.write_text(json.dumps(manifest, indent=2) + "\n")


if __name__ == "__main__":
    bind(Path(sys.argv[1]), Path(sys.argv[2]))
