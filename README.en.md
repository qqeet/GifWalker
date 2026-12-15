# GifWalker

**A minimalist Windows desktop pet app that does just two things.**

Let your favorite GIF walk along the taskbar or follow your cursor. No extra features. Just unzip and run.

[繁體中文](README.md)

![GifWalker default pet illustration](docs/demo.gif)

*The image above is illustrative artwork; the actual interface is Traditional Chinese only, for Windows x64.*

## Features

- Two tabs: **Desktop Pet** and **Cursor Companion**, each with its own GIF, size, and behavior settings.
- **Live preview**: changes appear immediately. Select **Apply** to save, or **Cancel** to restore the last saved values.
- **Drop to apply**: drop a `.gif` onto the active settings tab, or onto the pet on the desktop when click-through is off. The drop applies and saves immediately, even if you later select Cancel.
- Desktop mode: walk along the taskbar, use a custom horizontal segment, adjust vertical offset, clip at the taskbar, and choose the source facing (left or right).
- Cursor mode: follow the cursor instantly or smoothly, set lag, flip horizontally, hide while fullscreen, and adjust the offset.
- **Pause stops movement only**: the desktop pet's GIF animation keeps playing.
- System tray: open settings, toggle the desktop pet or cursor companion, pause movement, toggle click-through, toggle always-on-top, and quit.
- **Click-through** and **always-on-top** are independent toggles, so the desktop pet does not steal mouse clicks.
- **Start at sign-in** is opt-in. It writes the per-user startup entry only after you enable it and select Apply.
- Cursor updates follow the refresh rate of the monitor under the pointer and settle to about 30 Hz after roughly 150 ms of no movement, reducing unnecessary CPU use.
- The desktop pet and cursor companion scale automatically per monitor DPI, with sizes and offsets based on the primary display.

## Requirements

- Windows 10 or 11 x64.
- No .NET, Java, or extra runtime is required; a single `GifWalker.exe` is enough.
- GIF files are limited to 20 MiB.

## Install and run

1. If this project provides Releases, download `GifWalker-Windows-x64.zip` from the Releases page.
2. Extract the archive and run `GifWalker.exe`.
3. The first launch uses the built-in default pet GIF. You can choose your own GIF on the settings tab.

The release archive contains only:

- `GifWalker.exe`
- `README.txt`
- `LICENSE`
- `THIRD-PARTY-NOTICES.txt`

## Usage

- Double-click the tray icon to open settings.
- On the Desktop Pet tab, adjust pet height, movement speed, range, vertical offset, clipping, facing, click-through, and always-on-top.
- On the Cursor Companion tab, adjust size, follow mode, lag, offset, flipping, and fullscreen hiding.
- Drop a GIF onto the active settings tab, or onto the pet on the desktop when click-through is off, to apply it immediately. You can also choose a GIF and select Apply.
- Cancel restores the last saved settings. Toggles made from the system tray remain in effect. A dropped GIF is saved immediately and is not undone by Cancel.
- To quit, use Quit in the system tray or run `GifWalker.exe --exit`.

## Settings and files

- Settings location: `%LOCALAPPDATA%\GifWalker`
- `settings.json` holds the current settings; `settings.json.bak` keeps the previous valid version.
- `assets\` holds GIF copies managed by GifWalker. Original files are never modified or deleted.
- Importing a GIF creates a managed copy, so an imported character still loads if the original file is moved or deleted later.
- If the settings file is damaged, the app tries to restore the backup; if that fails, it returns to defaults.

## Privacy

- The app works only with local files you explicitly choose, with no telemetry, no account, and no GIF or settings uploads.
- The app reads only the GIF you explicitly choose and writes to the local settings folder above.
- Start at sign-in writes to `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` only after you explicitly enable and apply it; disabling it removes the entry.

## Build from source

Requirements: a stable Rust toolchain, the Windows MSVC C++ build tools, and the Windows SDK. Building the release archive also needs PowerShell 7 (`pwsh`).

```powershell
cargo build --release --locked
cargo test --release --locked
```

- Output: `target\release\GifWalker.exe`.
- The build requires no Cargo features.
- Hidden self-test (writes a report without showing a window):

```powershell
.\target\release\GifWalker.exe --self-test .\self-test.txt
```

- Build the release archive:

```powershell
pwsh -NoProfile -File ./scripts/package.ps1
```

The script produces `dist\GifWalker-Windows-x64.zip` and `dist\GifWalker-Windows-x64.zip.sha256`. The archive contains only `GifWalker.exe`, `README.txt`, `LICENSE`, and `THIRD-PARTY-NOTICES.txt`.

## License

This project is released under the MIT License, copyright 2026 GifWalker contributors. See [LICENSE](LICENSE). The built-in default pet GIF and application icon were created for this project and are provided under the same MIT License. See [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) for third-party components and full license texts.

## Project documents

- [Project map](docs/knowledge/project-map.md)
- [繁體中文 README](README.md)
