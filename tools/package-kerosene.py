"""Build the optional Kerosene add-on without running upstream installers."""
import argparse
import hashlib
import io
from pathlib import Path
from urllib.request import urlopen
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

VERSION = "0.12.0-alpha"
NAME = f"Kerosene-{VERSION}-larp.zip"
URL = f"https://github.com/ACDevkit/Kerosene/releases/download/v{VERSION}/{NAME}"
SHA256 = "cae30419f28cccc600ffda81b626aa2141324d5e43047840299684163c37ce50"
ROOT = Path(__file__).resolve().parents[1]


def package(raw, output):
    if hashlib.sha256(raw).hexdigest() != SHA256:
        raise ValueError("Unexpected Kerosene archive SHA-256")
    files = {"Kerosene-RU.md": (ROOT / "docs/kerosene-ru.md").read_bytes()}
    with ZipFile(io.BytesIO(raw)) as src:
        for name in src.namelist():
            if name.endswith("/"):
                continue
            if name.startswith("licenses/"):
                dest = "licenses/Kerosene/" + name.removeprefix("licenses/")
            elif name in ("mods/ViceHook.dll", "mods/Kerosene.asi") or (
                name.startswith("mods/Kerosene/") and name.endswith((".png", ".ini", ".txt"))
            ):
                dest = "bin/" + name
            else:
                continue
            files[dest] = src.read(name)
    for name in ("ViceHook.dll", "Kerosene.asi", "Kerosene/locales/ru-RU.ini"):
        if not files.get("bin/mods/" + name):
            raise ValueError(f"Missing {name}")
    output.parent.mkdir(parents=True, exist_ok=True)
    with ZipFile(output, "w") as target:
        for name, data in sorted(files.items()):
            target.writestr(ZipInfo(name), data, compress_type=ZIP_DEFLATED)
    with ZipFile(output) as result:
        if result.testzip() is not None:
            raise ValueError("Add-on archive CRC check failed")
    print(output, len(files), hashlib.sha256(output.read_bytes()).hexdigest())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, help="Use a previously downloaded larp ZIP")
    parser.add_argument("--output", type=Path, default=ROOT / "target" / f"Soda-Vodka-Kerosene-{VERSION}.zip")
    args = parser.parse_args()
    if args.source:
        raw = args.source.read_bytes()
    else:
        with urlopen(URL, timeout=60) as download:
            raw = download.read(8 * 1024 * 1024)
    package(raw, args.output)
