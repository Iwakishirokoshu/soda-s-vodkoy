#!/usr/bin/env python3
"""Install the same production NVIDIA components as the soda Windows package."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import sys
import tempfile
import urllib.request
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "bin"


def matches(path, expected):
    if not path.is_file():
        return False
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest().upper() == expected


def install(archive=None, download=False):
    manifest = json.loads((BIN / "nvidia-runtime.json").read_text(encoding="utf-8"))
    pending = {}
    for name, digest in manifest["files"].items():
        if not re.fullmatch(r"(dlss|streamline)/[a-z0-9_.-]+\.(dll|txt|md)", name):
            raise ValueError(f"Invalid NVIDIA runtime filename {name}")
        target = BIN / name
        if target.parent.is_symlink() or target.is_symlink():
            raise ValueError(f"Refusing to replace a symlink at {target}")
        if not matches(target, digest):
            pending[name] = digest
    if not pending:
        return

    if not archive and not download:
        changed = [name for name in pending if (BIN / name).exists()]
        if changed:
            print("These NVIDIA files differ and will be replaced:", ", ".join(changed))
        print("NVIDIA terms apply. See https://github.com/NVIDIA/DLSS/blob/main/LICENSE.txt")
        print(manifest["url"])
        if input("Install DLSS and Streamline from NVIDIA (276 MB)? [y/N] ").strip().lower() not in ("y", "yes"):
            if changed:
                raise ValueError("NVIDIA file hash mismatch. No files replaced.")
            return

    with tempfile.TemporaryDirectory(dir=BIN, prefix=".soda-nvidia-") as staging:
        stage = Path(staging)
        if not archive:
            archive = stage / "sdk.zip"
            print("Downloading the NVIDIA x64 SDK from GitHub...", flush=True)
            with urllib.request.urlopen(manifest["url"], timeout=120) as response, archive.open("xb") as out:
                shutil.copyfileobj(response, out)
        if not matches(archive, manifest["sha256"]):
            raise ValueError("NVIDIA archive SHA-256 mismatch. No files installed.")
        with ZipFile(archive) as sdk:
            for name, digest in pending.items():
                target = stage / name
                target.parent.mkdir(exist_ok=True)
                member = {
                    "streamline/streamline.license.txt": "license.txt",
                    "streamline/3rd-party-licenses.md": "3rd-party-licenses.md",
                }.get(name, "bin/x64/" + target.name)
                with sdk.open(member) as source, target.open("xb") as out:
                    shutil.copyfileobj(source, out)
                if not matches(target, digest):
                    raise ValueError(f"SHA-256 mismatch for {name}. No files installed.")
        for name in pending:
            (BIN / name).parent.mkdir(exist_ok=True)
            (stage / name).replace(BIN / name)
        print("NVIDIA Streamline and DLSS installed. SHA-256 checks passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--archive", type=Path, help="Verify and install a local SDK ZIP")
    source.add_argument("--download", action="store_true", help="Download and install without prompting")
    try:
        install(**vars(parser.parse_args()))
    except (OSError, ValueError, KeyError, EOFError) as error:
        sys.exit(f"NVIDIA setup failed: {error}")
