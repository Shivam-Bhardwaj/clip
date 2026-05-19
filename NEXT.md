# clip — next session

Left off at **v2.3**. Three hotkeys work end-to-end via `clip.service` (user systemd unit):

- **F8** — screen-only → `~/recordings/<timestamp>.mp4`
- **F7** — camera-only (Elgato 4K X / Z6 II), native 1920×1080@60 YUYV → YUV420 direct, NVENC preset `p7` → `~/recordings/cam-<timestamp>.mp4`
- **F9** — dual: parallel screen + camera sessions, ffmpeg overlay merge on stop → `~/recordings/combined-<timestamp>.mp4`

Portal token persists at `~/.config/clip/screencast.token` (delete to re-pick monitor).

Repo is public: <https://github.com/Shivam-Bhardwaj/clip>.

---

## Sprint plan

### Bucket 1 — Loose ends (~1 hr, do first)

- [ ] **SIGINT/SIGTERM handler.** Closing terminal or `kill` mid-record currently truncates the MP4 (no `moov` atom). Wire signals through the existing `Shutdown` in `src/shutdown.rs` so we always write the trailer. Add a `tokio::signal` listener in `main` that calls `active.stop()` paths.
- [ ] **Auto-clean dual intermediates.** After F9 merge succeeds in `run_merge` (`src/main.rs`), delete the screen + camera source MP4s. Add `--keep-intermediates` CLI flag.
- [ ] **Verify v2.2 camera quality fix.** Record a 10 s F7 clip, compare to a v2.0-era recording. If still not matching `ffplay` preview, check NVENC `tune=hq` vs `tune=ull` vs `lossless`, and whether chroma is hitting limited (TV) range when it should be full range.

### Bucket 2 — Pick ONE feature

| Option | Value | Effort |
|---|---|---|
| **A. Cursor effects** (zoom-on-click, click highlight, smoothing) | The Screen Studio look. Post-process pass on screen MP4. | High |
| **B. Visual / audio recording indicator** | GNOME `notify-send` on start/stop. Solves "is it recording?". | Low-Medium |
| **C. wgpu compositing groundwork** | Pays down 4K-screen swscale cost + foundation for v3 matting. | Medium-High |
| **D. AI matting (v3)** | RVM/MODNet via ONNX Runtime → alpha cutout in F9 merge. No more rectangle. | High |

**My recommendation: B then A.** B unblocks daily use; A is the magic.

### Bucket 3 — If time left

- Polish public README (current one is from v1; mention F7/F9, systemd unit)
- GitHub Actions CI: `cargo test --lib` on a Linux runner (skip GPU integration test)
- Tag `v0.2.0` release

---

## Open decisions

1. **Which Bucket-2 option** to centerpiece (default: **B — notifications**).
2. **Whether to add a `--low-latency` / streaming output** as a future bucket — useful if `clip` ever feeds OBS or a virtual camera.

## Quick reference

```bash
# Service
systemctl --user status  clip
systemctl --user restart clip          # after cargo build --release
journalctl --user -u clip -f           # live logs

# Tests
cargo test                              # 42 unit tests
CLIP_GPU_TESTS=1 cargo test -- --ignored  # NVENC roundtrip

# Recover a recording corrupted by Ctrl-C (no moov)
ffmpeg -i ~/recordings/<broken>.mp4 -c copy /tmp/recovered.mp4

# Force re-pick monitor (clears persistent token)
rm ~/.config/clip/screencast.token
```

## File map (what changed in v2.x)

- `src/camera/` — V4L2 capture (`run` for slot, `run_to_channel` for F7/F9). Native YUYV → encoder; PIP slot path keeps BGRA.
- `src/composite.rs` — pure BGRA paste (currently unused after F8 lost its PIP; kept for future GPU compositor + tests are valuable).
- `src/main.rs` — `ActiveSession` enum (`None | Screen | Camera | Dual`), `DualSession`, `run_merge` (ffmpeg overlay), `portal_token_path`.
- `src/portal.rs` — `PersistMode::ExplicitlyRevoked` + read/write token at `token_path`.
- `src/hotkey.rs` — `HotkeyEvent { ToggleScreen, ToggleCamera, ToggleDual }`, spawn parameterized by emit variant.
- `src/encoder/nvenc.rs` — added `preset` arg + `YUYV422 → 2 bytes/px` in `pixel_bytes`. µs encoder time_base + monotonic guard from v1.x.
- `systemd/clip.service` — installed at `~/.config/systemd/user/clip.service`.
