# Endless Dream

A music player for Windows, written in Rust. Features a Pixel Art interface with a space-themed background.

<img width="1591" height="918" alt="mainwin" src="https://github.com/user-attachments/assets/b9b15397-939b-4dba-af1e-d750c33e10b3" />

## Features

- Playback support for MP3, FLAC, WAV, OGG, AAC and M4A.
- Music library scanning and metadata extraction.
- Album artwork display.
- ReplayGain support.
- Multiple playlists.
- Playlist creation, renaming and deletion.
- Three playback repeat modes.
- System tray playback controls.
- Compact playback control panel.
- English and Russian interface languages.
- UI scaling from 80% to 200%.
- Automatic saving of playlists and user preferences.

## Controls

| Shortcut | Action |
|---|---|
| `Space` | Play / Pause |
| `Ctrl + ←` | Previous track |
| `Ctrl + →` | Next track |
| `Ctrl + ↑` | Increase volume |
| `Ctrl + ↓` | Decrease volume |
| `Delete` | Remove selected track |
| `Ctrl + Mouse Wheel` | Change UI scale |

## Installation

Download the latest version from [Releases](https://github.com/VoxSilentii/endless_dream/releases/latest) and run `endless_dream.exe`.

Rust is not required to run a prebuilt release.

### YouTube support (yt-dlp)

YouTube integration requires the external `yt-dlp.exe` executable; it is not bundled with Endless Dream.

Endless Dream looks for `yt-dlp.exe` in this order:

1. Next to the Endless Dream executable (`endless_dream.exe`).
2. At the previously selected path.
3. In the system Downloads folder.
4. In `PATH`.

If no working `yt-dlp.exe` is found, choose it manually in the YouTube window. The selected path is saved for future launches. Endless Dream does not download or install yt-dlp automatically.

Download yt-dlp from the official page: https://github.com/yt-dlp/yt-dlp/releases/latest

## Building from Source

### Requirements

- Windows 10 / 11
- Rust Edition 2024
- Cargo

### Run

```bash
git clone https://github.com/VoxSilentii/endless_dream.git
cd endless_dream
cargo run --release
```

### Checks

```bash
cargo fmt --check
cargo check --all-targets
cargo test
```

## Technologies

- **Rust** — core programming language.
- **eframe / egui** — GUI framework.
- **rodio / Symphonia** — audio playback and decoding.
- **lofty** — audio metadata parsing.
- **image** — image processing.
- **tray-icon** — system tray integration.
- **serde / serde_json** — serialization and state persistence.

## License

[MIT](LICENSE)