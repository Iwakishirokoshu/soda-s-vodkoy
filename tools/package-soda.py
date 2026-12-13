"""Package a clean, tagged Windows build. Run from the repository root.

    python tools/package-soda.py v1.1.2 <larp-v1.3.1-windows-FULL.zip> <streamline-dir> <out-dir>

Use a fresh checkout. Build with LARP_BUILD set to the tag and LARP_COMMIT
set to the full commit hash. The launcher and runtime DLLs come from the
pinned LarpCity release. The executable and shaders are built here.
"""
import argparse
import hashlib
from pathlib import Path
import re
import subprocess
from zipfile import ZIP_DEFLATED, ZipFile

UPSTREAM = "646510D49837CAD8B7EFC6ADB5B48A7E1ABCAD36DA95A07BEE05CDE66E6DD7A8"
STREAMLINE = {
    "sl.dlss_g.dll": "3ED9538DF724993BEA8A050195A6A78B9C8C8A566D5B05ADE477AAB3C390E90F",
    "nvngx_dlssg.dll": "8D59D49B36410DD6B62FEF2503A5871D347415BD85D943FA0848563A95DD50C7",
    "sl.common.dll": "38EEA3B4209AFC455636EA372B5933D65FCC13BECEC6C84D101DCFC4D8648F75",
    "sl.interposer.dll": "B1D7395AEBD7B9722841D64DCF7433680020B6A8E421F851C16D5BA0C2182EDF",
    "sl.reflex.dll": "443577E869352436FF7EC8F4D9C90418D3E95368436CE219261E0F4F07A38122",
    "sl.pcl.dll": "5698C38E722318681F215C9FE68E45B9BEDD51378ACC699D8EEE26E961E57770"
}
RUNTIME = """
configure.cmd series-s.cmd series-x.cmd options.ini controls.example.ini
user.example.env user.example.ps1 bin/configure.ps1
bin/D3D12/D3D12Core.dll bin/D3D12/d3d12SDKLayers.dll
bin/dlss/nvngx_dlss.dll bin/dlss/nvngx_dlssd.dll bin/dlss/nvngx_dlssg.dll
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
    return (original.replace(marker, defaults.encode() + marker)
            .replace(b"LarpCity build line", b"soda build line")
            .replace(b"github.com/larpcity/larp/releases", b"github.com/thehexieoss/soda/releases"))


def package(tag, stock, streamline, output):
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
        "BUILD.txt": f"soda {tag}\r\nCommit {commit}\r\nlarp.exe SHA256 {digest(exe)}\r\n".encode(),
        "README.txt": (
            f"soda {tag} for Windows x64\r\nhttps://github.com/thehexieoss/soda/releases\r\n\r\n"
            "Start with FULL. Use UPDATE only with a compatible soda installation.\r\n"
            "Run configure.cmd and select the folder containing game_scarlett_master.exe.\r\n"
            "Launch series-x.cmd or series-s.cmd. Press F10 for graphics settings.\r\n"
            "Back up data before migrating saves. See logs\\play.log for diagnostics.\r\n"
            "Built on LarpCity v1.3.1 launcher and runtimes with Streamline 2.14.16.\r\n"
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
    for name in [*STREAMLINE, "nvngx_dlss.license.txt", "reflex.license.txt", "streamline.license.txt"]:
        data = (streamline / name).read_bytes()
        if name in STREAMLINE and digest(data) != STREAMLINE[name]:
            raise ValueError(f"Unexpected Streamline 2.14.16 DLL: {name}")
        full["bin/streamline/" + name] = data
    output.mkdir(parents=True, exist_ok=True)
    sums = []
    for kind, files in [("FULL", common | full), ("UPDATE", common)]:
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
    parser.add_argument("streamline", type=Path)
    parser.add_argument("output", type=Path)
    package(**vars(parser.parse_args()))
