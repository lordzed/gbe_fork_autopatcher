# gbe_fork Auto Patcher

A Windows GUI tool that automatically patches Steam games with the [gbe_fork](https://github.com/Detanup01/gbe_fork) Steam emulator. It scans your Steam library, detects games, fetches info from the Steam Store and Steam API, generates all required configs, downloads achievement icons, and replaces `steam_api64.dll`, `steam_api.dll`, and `steamclient64.dll` in one click.

This is the Rust implementation of the original Python `patcher.py` autopatcher, which it replaces.

- GitHub: <https://github.com/lordzed/gbe_fork_autopatcher>
- GitLab: <https://gitlab.com/lzzed07/gbe_fork_autopatcher>

## Download

Prebuilt Windows x64 binaries are attached to the latest release on both hosts:

- GitHub releases: <https://github.com/lordzed/gbe_fork_autopatcher/releases/latest>
- GitLab releases: <https://gitlab.com/lzzed07/gbe_fork_autopatcher/-/releases>

Each release ships `gbe_fork_autopatcher.exe` and `gbe_fork_autopatcher-windows-x64.zip`.

## Features

- Auto-detects all Steam libraries from the Windows registry, including extra library folders from `libraryfolders.vdf`
- Accepts a Steam root, `steamapps`, or `steamapps/common` path (multiple libraries separated by `;`)
- Recursive DLL scan for `steam_api64.dll`, `steam_api.dll`, and `steamclient64.dll`
- AppID from `.acf` manifests, with `steam_appid.txt` fallback
- Automatic AppID lookup by name during scan for games without a manifest or `steam_appid.txt` (filters out DLC, soundtracks, demos, and other non-game listings)
- Smart name cleaning (strips repack/scene tags before searching)
- Steam Store API integration for official game names and full DLC lists
- AppID search by name via `store.steampowered.com`
- Generates all gbe_fork configs inside `steam_settings/` next to the DLL
- `DLC.txt` generation in gbe_fork format
- Backup & restore (renames original DLLs to `.bak`)
- Separate DLL slots for `steam_api64.dll` and `steamclient64.dll`
- Persistent config (`patcher_config.json`)
- Automatic gbe_fork DLL download from the latest GitHub release
- Achievement tab: browse, unlock, and lock achievements per game
- Achievement schema fetch via Steam API, with local icon downloads

## Project layout

- `src/main.rs` - GUI and background worker
- `src/lib.rs` - library entry point exposing the core modules
- `src/model.rs` - data types
- `src/config.rs` - config load/save
- `src/steam.rs` - Steam registry/VDF/ACF parsing, store API, achievements
- `src/scanner.rs` - game/DLL discovery
- `src/patcher.rs` - patch/restore/config generation/release download

## Build (Windows)

1. Install Rust (https://rustup.rs)
2. Build:

```powershell
cargo build --release
```

The executable will be at:

```text
target\release\gbe_fork_autopatcher.exe
```

## How patching works

For each game the patcher:

1. Locates the folder containing the DLL(s)
2. Renames each original DLL to `.bak` (backup, only once)
3. Writes the gbe_fork DLL in its place
4. Creates `steam_settings/` next to the DLL containing `configs.main.ini`, `configs.user.ini`, `configs.app.ini`, `configs.overlay.ini`, `DLC.txt`, `achievements.json`, and `images/`
5. Writes `steam_appid.txt` next to the DLL and at the game root

Use the restore buttons to put the original DLLs back.

## Notes

Use responsibly and only on games/files you own and are allowed to modify.

## License

MIT - see [LICENSE](LICENSE).
