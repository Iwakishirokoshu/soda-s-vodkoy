# Soda × Vodka

**[Обновить SV.5 до SV.6](https://github.com/Iwakishirokoshu/soda-s-vodkoy/releases/download/v1.1.4-sv.6/Soda-Vodka-Windows-UPDATE.zip)** — закройте игру и лаунчер, распакуйте содержимое ZIP рядом с `START.cmd` с заменой файлов.

**[Скачать Windows FULL с управлением Vodka и стилями DLSS 5](https://github.com/Iwakishirokoshu/soda-s-vodkoy/releases/download/v1.1.4-sv.6/Soda-Vodka-Windows-FULL.zip)** — распакуйте и запустите `START.cmd`.

**[Kerosene 0.12.0-alpha для сюжетного режима](https://github.com/Iwakishirokoshu/soda-s-vodkoy/releases/download/v1.1.4-sv.6/Soda-Vodka-Kerosene-0.12.0-alpha-RU.zip)** · [Установка и отключение](docs/kerosene-ru.md). Отдельное дополнение для SV.6. В UPDATE уже есть перевод для установленного Kerosene 0.12.0-alpha. Откройте F4 → Settings → Language → Русский и перезапустите игру. Для сборки архива выполните `python tools/package-kerosene.py`.

**[Сборка и установка лаунчера с DLSS 5 на Windows](docs/soda-launcher-ru.md)** · [Исходники лаунчера](launcher) · [Скрипт сборки](tools/build-soda-launcher.ps1)

This fork adds a Windows launcher and experimental neural rendering to Soda. Build with `./tools/build-soda-launcher.ps1` in PowerShell. Extract `target/soda-launcher-release.zip` into the `Larp` directory of a matching Windows FULL installation and run `bin/Soda-Launcher.exe`. The original Soda releases linked below provide the base installation only.

## Upstream Soda documentation

# soda

**soda** is a fork of [LarpCity](https://github.com/larpcity/larp), an Xbox Series compatibility layer. It runs on Windows x64 and has experimental [Linux and SteamOS support through Proton](#linux-and-steamos). It focuses on higher rendered frame rates, steadier frame times and image quality on NVIDIA RTX hardware.

**[Download soda v1.1.4](https://github.com/thehexieoss/soda/releases/tag/v1.1.4)** · [Windows](#windows-x64) · [Linux / Proton](#linux-and-steamos) · [Road benchmark](#road-benchmark) · [Build from source](#building-from-source)

In an earlier RTX 5090 road test, [development build df80b2fe](https://github.com/thehexieoss/soda/commit/df80b2fe) averaged **51.51 FPS** versus **34.42 FPS** for LarpCity v1.3.1. Frame Generation and Ray Reconstruction were off in both runs. Peak sampled VRAM was **2,522 MB higher** in the soda run.

> You need your own unpacked copy of the game. soda contains no game files, saves or prebuilt shader caches. The project is independent of the game's developer and publisher.

## What changed in v1.1.4

- The renderer refreshes stale buffer views after memory reuse, checks meshlet indices and fixes sun shadow tile counting.
- Shader translation and command recording now reuse more buffer bindings. Streaming reuses temporary storage and moves part of mip preparation off the submission thread.
- **F10 → Picture → Depth of field** lets you disable lens blur. Restart after changing it. Shader changes can cause a cache rebuild on the first launch after updating.

Windows AMD and Linux/Proton gameplay have not been tested for v1.1.4. Linux support remains experimental.

## Quick start

| Platform | First install | Update an existing soda install |
|---|---|---|
| Windows x64 | [**FULL**](https://github.com/thehexieoss/soda/releases/download/v1.1.4/soda-v1.1.4-windows-FULL.zip) | [UPDATE](https://github.com/thehexieoss/soda/releases/download/v1.1.4/soda-v1.1.4-windows-UPDATE.zip) |
| Linux / SteamOS x64 via Proton (experimental) | [**FULL**](https://github.com/thehexieoss/soda/releases/download/v1.1.4/soda-v1.1.4-linux-proton-FULL.zip) | [UPDATE](https://github.com/thehexieoss/soda/releases/download/v1.1.4/soda-v1.1.4-linux-proton-UPDATE.zip) |

Use **FULL** when moving from another fork. Download [SHA256SUMS.txt](https://github.com/thehexieoss/soda/releases/download/v1.1.4/SHA256SUMS.txt) to [verify your ZIP](docs/releases.md). Both platforms use the same executable and shaders. GitHub's automatic source archives require a build.

### Windows x64

1. Extract the Windows **FULL** ZIP to a new folder outside the game directory.
2. Open `Larp` and run `configure.cmd`. Choose the folder containing `game_scarlett_master.exe`.
3. Run `series-x.cmd` for the profile used in our benchmark, or `series-s.cmd` for a lighter profile.
4. For DLSS and Streamline, press **Y** when prompted. The startup script downloads one [official NVIDIA ZIP](https://github.com/NVIDIA-RTX/Streamline/releases/tag/v2.14.16) (276 MB) and verifies the archive and each installed file with SHA-256. Press **N** to skip setup for this launch and use FSR. [Offline installation](docs/releases.md#nvidia-runtime-setup) is also supported.
5. Allow the initial shader and pipeline warm-up to finish. Press **F10** for graphics and controls. Start with **DLSS Performance** at 4K. Adjust the frame cap and streaming budget in `options.ini`.

The executable stays named `larp.exe` for compatibility with launchers and driver profiles. Keep `bin`, `data` and `cache` together. Back up `data` before migrating saves. See the [release guide](docs/releases.md) for updates and verification.

## Linux and SteamOS

The [Linux scripts](linux/) handle Proton, paths, the Wine prefix and graphics libraries. Start with **Linux FULL** if you previously used soda files over a LarpCity installation. See the [source build guide](docs/linux.md#building-from-source) for cross-compilation.

Install Proton Experimental through Steam, `umu-launcher`, `winetricks`, `curl`, `cabextract`, Python 3 and a Vulkan driver. Extract the Linux FULL archive into a writable folder and run these commands from `Larp/`.

```bash
./linux/setup.sh
./linux/run.sh "/path/to/game/game_scarlett_master.exe"
```

Append `--console series-s` for Series S. Use `./linux/setup.sh --check` to check dependencies. See [Linux setup](docs/linux.md) for NVIDIA downloads, existing saves, config paths and logs. Back up your LarpCity saves first if you already use it. Windows and Linux UPDATE packages each require their own platform's FULL installation.

## Performance defaults

Starting with v1.1.3, builds embed the [soda performance profile](apps/larp/soda-defaults.env) in `larp.exe`. Running the executable directly or through Proton applies the same defaults as the Windows startup scripts. Each setting takes effect only where the hardware and driver support it. When updating from v1.1.2, replace the startup scripts and executable together.

The v1.1.4 profile enables overlapping disjoint heap writes and direct scatter on eligible submissions. Set `LARP_HEAP_DIRECT_OVERLAP=0` or `LARP_SCATTER_DIRECT=0` to disable these paths individually. Experimental scoped copy barriers remain off by default.

An existing environment value wins, including `0`. For example, to disable direct object uploads, put `LARP_OBJECT_DIRECT=0` in `Larp\user.env` on Windows or in `~/.config/larp/linux.env` with the LarpCity Linux scripts. Remove the override to restore the default. Changing shader settings can cause a cache rebuild.

Run `larp.exe config` to check the profile for the current environment. For a scripted launch, check the `launch` line in `play.log` after the script has applied your overrides. The profile leaves resolution, upscaling, FG, RR and streaming budgets to the runtime and your settings.

## How soda differs from LarpCity

These changes are relative to the upstream base at `1414bcaf`. soda combines its own changes with selected upstream pull requests and work from other forks. The performance comparison below uses the published LarpCity v1.3.1 build.

| Area | Changes in soda |
|---|---|
| CPU frame preparation | Reuses mapped upload buffers and per-worker command signatures. Reduces repeated descriptor lookups and avoids redundant command-list resets. |
| GPU scheduling | Can [submit independent work early](crates/larp-gpu/src/host/sendprep/early.rs) and [plan heap uploads](crates/larp-gpu/src/heapfeed/planning.rs) while other command lists are still being recorded. |
| Shader work | Optimizes selected vehicle, foliage and shadow shaders. Moves repeated reads out of loops and folds eligible mesh work into a single 32-lane wave. |
| Foliage and horizon | Uses updated foliage pixel shaders with locally optimized mesh shaders. Bounds atmospheric fog tile lists to address bright rectangles near the horizon. |
| DLSS and presentation | Adds [Ray Reconstruction](crates/larp-gpu/src/rr.rs), RCAS and CAS sharpening, plus an optional [parallel Streamline presenter](crates/larp-gpu/src/slfg/parallel.rs) with separate HUD composition. |
| Streaming and diagnostics | Supports larger streaming budgets and [submission traces](crates/larp-gpu/src/submit_trace.rs) for investigating long frames. |

## Road benchmark

**Ryzen 9 9950X3D · GeForce RTX 5090 · NVIDIA 621.40 · Series X · 3840 × 2160 · DLSS Performance, preset M**

| Metric | [LarpCity v1.3.1](https://github.com/larpcity/larp/releases/tag/v1.3.1) | soda [`df80b2fe`](https://github.com/thehexieoss/soda/commit/df80b2fe) | Change |
|---|---:|---:|---:|
| Rendered FPS | 34.42 | **51.51** | +49.7% |
| Mean frame time | 29.06 ms | **19.41 ms** | −33.2% |
| Median of 5-second p99 frame times | 41.05 ms | **23.50 ms** | −42.8% |
| Longest frame | 115.2 ms | **36.7 ms** | −68.1% |
| 5-second windows with a frame ≥40 ms | 10/12 | **0/12** | −10 windows |
| CPU preparation per frame | 8.83 ms | **3.28 ms** | −62.8% |
| Estimated GPU busy time | 68.3% | **79.0%** | +10.7 percentage points |
| Peak sampled VRAM | 9,707 MB | 12,229 MB | +26.0% |

We measured one driving segment per build from the same save. Both used a 60 FPS cap, the standard streaming budget and a 1,024 MiB NVIDIA shader heap. Frame Generation, Ray Reconstruction, extra sharpening, TAA and motion blur were off.

**Scope.** These results describe the tested development build on this route. The measurements predate v1.1.3 and its Linux support. Traffic, camera position, drivers and hardware can change the results.

<details>
<summary>How we matched the runs and calculated the numbers</summary>

We used the second LarpCity drive as the reference and matched 12 consecutive windows of about five seconds by draw count. The two samples averaged 10,143 and 10,157 draws per frame across those windows. Neither log reported pending pipelines at the sample boundaries. soda was faster in all 12 pairs.

The host logs recorded 2,096 frames in 60.90 seconds for LarpCity and 3,123 in 60.63 seconds for soda. FPS is total frames divided by elapsed time. The p99 row is the median of the 12 window percentiles. A window with several long frames counts once in the ≥40 ms row. CPU preparation is weighted by frames. GPU busy time is the runtime's queue-based estimate, weighted by elapsed time.

</details>

<details>
<summary>Settings used for the soda run</summary>

The graphics settings above were shared. These switches describe the tested soda configuration. Some affect shader compilation or memory use. For a first install, start with the packaged defaults. The launcher reads one `NAME=value` per line from `Larp\user.env`.

```ini
LARP_RESOLUTION=3840x2160
LARP_FRAME_RATE=60
LARP_UPSCALER=dlss
LARP_UPSCALER_SCALE=performance
LARP_FRAME_GENERATION=off
LARP_RR=0
LARP_TITLE_DENOISERS=1
LARP_CARD_TIMES=0
LARP_SUBRENDER_WORKERS=8
LARP_DEFER_LISTS=1
LARP_DEFER_BATCH_COMPLETION_WAIT=1
LARP_COALESCE_SENDS=1
LARP_EARLY_SUBMIT=1
LARP_HELD_SPLIT=1
LARP_HEAP_DIRECT=1
LARP_OBJECT_DIRECT=1
LARP_OBJECT_DIRECT_POOL=1
LARP_BATCH_STAGING=1
LARP_HEAP_PLAN_AHEAD=1
LARP_HEAP_QUEUE_INSTANCES=1
LARP_PIPELINE_WAIT_MS=8
LARP_RT_FAST_BUILD_TLAS=1
LARP_RT_FAST_BUILD_DYNAMIC_BLAS=1
LARP_RT_POSITIONS_MB=3072
LARP_DSTORAGE_STAGING_MB=256
LARP_HOST_FLOAT=1
LARP_FP16_FULL=1
LARP_W32_BARRIER_OPT=1
LARP_IEEE_MUL=1
```

</details>

## DLSS, Ray Reconstruction and Frame Generation

| Option | How to use it |
|---|---|
| **DLSS Super Resolution** | Open **F10** and select DLSS. Performance favors frame rate at 4K. Quality renders at a higher internal resolution. |
| **Ray Reconstruction (RR)** | Enable **Ray Reconstruction** with DLSS and restart. RR uses `nvngx_dlssd.dll` and falls back to Super Resolution on frames missing required inputs. |
| **Sharpening** | Choose RCAS, CAS or NVIDIA Image Scaling under **DLSS sharpening filter**. Set **Upscaler sharpening** to zero to disable sharpening. |
| **Frame Generation (FG)** | On supported hardware, select the DLSS frame generator and choose a multiplier in **F10**. Leave FG off when comparing rendered FPS. |

All four archives omit the NVIDIA DLLs. On Linux, see [NVIDIA setup](docs/linux.md#nvidia-runtime). The [PowerShell setup script](tools/install-nvidia.ps1) installs Streamline 2.14.16 in `bin\streamline` and DLSS 310.9.16 in `bin\dlss`. It checks the installed files locally on subsequent starts. Once verified, these files need no further downloads.

To try the parallel presentation path, add `LARP_FG_BACKEND=streamline-parallel` to `user.env`, restart and enable DLSS Frame Generation. For standard Streamline, use `LARP_FG_BACKEND=streamline`. Remove the override to return control to the menu. The backend setting controls **frame generation**. RR uses NGX independently.

## Compatibility and troubleshooting

- **Tested configuration.** Windows x64, DirectX 12 and NVIDIA RTX. The benchmark covers one RTX 5090 system. Linux support is experimental. The Windows benchmark does not establish performance or visual quality under Proton.
- **First launch.** Shader translation and pipeline creation can temporarily reduce FPS. Keep the cache between launches and compare performance on a repeat drive.
- **Visual issues.** Reflections on water can still look noisy. Foliage and shadow transitions may be visible at a distance. If you see a regression, include the location, time of day and whether RR or FG was active.
- **Startup or rendering failures.** Check `logs\play.log` for the build name, selected GPU, driver and active settings. If using a source build, verify the runtime folders and compiled shaders first.

For a reproducible problem, include the build, GPU, driver, Series S/X profile, changed settings and cache state. Run `.\bin\larp.exe zip-logs` from `Larp` and review the archive before sharing it. Report soda-specific issues in [this repository](https://github.com/thehexieoss/soda/issues).

## Building from source

Use Windows x64, the [pinned Rust toolchain](rust-toolchain.toml), Visual Studio 2022 C++ Build Tools and a Windows SDK containing `dxc.exe`. Set `DXC` to the compiler path if the build cannot find it.

```powershell
cargo build --locked --release -p larp --bin larp
```

With the default Cargo target directory, this produces `target\release\larp.exe` and the compiled `target\shader-replace\` folder. To test a local build, use a separate copy of the FULL package. Replace its `bin\larp.exe` and `bin\shader-replace\` together. Keep the runtime DLLs beside them.

### Running a source build in place

Copy `D3D12` and `fsr` from the Windows FULL package’s `Larp\bin` into `target\release`. If you want NVIDIA features, run the [NVIDIA setup](docs/releases.md#nvidia-runtime-setup) in the extracted package first, then copy `dlss` and `streamline` from the same directory into `target\release`. Run the following in a fresh PowerShell session from the repository root, replacing the example path with your own.

```powershell
$env:LARP_SHADER_REPLACE = (Resolve-Path .\target\shader-replace).Path
$env:LARP_CACHE_DIR = "$PWD\target\soda-cache"
$env:LARP_DATA_DIR = "$PWD\target\soda-data"
$env:LARP_UPSCALER = 'dlss'
.\target\release\larp.exe run 'D:\Games\MyGame\game_scarlett_master.exe' --execute --console series-x
```

The build script compiles replacement shaders from `shaders\replace`. Point the runtime at the compiled directory. The source checkout alone does not include NVIDIA or Microsoft runtime DLLs.

## Documentation hub

- [soda downloads, checksums and updates](docs/releases.md) · [Linux and SteamOS](docs/linux.md)
- [Setup and save migration](docs/setup-and-quickstart.md) · [Controls and input](docs/controls-and-input.md)
- [Environment variables](docs/environment-variables.md) · [Troubleshooting](docs/troubleshooting-and-crashes.md)
- [Architecture](docs/architecture.md) · [Replacement shaders](shaders/replace/README.md)

Several guides are inherited from LarpCity. For soda packages and version numbers, use the [soda releases page](https://github.com/thehexieoss/soda/releases).

## Credits, contributors & license

soda builds on [LarpCity](https://github.com/larpcity/larp) and its contributors. Thanks to Swaizhd for the [Ray Reconstruction implementation](https://github.com/larpcity/larp/pull/930), to the authors of the [parallel Streamline presenter](https://github.com/larpcity/larp/pull/4020), and to everyone who contributed code, reviews and hardware tests.

We adapted foliage pixel shaders, sharpening and selected CPU optimizations from [VODKA](https://github.com/skuza-oss/vodka). The filled mip level and culling work came from [DropItLikeItsHot](https://github.com/RicerBoy/DropItLikeItsHot). Individual ports retain author credits in the Git history.

<details>
<summary>Upstream projects and community contributors</summary>

- **CNF** — the original [`larp` base](https://github.com/larpcity/larp/tree/stock-original) at `1c2a608` (`GPL-3.0-or-later`).
- **[VIctory](https://github.com/Marvisak/VIctory)** by Marvisak and contributors (`GPL-3.0-or-later`).
- **[Darner](https://github.com/tyr0nsur/Darner)** and contributors (`GPL-3.0-or-later`) for DualSense HID, button prompts, `nv-profile`, HDR10, exposure, AMD `amdxc64` fixes, phone audio, direct mouse camera, and Z-ROX controller hold.
- **[XCL](https://github.com/ivall/xcl)** by ivall and contributors (`GPL-2.0-only`) as behavioral reference.

### Community Contributors & Maintainers

- **Core Reviewers, GPU, Shaders, Memory & Stability** — `@vanya890`, `@ZerefDragnee1l`, `@Kal0s-design`, `@weidana678-star`, `@snakeed`, `@erdtreefaithful`, `@yyc160`, `@kadiratesdev`, `@ambrosia-works`, `@Lakanya`, `@smacket-dev`, `@prikhi`, `@SteamEngineAmur`, `@ExzoTikStyle`, `@unluckiestly`, `@mikakod`, `@az1111mb`, `@HolyRoses`, `@DriifterSelf`, `@Logan1h`, `@iws322112`, `@rtho782`, `@kirksw`, `@talfour`, `@Sans0001010`, `@owsware`, `@Bud-Open`, **Mitto** (`drawn-pipelines.txt` hot-PSO residency design).
- **AMD RDNA Debugging, Live-Quads Breakthrough & Community Forks** — `@Dyll-Dot`, `@Skilletz-ttv`, `@Spo7ty`, `@iceboerg00` (`larp-amd`), `@Bov3rs` (`larp-amd`), `@Zelbrad` (`VIda-LARP`), `@StormicK` (`larp-amd-linux`), `@MrStuffnStuff` ([`MrStuffnStuff/larp-amd-linux`](https://github.com/MrStuffnStuff/larp-amd-linux)).
- **Linux / SteamOS / Proton** — `@cadae`, `@r32601366`.
- **Controls, Input, Ultrawide, UI & Localisation** — `@greedtv92`, `@IndianStalker`, `@Kassadd`, `@860776819`, `@Logard0`, `@Lynat1k`, `@Wraithstalker90`, `@H-Bole`, `@Magn-coder`, `@SheppardX`, `@Omnicrash`, `@compl3xity1337`.
- **Fluxer Community Moderators** — **Xinsys** (`Xinsys#6772`) and **NotPecunia** (`9soqko#7988`).

</details>

soda is licensed under [GPL-3.0-or-later](LICENSE). Third-party components retain their own licenses and notices.
