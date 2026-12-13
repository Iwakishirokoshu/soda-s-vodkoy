"""Package a clean, tagged Windows build. Run from the repository root.

    python tools/package-soda.py v1.1.2 <larp-v1.3.1-windows-FULL.zip> <out-dir>

Use a fresh checkout. Build with LARP_BUILD set to the tag and LARP_COMMIT
set to the full commit hash. The launch scripts, D3D12, FSR and VC++ runtimes
come from the pinned LarpCity release. NVIDIA binaries are installed on first use. The executable and shaders are built here.
"""
import argparse
import hashlib
from pathlib import Path
import re
import subprocess
from zipfile import ZIP_DEFLATED, ZipFile

UPSTREAM = "646510D49837CAD8B7EFC6ADB5B48A7E1ABCAD36DA95A07BEE05CDE66E6DD7A8"
RUNTIME = """
configure.cmd series-s.cmd series-x.cmd options.ini controls.example.ini
user.example.env user.example.ps1 bin/configure.ps1
bin/D3D12/D3D12Core.dll bin/D3D12/d3d12SDKLayers.dll
bin/fsr/amd_fidelityfx_framegeneration_dx12.dll bin/fsr/amd_fidelityfx_loader_dx12.dll
bin/fsr/amd_fidelityfx_upscaler_dx12.dll
bin/msvcp140.dll bin/vcruntime140.dll bin/vcruntime140_1.dll
""".split()
SWITCHES = """
DEFER_LISTS DEFER_BATCH_COMPLETION_WAIT COALESCE_SENDS EARLY_SUBMIT HELD_SPLIT
HEAP_DIRECT OBJECT_DIRECT OBJECT_DIRECT_POOL BATCH_STAGING HEAP_PLAN_AHEAD
HEAP_QUEUE_INSTANCES RT_FAST_BUILD_TLAS RT_FAST_BUILD_DYNAMIC_BLAS
HOST_FLOAT FP16_FULL W32_BARRIER_OPT IEEE_MUL
""".split()


def digest(data):
    return hashlib.sha256(data).hexdigest().upper()


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def launcher(original):
    marker = b"$logs = Join-Path $here 'logs'"
    if original.count(marker) != 1:
        raise ValueError("Unexpected launch script")
    defaults = "".join(f"$env:LARP_{key} = '1'\r\n" for key in SWITCHES)
    defaults += "$env:LARP_PIPELINE_WAIT_MS = '8'\r\n"
    start = b"$p = Start-Process -FilePath (Join-Path $bin 'larp.exe')"
    if original.count(start) != 1:
        raise ValueError("Unexpected launch entry point")
    return (original.replace(marker, defaults.encode() + marker)
            .replace(start, b"& (Join-Path $bin 'install-nvidia.ps1')\r\n" + start)
            .replace(b"Set-Location $here", b"Set-Location -LiteralPath $here")
            .replace(b"LarpCity build line", b"soda build line")
            .replace(b"github.com/larpcity/larp/releases", b"github.com/thehexieoss/soda/releases"))


def package(tag, stock, output):
    if not re.fullmatch(r"v\d+\.\d+\.\d+", tag):
        raise ValueError("Expected vMAJOR.MINOR.PATCH")
    commit = git("rev-parse", "HEAD")
    if git("rev-parse", f"refs/tags/{tag}^{{commit}}") != commit or git("status", "--porcelain"):
        raise ValueError("Use a clean checkout of the requested tag")
    exe = Path("target/release/larp.exe").read_bytes()
    if tag.encode() not in exe or commit.encode() not in exe:
        raise ValueError("Rebuild with LARP_BUILD and LARP_COMMIT set")
    if digest(stock.read_bytes()) != UPSTREAM:
        raise ValueError("Expected the original LarpCity v1.3.1 Windows FULL archive")
    common = {
        "bin/larp.exe": exe,
        "bin/install-nvidia.ps1": Path("tools/install-nvidia.ps1").read_bytes(),
        "BUILD.txt": f"soda {tag}\r\nCommit {commit}\r\nlarp.exe SHA256 {digest(exe)}\r\n".encode(),
        "README.txt": (
            f"soda {tag} for Windows x64\r\nhttps://github.com/thehexieoss/soda/releases\r\n\r\n"
            "Start with FULL. Use UPDATE only with a compatible soda installation.\r\n"
            "Run configure.cmd and select the folder containing game_scarlett_master.exe.\r\n"
            "Launch series-x.cmd or series-s.cmd. Press F10 for graphics settings.\r\n"
            "Back up data before migrating saves. See logs\\play.log for diagnostics.\r\n"
            "First launch offers to download DLSS and Streamline 2.14.16 directly from NVIDIA\r\n"
            "on GitHub (276 MB). Choose Y to install or N to skip for this launch.\r\n"
            "The script checks SHA-256 before installation. Verified files work offline.\r\n"
            f"Offline setup and licenses at https://github.com/thehexieoss/soda/blob/{tag}/docs/releases.md\r\n"
            f"Source and credits at https://github.com/thehexieoss/soda/tree/{tag}\r\n"
        ).encode(),
        "LICENSE.txt": Path("LICENSE").read_bytes(),
        "licenses/D3D12MA-LICENSE.txt": Path("crates/larp-gpu/d3d12ma/LICENSE.txt").read_bytes(),
        "licenses/D3D12MA-NOTICES.txt": Path("crates/larp-gpu/d3d12ma/NOTICES.txt").read_bytes(),
        "licenses/NIS-LICENSE.txt": Path("crates/larp-gpu/src/nis/LICENSE.txt").read_bytes(),
    }
    shaders = Path("target/shader-replace")
    for path in sorted(shaders.rglob("*")):
        if path.suffix in {".dxil", ".views", ".interface"}:
            common["bin/" + path.relative_to("target").as_posix()] = path.read_bytes()
    for path in Path("shaders/replace").glob("*"):
        if path.suffix in {".hlsl", ".views", ".interface"}:
            compiled = path.with_suffix(".dxil") if path.suffix == ".hlsl" else path
            if not common.get("bin/shader-replace/" + compiled.name):
                raise ValueError(f"Missing replacement for {path.name}")
    with ZipFile(stock) as zip_in:
        common["bin/launch.ps1"] = launcher(zip_in.read("Larp/bin/launch.ps1"))
        full = {name: zip_in.read("Larp/" + name) for name in RUNTIME}
    full["controls.example.ini"] = full["controls.example.ini"].replace(b"LarpCity", b"soda")
    output.mkdir(parents=True, exist_ok=True)
    sums = []
    for kind, files in [("FULL", common | full), ("UPDATE", common)]:
        for name in files:
            if re.search(r"(^|/)(dlss/|streamline/|nvngx[^/]*\.dll$|sl\.[^/]*\.dll$)", name, re.I):
                raise ValueError(f"NVIDIA runtime cannot be bundled: {name}")
        path = output / f"soda-{tag}-windows-{kind}.zip"
        with ZipFile(path, "x", ZIP_DEFLATED, compresslevel=6) as archive:
            for name, data in sorted(files.items()):
                archive.writestr("Larp/" + name, data)
        sums.append(f"{digest(path.read_bytes())}  {path.name}\n")
    with (output / "SHA256SUMS.txt").open("x", encoding="ascii", newline="\n") as out:
        out.writelines(sums)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("stock", type=Path)
    parser.add_argument("output", type=Path)
    package(**vars(parser.parse_args()))
