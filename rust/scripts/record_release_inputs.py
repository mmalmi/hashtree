"""Record local SDK versions separately from the tagged rebuild recipe."""
import hashlib
import json
from pathlib import Path
import platform
import re
import subprocess
import sys


def command(*args):
    return subprocess.check_output(args, text=True).strip()


def record(root, output, windows_dir):
    lock = (root / "rust/release-inputs.json").read_bytes()
    inputs = json.loads(lock)
    local = {"recipe_sha256": hashlib.sha256(lock).hexdigest()}
    if any(output.glob("hashtree-*-apple-darwin.tar.gz")):
        xcode, build = command("xcodebuild", "-version").splitlines()
        local["macos"] = {
            "arch": platform.machine(),
            "version": command("sw_vers", "-productVersion"),
            "build": command("sw_vers", "-buildVersion"),
            "sdk_version": command("xcrun", "--sdk", "macosx", "--show-sdk-version"),
            "xcode_version": xcode.removeprefix("Xcode "),
            "xcode_build": build.removeprefix("Build version "),
        }
    if (output / "hashtree-x86_64-pc-windows-msvc.zip").exists():
        if not windows_dir:
            raise ValueError("Provide the Windows artifacts directory with windows-sdk.json")
        sdk = json.loads((Path(windows_dir) / "windows-sdk.json").read_text(encoding="utf-8-sig"))
        fields = ("msvc_tools_version", "windows_sdk_version", "visual_studio_version", "windows_build")
        if any(not re.fullmatch(r"[0-9]+(?:\.[0-9]+)+", sdk.get(k, "")) for k in fields):
            raise ValueError("Invalid Windows SDK versions")
        local["windows"] = {key: sdk[key] for key in fields}
    inputs["local_build"] = local
    (output / "build-inputs.json").write_text(json.dumps(inputs, indent=2) + "\n")


if __name__ == "__main__":
    record(Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3])
