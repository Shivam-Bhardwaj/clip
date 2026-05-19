# clip

Minimal Linux screencast recorder. Press F8 to start, F8 again to finalize the MP4. Built specifically for **Wayland + GNOME + NVIDIA + PipeWire** — not a portable tool.

Designed as the foundation for a *Screen Studio*-class Linux recorder over time (camera PIP with AI matting, zoom-on-cursor, keypress overlays). v1 is just the recorder.

## Target stack

- Wayland (GNOME Shell) + `xdg-desktop-portal-gnome`
- NVIDIA GPU with NVENC (h264 / hevc / av1)
- PipeWire 1.x
- FFmpeg 6.1 system libs

## Build

```bash
sudo apt install -y \
  libavcodec-dev libavformat-dev libavutil-dev libswscale-dev libswresample-dev \
  libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev pkg-config libclang-dev clang

cargo build --release
```

## Use

```bash
RUST_LOG=clip=info ./target/release/clip
# F8 → GNOME portal picker → choose monitor → recording starts
# F8 again → recording finalizes to ~/recordings/YYYY-MM-DD-HHMMSS.mp4
```

CLI flags (see `--help`): `--output-dir`, `--mic`, `--codec {h264,hevc,av1}`, `--hotkey`, `--bitrate-kbps`, `--dry-run`.

## POC binaries

Three isolated binaries that exercise one part of the pipeline each, useful for debugging on a new box:

- `poc_screen` — portal handshake → PipeWire → raw BGRx dump
- `poc_encode` — synthetic gradient → NVENC → MP4
- `poc_audio` — PipeWire default mic → raw F32 dump

## Tests

```bash
cargo test                                # unit tests (pure logic)
CLIP_GPU_TESTS=1 cargo test -- --ignored  # NVENC integration test
```

## Roadmap

- **v1** — screen + mic → MP4 (this)
- **v2** — camera PIP (HDMI capture card via V4L2)
- **v3** — AI matting (RVM via ONNX Runtime, GPU)
- **v4** — cursor effects: zoom-on-keypress, click highlight, smoothing (the Screen Studio moment)

## Known limitations in v1

- Ctrl-C during recording loses the file. Use F8 to finalize cleanly.
- Portal token isn't persisted; the monitor picker appears on every recording.
- Video PTS is wall-clock-synthesized (CLOCK_MONOTONIC), not derived from PipeWire buffer headers.

## License

MIT OR Apache-2.0.
