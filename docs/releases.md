# soda releases

Download from [thehexieoss/soda on GitHub](https://github.com/thehexieoss/soda/releases). The first release is [v1.1.2 for Windows x64](https://github.com/thehexieoss/soda/releases/tag/v1.1.2). Version numbers are independent of LarpCity.

| Asset | Contents |
|---|---|
| [soda-v1.1.2-windows-FULL.zip](https://github.com/thehexieoss/soda/releases/download/v1.1.2/soda-v1.1.2-windows-FULL.zip) | Everything needed to run soda with your own game files. Includes the launcher, D3D12, DLSS, Streamline 2.14.16, FSR, replacement shaders and default configuration. |
| [soda-v1.1.2-windows-UPDATE.zip](https://github.com/thehexieoss/soda/releases/download/v1.1.2/soda-v1.1.2-windows-UPDATE.zip) | Executable, replacement shaders, launch script, build information and notices for a compatible installation. Requires the runtimes from FULL. |
| [SHA256SUMS.txt](https://github.com/thehexieoss/soda/releases/download/v1.1.2/SHA256SUMS.txt) | SHA-256 digests of the two Windows archives. |
| Source code | GitHub archives the tagged source tree automatically. Follow the [build instructions](../README.md#building-from-source) to compile it. |

## First installation

1. Download **FULL** and `SHA256SUMS.txt` from the same release. In PowerShell, open the download folder and run the check below.
2. Extract into a fresh directory, separate from the game and any other fork. Run `Larp\configure.cmd` and select the folder containing `game_scarlett_master.exe`.
3. Start `Larp\series-x.cmd` or `Larp\series-s.cmd`. Press **F10** to change graphics settings. The initial shader and pipeline build may take a while.
4. Check `Larp\BUILD.txt`, the window title or `Larp\logs\play.log` for the version. The executable is named `larp.exe`.

```powershell
$file = 'soda-v1.1.2-windows-FULL.zip'
$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash
if ((Get-Content .\SHA256SUMS.txt) -notcontains "$hash  $file") {
    throw 'Checksum mismatch. Download the file again before extracting.'
}
'Checksum OK'
```

To verify UPDATE, set `$file` to the UPDATE filename first.

## Updating or switching forks

For v1.1.2, start with **FULL**. For a compatible soda installation, close the game, back up `Larp\data` and your settings, then extract **UPDATE** beside the existing `Larp` directory. Allow the two `Larp` folders to merge. The executable and replacement shaders belong to the same build.

UPDATE leaves `options.ini`, `controls.ini`, `user.env`, `user.ps1`, `game-dir.txt`, `data` and `cache` untouched. Shader changes can still cause the engine to rebuild cached entries. To roll back, keep the previous installation in its own folder.

When switching from another fork, install FULL separately and configure the game path again. Back up your saves before migrating them. Start with a fresh cache. See the [setup guide](setup-and-quickstart.md) for directory details.

## Defaults

The package uses a 60 FPS cap and the standard streaming budget. It enables direct uploads and command preparation optimizations on supported hardware. Change the frame cap or budget in `options.ini`. Put individual overrides in `user.env` as `NAME=value`, one per line. The launcher applies them after its defaults.

See [DLSS and frame generation](../README.md#dlss-ray-reconstruction-and-frame-generation) for presentation options and [the road benchmark](../README.md#road-benchmark) for the exact settings used in the test.
