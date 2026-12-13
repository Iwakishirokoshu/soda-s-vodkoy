soda for Linux and SteamOS (x86-64, Proton preview)

Start with the Linux FULL archive. Extract it into a writable directory on a
Linux filesystem. Use the same folder for Linux UPDATE. Keep your own game
files outside this folder.

Install Proton Experimental through Steam, umu-launcher, winetricks, curl,
cabextract, Python 3 and a Vulkan driver for your GPU. From the Larp folder run

    ./linux/setup.sh
    ./linux/run.sh "/path/to/game/game_scarlett_master.exe"

Series X is the default. Add --console series-s after the game path for Series S.
Run ./linux/setup.sh --check for a setup report without starting the game.
If extraction lost the executable bits, run chmod +x linux/*.sh linux/*.py

The Windows and Linux packages use the same larp.exe and shader replacements.
The profile is built into larp.exe. Override individual settings in
~/.config/larp/linux.env. Back up existing LarpCity saves before testing.
By default both share ~/.local/share/larp and ~/.cache/larp. For an isolated
profile, export LARP_HOME="$HOME/.local/share/soda" before both commands.

On NVIDIA, the first interactive launch offers to install the pinned DLSS and
Streamline runtime when no user DLSS folder is configured. The optional
download is 276 MB. For offline installation from an official NVIDIA ZIP, run

    python3 linux/install-nvidia.py --archive /path/to/streamline-sdk-v2.14.16.zip

Review the NVIDIA terms before installing. See docs/linux.md for details.
FSR is bundled. DLSS and Streamline are optional and hardware dependent.

Report issues at https://github.com/thehexieoss/soda/issues
Source and credits at https://github.com/thehexieoss/soda
