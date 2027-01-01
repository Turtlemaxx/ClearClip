# ClearClip

A lightweight instant-replay clipper with a small editor for Windows, written in Rust.
Press **Ctrl+F8** and the last 30 seconds of your game are saved to `Videos\ClearClip`.

![The editor with one audio line per app](docs/editor.png)

- **Records only your game**, not what lies on top of it. Or switch to the full desktop.
- **An audio line per app.** Leave Discord or your microphone out of a clip with one click.
- **Editor:** trim, cut, crop, speed, lossless Smart Cut, and a Discord export below 20 MB.
- **Light:** the GPU encodes, the replay stays in memory, and nothing is written to disk until you save.

## Install

1. Install FFmpeg, which is used for saving and editing: `winget install Gyan.FFmpeg`
2. Download the zip from [Releases](https://github.com/Turtlemaxx/ClearClip/releases/latest), unpack it
   and start `clearclip.exe`. It sits in the tray; click the icon for the window.

The exe is not signed, so Windows SmartScreen may warn on the first start.

Needs 64-bit Windows 10 or 11 and a GPU with a hardware H.264 or HEVC encoder. Audio lines per app need
Windows 11; Windows 10 gets one line for the desktop and one for the microphone.

## Good to know

- Nothing is recorded while no game runs. Is your game not found? Use *Settings > Add a running program*.
- The microphone is off by default.
- The hotkey does nothing in one game? It probably runs as administrator. Press *Allow it there* in the
  settings; only a tiny hotkey helper gets those rights, never the recorder.
- Technical options are behind *Show advanced settings*.
- Command line: `--save`, `--pause`, `--resume`, `--status`, `--quit`

## Build

Needs Rust (MSVC) and the Visual Studio C++ Build Tools.

    cargo build --release
    cargo test
    cargo test -- --ignored --test-threads=1     # live tests: GPU, screen, sound card

How it works, with sources and measurements: [docs/REFERENCES.md](docs/REFERENCES.md)

## License

[MIT](LICENSE)
