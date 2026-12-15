"""Build a Windows bundle or a standalone Kerosene add-on without running upstream installers."""
import argparse
import hashlib
import io
import json
import re
from pathlib import Path
from urllib.request import urlopen
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

VERSION = "0.12.0-alpha"
NAME = f"Kerosene-{VERSION}-larp.zip"
URL = f"https://github.com/ACDevkit/Kerosene/releases/download/v{VERSION}/{NAME}"
SHA256 = "cae30419f28cccc600ffda81b626aa2141324d5e43047840299684163c37ce50"
ROOT = Path(__file__).resolve().parents[1]


FORMAT = re.compile(r"%(?:%|[-+#0]*\d*(?:\.\d+)?(?:ll|l|z)?[diuoxXfFeEgGcs])")


def parse_locale(raw):
    entries = {}
    for line in raw.decode("utf-8-sig").splitlines():
        if not line.strip() or line.lstrip().startswith(("#", ";")):
            continue
        key, value = line.split("=", 1)
        if key in entries:
            raise ValueError(f"Duplicate locale key {key}")
        entries[key] = value
    return entries


def russian_locale(files):
    prefix = "bin/mods/Kerosene/locales/"
    source = parse_locale(files[prefix + "en-US.ini"])
    target = parse_locale(files[prefix + "ru-RU.ini"])
    patch = json.loads((ROOT / "tools/kerosene-ru.json").read_text(encoding="utf-8"))
    if patch.keys() - source.keys():
        raise ValueError("Unexpected translation keys")
    target.update(patch)
    lines = ["# Kerosene 0.12.0-alpha / Soda x Vodka RU"]
    for key, original in source.items():
        value = target.get(key, "")
        if not value.strip() or "\n" in value or "\r" in value:
            raise ValueError(f"Missing or invalid translation for {key}")
        if FORMAT.findall(original) != FORMAT.findall(value) or "%n" in value:
            raise ValueError(f"Invalid placeholders for {key}")
        lines.append(f"{key}={value}")
    return ("\n".join(lines) + "\n").encode("utf-8")


def bundle(base, files):
    with ZipFile(base) as src:
        data = {n: src.read(n) for n in src.namelist() if not n.endswith("/")}
    prefix = "Soda-Vodka/" if "Soda-Vodka/START.cmd" in data else ""
    if prefix + "bin/larp.exe" not in data:
        raise ValueError("Expected a Soda x Vodka FULL or UPDATE archive")
    if prefix:
        files["bin/mods/Kerosene/settings.ini"] = b"language=ru-RU\r\n"
    for name, content in files.items():
        if prefix + name + ".disabled" in data:
            raise ValueError(f"Disabled copy in base archive: {name}")
        data[prefix + name] = content
    return data


def package(raw, output, base=None):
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
    files["bin/mods/Kerosene/locales/ru-RU.ini"] = russian_locale(files)
    if base:
        if base.resolve() == output.resolve():
            raise ValueError("Use a separate output path")
        files = bundle(base, files)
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
    parser.add_argument("--base", type=Path, help="Bundle with a Soda x Vodka Windows FULL or UPDATE ZIP")
    parser.add_argument("--source", type=Path, help="Use a previously downloaded larp ZIP")
    parser.add_argument("--output", type=Path, default=ROOT / "target" / f"Soda-Vodka-Kerosene-{VERSION}-RU.zip")
    args = parser.parse_args()
    if args.source:
        raw = args.source.read_bytes()
    else:
        with urlopen(URL, timeout=60) as download:
            raw = download.read(8 * 1024 * 1024)
    package(raw, args.output, args.base)
