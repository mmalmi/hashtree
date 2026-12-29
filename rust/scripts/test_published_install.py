#!/usr/bin/env python3
"""Regression checks for canonical and GitHub published asset layouts."""

import json
from pathlib import Path
import tempfile
import unittest
from verify_published_install import published_asset_url


class PublishedAssetUrls(unittest.TestCase):
    def test_canonical_directory_keeps_assets_prefix(self):
        self.assertEqual(
            published_asset_url("https://example.test/v0.3.1/", "", "cli.tar.gz", "assets/cli.tar.gz"),
            "https://example.test/v0.3.1/assets/cli.tar.gz",
        )

    def test_github_archive_uses_explicit_flat_directory(self):
        base = "https://github.com/mmalmi/hashtree/releases/download/v0.3.1"
        self.assertEqual(published_asset_url(base, base, "cli.tar.gz", "assets/cli.tar.gz"),
                         base + "/cli.tar.gz")

    def test_manifest_stays_at_the_release_root(self):
        self.assertEqual(
            published_asset_url("https://example.test/release", "https://example.test/assets",
                                "release.json", "release.json"),
            "https://example.test/release/release.json",
        )

    def test_windows_sdk_metadata_only_records_verified_fields(self):
        from record_release_inputs import record
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "rust").mkdir()
            (root / "rust/release-inputs.json").write_text('{"schema": 1}')
            (root / "hashtree-x86_64-pc-windows-msvc.zip").touch()
            sdk = {"windows_build": "26100.1234", "msvc_tools_version": "14.44.35207",
                   "visual_studio_version": "17.14.123.4", "windows_sdk_version": "10.0.26100.0"}
            path = root / "windows-sdk.json"
            path.write_text(json.dumps({**sdk, "hostname": "private"}), encoding="utf-8-sig")
            record(root, root, root)
            result = json.loads((root / "build-inputs.json").read_text())
            self.assertEqual(result["schema"], 1)
            self.assertEqual(result["local_build"]["windows"], sdk)
            path.write_text(json.dumps({**sdk, "windows_build": "unknown"}))
            with self.assertRaisesRegex(ValueError, "Invalid Windows SDK"):
                record(root, root, root)

    def test_local_release_binds_component_versions(self):
        from bind_release_components import bind
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            versions = {"hashtree-cli": "0.3.1", "git-remote-htree": "0.3.0",
                        "hashtree-core": "0.3.0", "hashtree-cashu-cli": "0.3.0"}
            for name, version in versions.items():
                package = root / "rust/crates" / name
                package.mkdir(parents=True)
                (package / "Cargo.toml").write_text(
                    f'[package]\nname = "{name}"\nversion = "{version}"\n')
            (root / "staged-release").mkdir()
            (root / "staged-release/release.json").write_text(json.dumps(
                {"tag": "v0.3.1", "commit": "a" * 40, "assets": [], "notes_file": "notes.md"}))
            notes = b"## Installation\r\n\nPinned release notes.\n"
            (root / "staged-release/notes.md").write_bytes(notes)
            bind(root, root / "staged-release")
            result = json.loads((root / "staged-release/release.json").read_text())
            self.assertEqual(result["components"], versions)
            self.assertEqual(result["tag"], "v0.3.1")
            self.assertTrue((root / "staged-release/release.json").read_bytes().endswith(b"\n"))
            self.assertEqual((root / "staged-release" / result["notes_file"]).read_bytes(), notes)
            result["tag"] = "v0.3.2"
            (root / "staged-release/release.json").write_text(json.dumps(result))
            with self.assertRaisesRegex(ValueError, "tag differs"):
                bind(root, root / "staged-release")


if __name__ == "__main__":
    unittest.main()
