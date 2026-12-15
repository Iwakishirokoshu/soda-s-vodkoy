# soda releases

[soda v1.1.4](https://github.com/thehexieoss/soda/releases/tag/v1.1.4) provides Windows and experimental Linux / Proton packages. Version numbers are independent of LarpCity.

| Platform | First install | Update an existing soda install |
|---|---|---|
| Windows x64 | [**FULL**](https://github.com/thehexieoss/soda/releases/download/v1.1.4/soda-v1.1.4-windows-FULL.zip) | [UPDATE](https://github.com/thehexieoss/soda/releases/download/v1.1.4/soda-v1.1.4-windows-UPDATE.zip) |
| Linux / SteamOS x64 via Proton (experimental) | [**FULL**](https://github.com/thehexieoss/soda/releases/download/v1.1.4/soda-v1.1.4-linux-proton-FULL.zip) | [UPDATE](https://github.com/thehexieoss/soda/releases/download/v1.1.4/soda-v1.1.4-linux-proton-UPDATE.zip) |

[SHA256SUMS.txt](https://github.com/thehexieoss/soda/releases/download/v1.1.4/SHA256SUMS.txt) covers all four ZIPs. GitHub also provides source archives for the tag. See [building from source](../README.md#building-from-source) to compile them.

## Updating to v1.1.4

Back up saves and settings, then close the game before updating. Shader translation has changed, so allow time for the cache to rebuild. Keep your existing cache directory. The old road benchmark predates this release.

Use **F10 → Picture → Depth of field** to toggle lens blur. Restart to apply the change. An explicit `LARP_DEPTH_OF_FIELD=0` overrides the menu at startup. Remove the override to use the menu again.

Windows AMD and Linux/Proton gameplay have not been tested for this release. Linux support remains experimental.

## Linux and SteamOS packages

Use the `-linux-proton-FULL.zip` asset for a first install. Extract it to a writable Linux filesystem and follow [the Proton guide](linux.md). Run `./linux/setup.sh` once and use `./linux/run.sh` for subsequent launches. Check the download with `sha256sum --ignore-missing -c SHA256SUMS.txt` in the same directory as the ZIP. Verify that the expected filename is listed as OK.

Use `-linux-proton-UPDATE.zip` only with a compatible Linux FULL installation. The Windows and Linux packages share the same executable and shaders. Their startup scripts and runtime setup differ. Close the game and merge the new `Larp` directory into the old one. Linux saves, settings, the Proton prefix and caches live outside the installation. Back up your LarpCity data before using a shared profile.

## Windows first installation

1. Download **FULL** and `SHA256SUMS.txt` from the same release. In PowerShell, open the download folder and run the check below.
2. Extract into a fresh directory, separate from the game and any other fork. Run `Larp\configure.cmd` and select the folder containing `game_scarlett_master.exe`.
3. Start `Larp\series-x.cmd` or `Larp\series-s.cmd`. Choose whether to [install NVIDIA runtimes](#nvidia-runtime-setup), then press **F10** in the game to change graphics settings. The initial shader and pipeline build may take a while.
4. Check `Larp\BUILD.txt`, the window title or `Larp\logs\play.log` for the version. The executable is named `larp.exe`.

```powershell
$file = 'soda-v1.1.4-windows-FULL.zip'
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash
if ((Get-Content .\SHA256SUMS.txt) -notcontains "$hash  $file") {
    throw 'Checksum mismatch. Download the file again before extracting.'
}
'Checksum OK'
```

To verify UPDATE, set `$file` to the UPDATE filename first.

## NVIDIA runtime setup

Both platforms install NVIDIA components separately. See [the Linux instructions](linux.md#nvidia-runtime) for Proton. On Windows, both Series scripts call `bin\launch.ps1`, which runs [install-nvidia.ps1](../tools/install-nvidia.ps1) before starting the game. It uses Windows PowerShell 5.1 and needs no separate launcher.

- **Y** downloads the [NVIDIA Streamline 2.14.16 x64 release](https://github.com/NVIDIA-RTX/Streamline/releases/tag/v2.14.16) from NVIDIA on GitHub (276 MB). This single ZIP also contains DLSS 310.9.16. The script installs production DLLs under `bin\dlss` and `bin\streamline` and saves the license files under `bin\streamline`. Review the [NVIDIA RTX SDK terms](https://github.com/NVIDIA/DLSS/blob/main/LICENSE.txt) and [Streamline license](https://github.com/NVIDIA-RTX/Streamline/blob/v2.14.16/license.txt) before installing.
- **N** skips the download for this launch. On a clean installation you can use FSR. The next launch will offer setup again.
- **Later launches** verify the local files without contacting GitHub. If a file differs, the script lists it before asking to replace it. Declining a replacement stops the launch. Back up any custom versions before accepting.

The installer compares the ZIP with a pinned SHA-256 digest, then verifies each selected file in a temporary directory before installing it. A failed download or hash mismatch stops startup. Retry the same Series script or use a local archive.

### Install from a local ZIP

Download [streamline-sdk-v2.14.16.zip](https://github.com/NVIDIA-RTX/Streamline/releases/download/v2.14.16/streamline-sdk-v2.14.16.zip) on a connected computer and copy the original ZIP to the target computer. Choose the x64 SDK asset. Keep the ZIP intact.

Expected SHA-256 is `32041E51DB0CAB709A271B72A352281B690C2ABBD669A827809401A5DD23956B`.

Open PowerShell in the extracted `Larp` directory and run the command below with your ZIP path. This explicitly authorizes installing the pinned versions over any differing files in the two managed folders.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\bin\install-nvidia.ps1 -Archive "D:\Downloads\streamline-sdk-v2.14.16.zip"
```

For an explicit online install before the first launch, replace `-Archive "…"` with `-Download`. Both commands perform the same verification.

## Updating or switching forks

For soda v1.1.3, use the **UPDATE** ZIP for your current platform. Windows installations of soda v1.1.2 can also use Windows **UPDATE**. To update, close the game, back up `Larp\data` and your settings, then extract **UPDATE** beside the existing `Larp` directory. Allow the two `Larp` folders to merge. The executable and replacement shaders belong to the same build.

UPDATE leaves `options.ini`, `controls.ini`, `user.env`, `user.ps1`, `game-dir.txt`, `data` and `cache` untouched. Shader changes can still cause the engine to rebuild cached entries. To roll back, keep the previous installation in its own folder.

When switching from another fork, install FULL separately and configure the game path again. Back up your saves before migrating them. Start with a fresh cache. See the [setup guide](setup-and-quickstart.md) for directory details.

## Defaults

The package uses a 60 FPS cap and the standard streaming budget. Change the frame cap or budget in `options.ini`. Put individual overrides in `user.env` as `NAME=value`, one per line.

In v1.1.2 the Windows scripts set the performance defaults. Starting with v1.1.3, builds [embed them in the executable](../README.md#performance-defaults) so direct launches and Proton can use them too. On Windows, update the startup scripts and executable together to preserve shell overrides.

See [DLSS and frame generation](../README.md#dlss-ray-reconstruction-and-frame-generation) for presentation options and [the road benchmark](../README.md#road-benchmark) for the exact settings used in the test.
